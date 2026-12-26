//! The client side of `Admit`: build scripts, test binaries and
//! rustdoc ask the daemon for tokens before they run, like a compile.
//!
//! Never break a build: every daemon problem ends in running the work anyway, through the
//! fallback cap ([`super::fallback`]) and recorded ([`super::events`]), exactly as the wrapper
//! does for a compile. A daemon that is restarting is waited for (reconnect and resubmit).

use super::connect::{self, daemon_timeout, probe_timeout};
use super::events::WrapperFallback;
use super::fallback::FallbackSlot;
use super::{
    MAX_RESUBMITS, Shown, WRITE_TIMEOUT, connect_daemon, events, fall_back, gave_up, is_timeout,
    take_slot,
};
use crate::config::{self, Paths};
use crate::notice::Ending;
use crate::protocol::{
    AdmitKind, AdmitRequest, ClientMsg, GiveUpReason, ServerMsg, read_frame, write_frame,
};
use crate::sys::net::UnixStream;
use std::cell::RefCell;
use std::io;
use std::path::PathBuf;
use std::time::Instant;

/// Tokens granted by the daemon, held until this process (or what it `exec`s) exits.
#[derive(Debug)]
pub struct Grant {
    /// How many of the machine's tokens the work may use (≥ 1).
    pub tokens: u32,
    /// How many test threads a test binary runs (≥ `tokens`).
    pub threads: u32,
    /// The daemon's jobserver (`fifo:<path>`) the first token came from, if it has one; or,
    /// `lent`, the work's own loan.
    pub jobserver: Option<String>,
    /// `jobserver` is the work's own loan, holding its extra tokens (the daemon lends it more
    /// and takes idle ones back).
    pub lent: bool,
    /// The grant's id, for the work's environment ([`GRANT_ENV`]).
    pub id: u64,
    /// The daemon follows this pid: the work may be `exec`d. If not, this process stays its
    /// parent and keeps the connection (the tokens) until it exits ([`run`]).
    pub watching: bool,
    /// The request's connection, which holds the tokens until [`Grant::hand_over`].
    stream: RefCell<Option<UnixStream>>,
}

impl Grant {
    /// The work starts now. If the daemon follows this pid, end the connection: from then on
    /// the daemon holds the tokens until the pid exits, and lends a build script more
    /// meanwhile. Closed, not only shut down: on macOS a read that starts just as the other end
    /// is shut down can sleep on until that end is closed.
    fn hand_over(&self) {
        if self.watching
            && let Some(s) = self.stream.take()
        {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// `MMRC_GRANT`: the grant admitted work runs under. Compiles (and admitted work) under it
/// are admitted without core tokens, so they never wait on their own ancestor.
pub use crate::daemon::handle::GRANT_ENV;

/// How admission went.
#[derive(Debug)]
pub enum Admission {
    /// Run the work now.
    Admitted(Grant),
    /// The daemon did not admit it: run it anyway, holding this fallback slot (inherited
    /// across `exec`; `None` without a usable state dir: uncapped).
    Capped(Option<FallbackSlot>),
    /// The daemon says our cargo exited, and it did: nobody waits for this work.
    CargoGone,
}

/// How one conversation with the daemon ended.
enum Next {
    Admitted(Grant),
    Resubmit,
    Cap(WrapperFallback),
    CargoGone,
    Done,
}

/// Ask the daemon at the configured socket to admit work of `kind` (named `krate` in
/// `status`; queued with the build of `target_dir`) run by this process. Blocks while queued.
pub fn admit(kind: AdmitKind, krate: &str, target_dir: Option<PathBuf>) -> Admission {
    admit_with(&config::paths(), kind, krate, target_dir)
}

/// [`admit`], asking `done` now and then while queued whether the work was done another way:
/// then its place in the queue is given up and the answer is `None`.
pub fn admit_or(
    kind: AdmitKind,
    krate: &str,
    target_dir: Option<PathBuf>,
    done: &mut dyn FnMut() -> bool,
) -> Option<Admission> {
    admit_asking(&config::paths(), kind, krate, target_dir, done)
}

/// This process's cargo, and the process between them if there is one. Its parent, except for a
/// build script on Windows: there the trampoline cargo ran is the parent (it has no `exec`), and
/// the cargo is the trampoline's parent.
fn cargo_of(kind: AdmitKind) -> (u32, Option<u32>) {
    let parent = crate::sys::parent_pid();
    if cfg!(windows)
        && kind == AdmitKind::BuildScript
        && is_trampoline_process(parent)
        && let Some((cargo, _)) = crate::daemon::procwatch::parent_and_start(parent)
    {
        return (cargo as u32, Some(parent as u32));
    }
    (parent as u32, None)
}

/// Whether process `pid` runs a build script's native trampoline.
fn is_trampoline_process(pid: crate::sys::Pid) -> bool {
    #[cfg(windows)]
    return crate::sys::winproc::image_path(pid)
        .is_some_and(|p| crate::trampoline::installed_by(&p).is_some());
    #[cfg(unix)]
    {
        let _ = pid;
        false
    }
}

/// Whether the cargo of `req` is still this process's, through its `via` when it has one.
fn cargo_still_mine(req: &AdmitRequest) -> bool {
    still_mine(req.cargo_pid, req.via)
}

fn still_mine(cargo: u32, via: Option<u32>) -> bool {
    match via {
        None => crate::sys::child_of(cargo),
        Some(via) => crate::sys::child_of(via) && via_runs_for(via, cargo),
    }
}

/// Whether cargo `cargo` is still the parent of the trampoline `via`.
fn via_runs_for(via: u32, cargo: u32) -> bool {
    let Ok(pid) = crate::sys::Pid::try_from(via) else {
        return false;
    };
    #[cfg(windows)]
    if !crate::sys::windows::parent_runs(pid) {
        return false;
    }
    crate::daemon::procwatch::parent_and_start(pid).is_some_and(|(p, _)| p as u32 == cargo)
}

/// Ends this process once its cargo, that of work of `kind`, has exited, for as long as the watch
/// lives ([`super::CargoWatch`]).
pub(crate) fn watch_cargo(kind: AdmitKind) -> super::CargoWatch {
    let (cargo, via) = cargo_of(kind);
    super::CargoWatch::start(move || !still_mine(cargo, via))
}

/// Whether work of `kind` run now would start after its cargo died
/// ([`super::orphaned`]).
pub fn started_orphaned(kind: AdmitKind) -> bool {
    let (cargo, via) = cargo_of(kind);
    super::orphaned(via.unwrap_or(cargo)) || via.is_some_and(|v| !via_runs_for(v, cargo))
}

/// [`admit`] against the daemon of `paths`.
pub fn admit_with(
    paths: &Paths,
    kind: AdmitKind,
    krate: &str,
    target_dir: Option<PathBuf>,
) -> Admission {
    admit_asking(paths, kind, krate, target_dir, &mut || false).expect("nothing else does the work")
}

fn admit_asking(
    paths: &Paths,
    kind: AdmitKind,
    krate: &str,
    target_dir: Option<PathBuf>,
    done: &mut dyn FnMut() -> bool,
) -> Option<Admission> {
    let ((cargo_pid, via), pid) = (cargo_of(kind), std::process::id());
    let req = AdmitRequest {
        kind,
        cargo_pid,
        target_dir,
        krate: krate.to_string(),
        pid,
        grant: std::env::var(GRANT_ENV).ok().and_then(|g| g.parse().ok()),
        via,
    };
    // Until it is answered: the work itself runs on without its cargo, as it would under cargo.
    let mine = req.clone();
    let _waits = super::CargoWatch::start(move || !cargo_still_mine(&mine));
    let dir = &paths.dir;
    // The notices of this request, a restart it said it is reconnecting through included: that
    // wait is closed here, by the daemon answering again or by the fallback.
    let shown = RefCell::new(Shown::default());
    // What a build script prints is cargo's to keep (shown only if it fails): it never says
    // the notices said once per cargo, or the cargo's compiles would not say them either.
    let heard = kind != AdmitKind::BuildScript;
    let notice = |waited| {
        if heard {
            shown.borrow_mut().restarting(dir, cargo_pid, krate, waited);
        }
    };
    let reach = |budget| {
        let r = connect_daemon(paths, budget, &notice);
        if r.is_ok() {
            shown.borrow_mut().back();
        }
        r
    };
    let cap = |why: WrapperFallback| {
        shown.borrow_mut().close(Ending::Fallback(why.describe()));
        let slot = take_slot(dir, cargo_pid, krate, heard);
        fall_back(dir, cargo_pid, krate, why, heard);
        Admission::Capped(slot)
    };
    let mut stream = match reach(connect::reconnect_budget(paths)) {
        Ok((s, waited)) => {
            if let Some(w) = waited {
                let ev = events::WrapperEvent::Reconnected {
                    waited_ms: w.as_millis() as u64,
                };
                events::record(dir, &ev, cargo_pid, krate);
            }
            s
        }
        Err(why) => return Some(cap(why)),
    };
    let mut lost: Option<Instant> = None;
    let mut resubmits = 0;
    let mut pause = connect::Backoff::new();
    loop {
        let (next, heard) = session(paths, stream, &req, &mut shown.borrow_mut(), done);
        if heard {
            lost = None;
        }
        match next {
            Next::Admitted(g) => return Some(Admission::Admitted(g)),
            Next::Cap(why) => return Some(cap(why)),
            Next::CargoGone => return Some(Admission::CargoGone),
            Next::Done => return None,
            Next::Resubmit => {
                resubmits += 1;
                if resubmits > MAX_RESUBMITS {
                    return Some(cap(WrapperFallback::ReconnectBudget));
                }
                std::thread::sleep(pause.next());
                let since = *lost.get_or_insert_with(Instant::now);
                let left = connect::reconnect_budget(paths).saturating_sub(since.elapsed());
                if left.is_zero() {
                    return Some(cap(WrapperFallback::ReconnectBudget));
                }
                stream = match reach(left) {
                    Ok((s, _)) => s,
                    Err(why) => return Some(cap(why)),
                };
                let ev = events::WrapperEvent::Reconnected {
                    waited_ms: since.elapsed().as_millis() as u64,
                };
                events::record(dir, &ev, cargo_pid, krate);
            }
        }
    }
}

/// Send `req` on `stream` and wait for the answer, asking `done` at each heartbeat. Also whether
/// the daemon sent any frame.
fn session(
    paths: &Paths,
    mut stream: UnixStream,
    req: &AdmitRequest,
    shown: &mut Shown,
    done: &mut dyn FnMut() -> bool,
) -> (Next, bool) {
    if connect::timeouts(&stream, daemon_timeout(), WRITE_TIMEOUT).is_err() {
        return (Next::Resubmit, false);
    }
    // A daemon that closes at once (no thread for us) may have answered already: read on.
    let _ = write_frame(&mut stream, &ClientMsg::Admit(req.clone()));
    let mut heard = false;
    loop {
        let msg = read_frame::<_, ServerMsg>(&mut stream);
        heard |= msg.is_ok();
        if let Ok(ServerMsg::Notice(n)) = msg {
            shown.show(&paths.dir, n);
            continue;
        }
        if let Some(end) = super::ending(&msg) {
            shown.close(end);
        }
        let next = match msg {
            // Closed with the stream, its place in the queue goes.
            Ok(ServerMsg::Queued | ServerMsg::Heartbeat) if done() => Next::Done,
            Ok(ServerMsg::Queued | ServerMsg::Heartbeat) => continue,
            Ok(ServerMsg::Admitted {
                tokens,
                threads,
                jobserver,
                grant,
                watching,
                lent,
            }) => Next::Admitted(Grant {
                tokens: tokens.max(1),
                threads: threads.max(tokens).max(1),
                jobserver,
                lent,
                id: grant,
                watching,
                stream: RefCell::new(Some(stream)),
            }),
            Ok(ServerMsg::GiveUp(GiveUpReason::Restarting)) => Next::Resubmit,
            Ok(ServerMsg::GiveUp(GiveUpReason::CargoGone)) => {
                if cargo_still_mine(req) {
                    Next::Resubmit
                } else {
                    Next::CargoGone
                }
            }
            Ok(ServerMsg::GiveUp(why)) => Next::Cap(gave_up(why)),
            Ok(ServerMsg::Busy(_)) => Next::Cap(WrapperFallback::Overloaded),
            Err(e) if is_timeout(&e) => {
                if connect::probe(paths, probe_timeout()) {
                    Next::Cap(WrapperFallback::SilentConnection)
                } else {
                    Next::Resubmit
                }
            }
            // EOF, a broken or confused connection, an answer meant for a compile.
            _ => Next::Resubmit,
        };
        return (next, heard);
    }
}

/// `MMRC_DISABLE=1`: the work runs as cargo would, unadmitted and uncounted.
pub fn disabled() -> bool {
    super::disabled()
}

/// Run admitted work: `program` with `args` and `env`, under `admission`. Admitted, the work
/// gets [`GRANT_ENV`]; it is `exec`d if the daemon follows this pid, else run as this
/// process's child, the tokens held until it exits. Capped, it is `exec`d (the
/// fallback slot passes to it, named in [`super::fallback::SLOT_ENV`]). Returns the work's
/// exit code; work killed by a signal kills this process with it ([`super::die_of`]).
pub fn run(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    env: &[(String, String)],
    admission: &Admission,
) -> i32 {
    let g = match admission {
        Admission::Admitted(g) => g,
        // The work holds the slot; what it runs that falls back shares it.
        Admission::Capped(Some(slot)) => {
            let mut env = env.to_vec();
            env.push((super::fallback::SLOT_ENV.to_string(), slot.env_value()));
            return exec(program, args, &env);
        }
        Admission::Capped(None) | Admission::CargoGone => return exec(program, args, env),
    };
    let mut env = env.to_vec();
    env.push((GRANT_ENV.to_string(), g.id.to_string()));
    if g.watching {
        g.hand_over();
        return exec(program, args, &env);
    }
    // Not followed: this process stays the work's parent, and passes SIGINT, SIGTERM and
    // SIGHUP on to it, as `mmrc cargo` does to cargo.
    let signals = crate::pool::catch_signals();
    let status = std::process::Command::new(program)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .spawn()
        .and_then(|mut child| crate::pool::wait_forwarding(&mut child, signals));
    match status {
        // Killed by a signal: we die of it too, so cargo sees what it would have
        // seen.
        Ok(s) => match (s.code(), crate::sys::exit_signal(&s)) {
            (Some(code), _) => code,
            (None, Some(sig)) => super::die_of(sig),
            (None, None) => 1,
        },
        Err(err) => {
            eprintln!(
                "mmrc: could not execute `{}`: {err}",
                std::path::Path::new(program).display()
            );
            if err.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            }
        }
    }
}

/// [`run`], with the work always this process's child and its stdout passed through here
/// as it comes: also what it printed there. The tokens or fallback slot are held until it
/// exits, as [`run`] holds them.
pub fn run_captured(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    env: &[(String, String)],
    admission: &Admission,
) -> (i32, Vec<u8>) {
    let mut env = env.to_vec();
    match admission {
        Admission::Admitted(g) => {
            g.hand_over();
            env.push((GRANT_ENV.to_string(), g.id.to_string()));
        }
        Admission::Capped(Some(slot)) => {
            env.push((super::fallback::SLOT_ENV.to_string(), slot.env_value()))
        }
        Admission::Capped(None) | Admission::CargoGone => {}
    }
    let signals = crate::pool::catch_signals();
    let spawned = std::process::Command::new(program)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdout(std::process::Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(err) => {
            eprintln!(
                "mmrc: could not execute `{}`: {err}",
                std::path::Path::new(program).display()
            );
            let code = if err.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            return (code, Vec::new());
        }
    };
    let from = std::sync::Arc::new(std::sync::Mutex::new(child.stdout.take()));
    let read = move |from: &std::sync::Mutex<Option<std::process::ChildStdout>>| {
        let from = from.lock().ok().and_then(|mut f| f.take());
        from.map(tee).unwrap_or_default()
    };
    let theirs = from.clone();
    let (status, kept) = match std::thread::Builder::new().spawn(move || read(&theirs)) {
        Ok(t) => {
            let status = crate::pool::wait_forwarding(&mut child, signals);
            (status, t.join().unwrap_or_default())
        }
        // No thread to be had: its output first, then its end.
        Err(_) => {
            let kept = read(&from);
            (crate::pool::wait_forwarding(&mut child, signals), kept)
        }
    };
    let code = match status {
        Ok(s) => match (s.code(), crate::sys::exit_signal(&s)) {
            (Some(code), _) => code,
            (None, Some(sig)) => super::die_of(sig),
            (None, None) => 1,
        },
        Err(_) => 1,
    };
    (code, kept)
}

/// Pass on to stdout all `from` gives until its end, and return it. A closed stdout stops the
/// passing on, not the reading.
fn tee(mut from: impl io::Read) -> Vec<u8> {
    use std::io::Write;
    let mut kept = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    let mut to = io::stdout();
    let mut open = true;
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if open {
                    open = to.write_all(&buf[..n]).and_then(|()| to.flush()).is_ok();
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    kept
}

/// Replace this process with `program` and `args` (and `env` set). Returns only on failure:
/// the exit code a shell gives (127 not found, else 126), after saying why.
pub fn exec(
    program: &std::ffi::OsStr,
    args: &[std::ffi::OsString],
    env: &[(String, String)],
) -> i32 {
    let err = crate::sys::exec(
        std::process::Command::new(program)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v))),
    );
    eprintln!(
        "mmrc: could not execute `{}`: {err}",
        std::path::Path::new(program).display()
    );
    if err.kind() == io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const CHILD_ENV: &str = "MMRC_ADMIT_TEST_CHILD";

    fn grant(stream: UnixStream, watching: bool) -> Grant {
        Grant {
            tokens: 1,
            threads: 1,
            jobserver: None,
            lent: false,
            id: 1,
            watching,
            stream: RefCell::new(Some(stream)),
        }
    }

    /// Work this process stays the parent of (admitted, not followed) that a signal kills
    /// is reported as that signal, though the signals are caught to be forwarded
    /// meanwhile.
    #[test]
    fn unwatched_work_signal_death_passed_on() {
        use std::os::unix::process::ExitStatusExt;
        let st = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wrapper::admit::tests::unwatched_work_signal_death_child",
                "--ignored",
            ])
            .env(CHILD_ENV, "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(st.signal(), Some(libc::SIGTERM), "{st:?}");
    }

    /// The child of [`unwatched_work_signal_death_passed_on`].
    #[test]
    #[ignore = "run by unwatched_work_signal_death_passed_on"]
    fn unwatched_work_signal_death_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let (stream, _daemon) = UnixStream::pair().unwrap();
        let admission = Admission::Admitted(grant(stream, false));
        let args = ["-c", "kill -TERM $$"].map(std::ffi::OsString::from);
        let code = run("/bin/sh".as_ref(), &args, &[], &admission);
        std::process::exit(code);
    }

    /// The daemon sees the request's connection end however soon it reads after the hand-over
    /// (macOS leaves a read that starts just as the other end is shut down asleep).
    #[test]
    fn hand_over_ends_a_read_that_just_starts() {
        let (reads, read) = std::sync::mpsc::channel::<UnixStream>();
        let (ends, end) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut daemon in read {
                let n = io::Read::read(&mut daemon, &mut [0; 8]);
                if ends.send(n.unwrap()).is_err() {
                    return;
                }
            }
        });
        for i in 0..5000 {
            let (stream, daemon) = UnixStream::pair().unwrap();
            let g = grant(stream, true);
            reads.send(daemon).unwrap();
            for _ in 0..(i % 100) * 10 {
                std::hint::spin_loop();
            }
            g.hand_over();
            let got = end.recv_timeout(std::time::Duration::from_secs(60));
            assert_eq!(got, Ok(0), "hand-over {i}");
        }
    }

    /// Followed work kept as a child, its stdout captured: the request's connection ends as it
    /// starts, not when it is done.
    #[test]
    fn captured_work_followed_is_handed_over() {
        // In a process of its own: the work's signals are caught there.
        let o = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wrapper::admit::tests::captured_work_followed_child",
                "--ignored",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
    }

    /// The child of [`captured_work_followed_is_handed_over`].
    #[test]
    #[ignore = "run by captured_work_followed_is_handed_over"]
    fn captured_work_followed_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let go = d.path().join("go");
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        let admission = Admission::Admitted(grant(stream, true));
        let ended = go.clone();
        let t = std::thread::spawn(move || {
            assert_eq!(io::Read::read(&mut daemon, &mut [0; 8]).unwrap(), 0);
            std::fs::write(ended, "").unwrap();
        });
        // Runs until the connection ended (30 s at most).
        let script = "i=0; while [ ! -e \"$0\" ]; do i=$((i+1)); [ $i -lt 600 ] || exit 1; \
                      sleep 0.05; done; echo done";
        let args = ["-c".into(), script.into(), go.into_os_string()];
        let (code, out) = run_captured("/bin/sh".as_ref(), &args, &[], &admission);
        assert_eq!((code, &out[..]), (0, &b"done\n"[..]));
        t.join().unwrap();
    }
}
