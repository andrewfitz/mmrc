//! What a blocked build tells the agent running it.
//! The wrapper prints the daemon's notices on stderr, one line each, and a closing line when the
//! wait ends; stdout and the exit code never change. The daemon sends them only for requests
//! blocked past the cadence's first notice, on the request's own connection.

use crate::common;

use mmrc::notice::{Notice, WaitState, render};
use mmrc::protocol::{ClientMsg, Request, ServerMsg, read_frame, server_hello, write_frame};
use mmrc::sys::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_mmrc");
const PATIENCE: Duration = Duration::from_secs(180);

/// A one-file crate and a state dir, for the wrapper against a scripted daemon.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::Builder::new().prefix("rfn").tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        std::fs::create_dir(dir.path().join("home")).unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        Fixture { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn socket(&self) -> PathBuf {
        self.path().join("d.sock")
    }

    fn state(&self) -> PathBuf {
        self.path().join("state")
    }

    /// `mmrc rustc <a lib crate named demo>` against the fixture's socket.
    fn wrapper(&self) -> Command {
        self.wrapper_of("demo")
    }

    /// [`Fixture::wrapper`] for the crate named `krate`.
    fn wrapper_of(&self, krate: &str) -> Command {
        let mut c = Command::new(BIN);
        common::harness::scrub(&mut c);
        c.args([
            "rustc",
            "--crate-name",
            krate,
            "--edition=2021",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "lib.rs",
            "--out-dir",
            "out",
        ])
        .current_dir(self.path())
        .env("MMRC_SOCKET", self.socket())
        .env("MMRC_DIR", self.state())
        .env("MMRC_AUTOSTART", "0")
        .env("HOME", self.path().join("home"))
        .env("CARGO_HOME", self.path().join("home/.cargo"))
        .stdin(Stdio::null());
        c
    }
}

/// Accept one wrapper on `socket`, say the hello, and hand the stream to `handler`.
fn fake_daemon<T: Send + 'static>(
    socket: &Path,
    handler: impl FnOnce(UnixStream) -> T + Send + 'static,
) -> JoinHandle<T> {
    let listener = bind(socket);
    std::thread::spawn(move || handler(accept(&listener, 0)))
}

/// A nonblocking listener on `socket`, for [`accept`].
fn bind(socket: &Path) -> UnixListener {
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

/// The next wrapper (connection number `i`) on `listener`, after its hello. Waits at most
/// `PATIENCE`, and the stream reads time out after as long, so a wrapper that never connects
/// (or reconnects) fails the test instead of hanging it.
fn accept(listener: &UnixListener, i: usize) -> UnixStream {
    accept_within(listener, i, PATIENCE)
}

/// [`accept`], waiting at most `patience`.
fn accept_within(listener: &UnixListener, i: usize, patience: Duration) -> UnixStream {
    let deadline = Instant::now() + patience;
    let mut s = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "no wrapper made connection #{i} within {patience:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    s.set_nonblocking(false).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    server_hello(&mut s).unwrap();
    s
}

/// A fake daemon whose wrapper never connects fails the test, and a
/// [`Live`] wrapper left behind by a failed assertion (stopped or not) is killed, so a
/// regression neither hangs the suite nor leaves a process behind.
#[test]
fn test_helpers_never_hang_or_leak() {
    let f = Fixture::new();
    let listener = bind(&f.socket());
    let started = Instant::now();
    let r =
        std::thread::spawn(move || accept_within(&listener, 1, Duration::from_millis(200))).join();
    assert!(r.is_err(), "accept returned with no wrapper connecting");
    assert!(started.elapsed() < Duration::from_secs(10));

    let mut c = common::program::sleep_command();
    c.arg("600");
    let live = Live::spawn(c);
    live.pause();
    let pid = live.child.as_ref().unwrap().id() as mmrc::sys::Pid;
    drop(live);
    let alive = mmrc::sys::alive(pid);
    if alive {
        common::harness::kill_pid(pid);
    }
    assert!(
        !alive,
        "a dropped Live left its stopped wrapper {pid} behind"
    );
}

fn read_request(s: &mut UnixStream) -> Request {
    match read_frame::<_, ClientMsg>(s).unwrap() {
        ClientMsg::Request(r) => r,
        other => panic!("expected Request, got {other:?}"),
    }
}

/// The `mmrc:` lines of `stderr`.
fn ours(stderr: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .filter(|l| l.starts_with("mmrc: "))
        .map(str::to_owned)
        .collect()
}

fn assert_ok(o: &Output) {
    assert!(
        o.status.success(),
        "{:?}\nstdout: {}\nstderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
}

fn queued(waited_secs: u32) -> Notice {
    Notice {
        krate: "demo".into(),
        waited_secs,
        state: WaitState::Queued {
            position: 2,
            of: 3,
            eta_secs: Some(20),
            busy: 1,
            total: 1,
            builds: 2,
        },
        closing: false,
    }
}

/// A daemon that queues the compile, sends two notices, then lets the wrapper compile
/// uncached.
fn queue_then_run(s: &mut UnixStream) {
    read_request(s);
    write_frame(s, &ServerMsg::Queued).unwrap();
    write_frame(s, &ServerMsg::Notice(queued(5))).unwrap();
    write_frame(s, &ServerMsg::Heartbeat).unwrap();
    write_frame(s, &ServerMsg::Notice(queued(35))).unwrap();
    run_uncached(s);
}

/// Let the wrapper compile uncached, as [`queue_then_run`] ends.
fn run_uncached(s: &mut UnixStream) {
    write_frame(
        s,
        &ServerMsg::RunLocal {
            cache: false,
            jobserver: None,
        },
    )
    .unwrap();
    // The wrapper means to `exec` rustc: tell it the pid is not followed (it stays the parent).
    while let Ok(m) = read_frame::<_, ClientMsg>(s) {
        if let ClientMsg::Started { .. } = m {
            write_frame(s, &ServerMsg::Watching(false)).unwrap();
        }
    }
}

/// The wrapper prints each notice as one stderr line, then one closing line once the wait
/// ends; the compile itself is untouched.
#[test]
fn wrapper_prints_notices_and_closing_line() {
    let f = Fixture::new();
    let d = fake_daemon(&f.socket(), |mut s| queue_then_run(&mut s));
    let o = f.wrapper().output().unwrap();
    d.join().unwrap();
    assert_ok(&o);
    assert!(f.path().join("out/libdemo.rlib").exists());
    assert!(
        o.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    let lines = ours(&o.stderr);
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert_eq!(lines[0], render(&queued(5)));
    assert_eq!(lines[1], render(&queued(35)));
    assert!(
        lines[2].starts_with("mmrc: demo: got a compile slot after 35 s (was 2 of 3, ~20 s)"),
        "{lines:#?}"
    );
}

/// Off switches: `MMRC_NOTICES=0` per process, `notices = "off"` in the config (the
/// daemon's marker in the state dir): no `mmrc:` line at all, a closing notice from the
/// daemon included.
#[test]
fn notices_off() {
    for off in ["env", "config"] {
        let f = Fixture::new();
        let d = fake_daemon(&f.socket(), |mut s| {
            read_request(&mut s);
            write_frame(&mut s, &ServerMsg::Queued).unwrap();
            write_frame(&mut s, &ServerMsg::Notice(queued(5))).unwrap();
            let closing = Notice {
                closing: true,
                ..queued(35)
            };
            write_frame(&mut s, &ServerMsg::Notice(closing)).unwrap();
            run_uncached(&mut s);
        });
        let mut c = f.wrapper();
        if off == "env" {
            c.env("MMRC_NOTICES", "0");
        } else {
            mmrc::notice::set_marker(&f.state(), false);
        }
        let o = c.output().unwrap();
        d.join().unwrap();
        assert_ok(&o);
        assert!(ours(&o.stderr).is_empty(), "{off}: {:?}", ours(&o.stderr));
    }
}

/// A follower's notices: the wait ends with the leader's result (`Done`), not with the rmeta
/// line relayed meanwhile; the closing line comes once.
#[test]
fn follower_wait_closes_at_done() {
    let f = Fixture::new();
    let following = Notice {
        krate: "demo".into(),
        waited_secs: 5,
        state: WaitState::Following {
            leader_dir: "/w/main".into(),
            leader_peer: None,
            leader_cpu_secs: 4,
            no_progress_secs: None,
            demoted_in_secs: None,
        },
        closing: false,
    };
    let sent = following.clone();
    let d = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        write_frame(&mut s, &ServerMsg::Notice(sent)).unwrap();
        write_frame(
            &mut s,
            &ServerMsg::Stderr(b"warning: from the leader\n".to_vec()),
        )
        .unwrap();
        write_frame(&mut s, &ServerMsg::Stdout(b"out\n".to_vec())).unwrap();
        write_frame(&mut s, &ServerMsg::Done { code: 0 }).unwrap();
        let started = Instant::now();
        while read_frame::<_, ClientMsg>(&mut s).is_ok() && started.elapsed() < PATIENCE {}
    });
    let o = f.wrapper().output().unwrap();
    d.join().unwrap();
    assert_ok(&o);
    assert_eq!(o.stdout, b"out\n", "stdout is the leader's, byte for byte");
    let stderr = String::from_utf8_lossy(&o.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 3, "{lines:#?}");
    assert_eq!(lines[0], render(&following));
    assert_eq!(lines[1], "warning: from the leader");
    assert!(
        lines[2].starts_with("mmrc: demo: identical compile done after "),
        "{lines:#?}"
    );
}

/// [`fake_daemon`] for `n` connections in turn, each handed to `handler` with its index.
fn fake_daemons(
    socket: &Path,
    n: usize,
    handler: impl Fn(usize, UnixStream) + Send + 'static,
) -> JoinHandle<()> {
    let listener = bind(socket);
    std::thread::spawn(move || {
        for i in 0..n {
            handler(i, accept(&listener, i));
        }
    })
}

/// Let the wrapper run rustc: answer its `Started` (the pid is not followed) until it hangs up.
fn let_it_run(s: &mut UnixStream) {
    while let Ok(m) = read_frame::<_, ClientMsg>(s) {
        if let ClientMsg::Started { .. } = m {
            write_frame(s, &ServerMsg::Watching(false)).unwrap();
        }
    }
}

/// A queued compile handed back by a restarting daemon never says it got a slot: its closing
/// line says the daemon restarted; the resubmitted request then compiles.
#[test]
fn restart_during_queued_wait_says_so() {
    let f = Fixture::new();
    let d = fake_daemons(&f.socket(), 2, |i, mut s| {
        read_request(&mut s);
        if i == 0 {
            write_frame(&mut s, &ServerMsg::Queued).unwrap();
            write_frame(&mut s, &ServerMsg::Notice(queued(5))).unwrap();
            write_frame(
                &mut s,
                &ServerMsg::GiveUp(mmrc::protocol::GiveUpReason::Restarting),
            )
            .unwrap();
            return;
        }
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        let_it_run(&mut s);
    });
    let o = f.wrapper().output().unwrap();
    assert_ok(&o);
    d.join().unwrap();
    let lines = ours(&o.stderr);
    assert!(
        !lines.iter().any(|l| l.contains("got a compile slot")),
        "{lines:#?}"
    );
    assert_eq!(lines[0], render(&queued(5)), "{lines:#?}");
    assert!(
        lines[1].starts_with("mmrc: demo: the daemon restarted after 5 s of waiting. "),
        "{lines:#?}"
    );
}

/// A daemon restarting for `f`: `daemon.lock` held (returned: hold it) and a socket file that
/// refuses connections, so wrappers retry it.
fn restarting_daemon(f: &Fixture) -> std::fs::File {
    let lock = std::fs::File::create(f.state().join("daemon.lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB).unwrap();
    common::harness::stale_socket(&f.socket());
    lock
}

/// A wrapper spawned with its `mmrc:` stderr lines collected as they come. Dropped before
/// [`Live::finish`] (a failed assertion), it is killed, stopped (SIGSTOP) or not.
struct Live {
    child: Option<std::process::Child>,
    lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    reader: Option<JoinHandle<()>>,
}

impl Live {
    fn spawn(mut c: Command) -> Live {
        use std::io::BufRead;
        let mut child = c.stderr(Stdio::piped()).spawn().unwrap();
        let err = child.stderr.take().unwrap();
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = lines.clone();
        let reader = std::thread::spawn(move || {
            for l in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                if l.starts_with("mmrc: ") {
                    sink.lock().unwrap().push(l);
                }
            }
        });
        Live {
            child: Some(child),
            lines,
            reader: Some(reader),
        }
    }

    fn said(&self, what: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l.contains(what))
    }

    /// Stop it where it is, as a hung process.
    fn pause(&self) {
        let pid = self.child.as_ref().unwrap().id() as mmrc::sys::Pid;
        assert!(common::procs::pause(pid));
    }

    fn resume(&self) {
        common::procs::resume(self.child.as_ref().unwrap().id() as mmrc::sys::Pid);
    }

    /// Wait (at most `PATIENCE`) for it to exit 0; its lines.
    fn finish(mut self) -> Vec<String> {
        let mut child = self.child.take().unwrap();
        let deadline = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break Some(st);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        self.reader.take().unwrap().join().unwrap();
        let lines = self.lines.lock().unwrap().clone();
        let Some(status) = status else {
            panic!("the wrapper ran past {PATIENCE:?}: {lines:#?}");
        };
        assert!(status.success(), "{status:?}: {lines:#?}");
        lines
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SIGKILL ends a stopped wrapper too.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Whether `lines` close every "the daemon is restarting" wait they open, under the same crate
/// (a wait's notices end with its closing line).
fn restart_waits_closed(lines: &[String]) -> bool {
    let mut open: Vec<&str> = Vec::new();
    for l in lines {
        let Some((krate, body)) = l.strip_prefix("mmrc: ").and_then(|r| r.split_once(": ")) else {
            continue;
        };
        if body.starts_with("the daemon is restarting, ") {
            open.push(krate);
        } else if body.starts_with("the daemon is back after ")
            || body.starts_with("stopped waiting after ")
        {
            open.retain(|k| *k != krate);
        }
    }
    open.is_empty()
}

/// Two compiles of one cargo wait out a daemon restart. The restart is said once per cargo,
/// by whichever compile has retried 5 s first ("alpha"); the daemon then answers the other
/// ("beta") first. The compile that said it is waiting still says, under its own crate name,
/// that the wait is over: a "reconnecting" line never left open reads as a hang to an agent.
#[test]
fn restart_wait_closed_by_the_compile_that_announced_it() {
    let f = Fixture::new();
    let lock = restarting_daemon(&f);
    let alpha = Live::spawn(f.wrapper_of("alpha"));
    wait_for("alpha's restart notice", || {
        alpha.said("the daemon is restarting")
    });
    // Started only now, so it is never the first to say it, however slowly alpha started.
    let beta = Live::spawn(f.wrapper_of("beta"));
    alpha.pause();
    // Beta has retried past the 5 s notice threshold too (it said nothing: once per cargo).
    std::thread::sleep(Duration::from_millis(5500));
    std::fs::remove_file(f.socket()).unwrap();
    let d = fake_daemons(&f.socket(), 2, |_, mut s| {
        read_request(&mut s);
        write_frame(
            &mut s,
            &ServerMsg::RunLocal {
                cache: false,
                jobserver: None,
            },
        )
        .unwrap();
        let_it_run(&mut s);
    });
    let beta = beta.finish();
    alpha.resume();
    let alpha = alpha.finish();
    d.join().unwrap();
    drop(lock);
    assert!(
        alpha
            .iter()
            .any(|l| l.starts_with("mmrc: alpha: the daemon is restarting, ")),
        "{alpha:#?}"
    );
    assert!(restart_waits_closed(&alpha), "alpha: {alpha:#?}");
    assert!(restart_waits_closed(&beta), "beta: {beta:#?}");
}

/// A compile that said the daemon is restarting, and then spends its reconnect budget, says the
/// wait is over before it runs through the cap.
#[test]
fn restart_wait_closed_when_the_budget_runs_out() {
    let f = Fixture::new();
    let lock = restarting_daemon(&f);
    let mut c = f.wrapper();
    c.env("MMRC_TEST_RECONNECT_BUDGET_MS", "6500");
    let lines = Live::spawn(c).finish();
    drop(lock);
    assert!(f.path().join("out/libdemo.rlib").exists());
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("mmrc: demo: the daemon is restarting, ")),
        "{lines:#?}"
    );
    assert!(restart_waits_closed(&lines), "{lines:#?}");
}

/// A queued compile past the daemon's safety net says so, not that it got a slot.
#[test]
fn queue_timeout_says_so() {
    let f = Fixture::new();
    let d = fake_daemon(&f.socket(), |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Queued).unwrap();
        write_frame(&mut s, &ServerMsg::Notice(queued(5))).unwrap();
        write_frame(
            &mut s,
            &ServerMsg::GiveUp(mmrc::protocol::GiveUpReason::QueueTimeout),
        )
        .unwrap();
    });
    let o = f.wrapper().output().unwrap();
    d.join().unwrap();
    assert_ok(&o);
    let lines = ours(&o.stderr);
    assert!(
        !lines.iter().any(|l| l.contains("got a compile slot")),
        "{lines:#?}"
    );
    assert!(
        lines[1].starts_with("mmrc: demo: still queued after 5 s, past the queue limit. "),
        "{lines:#?}"
    );
}

/// A follower rerun, or re-elected to lead, is told `RunLocal`: it
/// compiles the crate itself, and its closing line says so, not "the shared result".
#[test]
fn follower_told_run_local_says_it_compiles_itself() {
    follower_compiles_itself(ServerMsg::RunLocal {
        cache: false,
        jobserver: None,
    });
}

fn follower_compiles_itself(reply: ServerMsg) {
    let f = Fixture::new();
    let d = fake_daemon(&f.socket(), move |mut s| {
        read_request(&mut s);
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        let following = Notice {
            krate: "demo".into(),
            waited_secs: 5,
            state: WaitState::Following {
                leader_dir: "/w/main".into(),
                leader_peer: None,
                leader_cpu_secs: 4,
                no_progress_secs: None,
                demoted_in_secs: None,
            },
            closing: false,
        };
        write_frame(&mut s, &ServerMsg::Notice(following)).unwrap();
        write_frame(&mut s, &reply).unwrap();
        let_it_run(&mut s);
    });
    let o = f.wrapper().output().unwrap();
    d.join().unwrap();
    assert_ok(&o);
    assert!(f.path().join("out/libdemo.rlib").exists());
    let lines = ours(&o.stderr);
    assert_eq!(lines.len(), 2, "{lines:#?}");
    assert!(
        !lines[1].contains("shared result") && !lines[1].contains("identical compile done"),
        "{lines:#?}"
    );
    assert!(
        lines[1].starts_with(
            "mmrc: demo: the identical compile was not shared after 5 s. This build \
             compiles it itself"
        ),
        "{lines:#?}"
    );
}

/// A frame no waiting request is sent never reads as a success, and
/// a follower whose daemon goes away after output was relayed is not told it resubmits.
#[test]
fn odd_endings_never_claim_success() {
    let f = Fixture::new();
    let d = fake_daemons(&f.socket(), 2, |i, mut s| {
        read_request(&mut s);
        if i == 0 {
            write_frame(&mut s, &ServerMsg::Queued).unwrap();
            write_frame(&mut s, &ServerMsg::Notice(queued(5))).unwrap();
            write_frame(&mut s, &ServerMsg::Watching(true)).unwrap();
            return;
        }
        write_frame(&mut s, &ServerMsg::Follow).unwrap();
        let following = Notice {
            krate: "demo".into(),
            waited_secs: 5,
            state: WaitState::Following {
                leader_dir: "/w/main".into(),
                leader_peer: None,
                leader_cpu_secs: 4,
                no_progress_secs: None,
                demoted_in_secs: None,
            },
            closing: false,
        };
        write_frame(&mut s, &ServerMsg::Notice(following)).unwrap();
        write_frame(&mut s, &ServerMsg::Stdout(b"out\n".to_vec())).unwrap();
        // Then the daemon goes away.
    });
    let o = f.wrapper().output().unwrap();
    assert_ok(&o);
    d.join().unwrap();
    let lines = ours(&o.stderr);
    assert!(
        lines.iter().any(|l| l.starts_with(
            "mmrc: demo: stopped waiting after 5 s (the daemon sent an unexpected Watching)"
        )),
        "{lines:#?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with(
            "mmrc: demo: stopped waiting after 5 s (the daemon went away after relaying \
             output)"
        )),
        "{lines:#?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("got a compile slot")
            || l.contains("identical compile done")
            || l.contains("resubmits")),
        "{lines:#?}"
    );
}

// ---- End to end: real cargo, a real daemon (its own state dir and `HOME`). ----

use common::harness::{BIN as RF, World, cargo, check, run, spawn, start_daemon_with, text};
use std::ffi::OsStr;

/// The daemon's counters.
fn stats(dir: &Path) -> serde_json::Value {
    let o = run(&mut common::harness::rf(dir, &["stats"]), "mmrc stats");
    serde_json::from_slice(&o.stdout).unwrap()
}

/// Wait (up to [`PATIENCE`]) until `what` holds.
fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A daemon for state dir `dir` (also its `HOME`) with `config` and the notices' cadence
/// shortened to `first_ms` (the next one far off), plus `extra` in its environment.
fn daemon(
    dir: &Path,
    config: &str,
    first_ms: u64,
    extra: &[(&str, &str)],
) -> common::harness::Daemon {
    common::harness::write_config_in(dir, config);
    let first = first_ms.to_string();
    let mut env: Vec<(&str, &OsStr)> = vec![
        ("MMRC_TEST_NOTICE_FIRST_MS", OsStr::new(&first)),
        ("MMRC_TEST_NOTICE_EVERY_MS", OsStr::new("600000")),
    ];
    env.extend(extra.iter().map(|(k, v)| (*k, OsStr::new(v))));
    start_daemon_with(Path::new(RF), dir, &dir.join("daemon.sock"), dir, &env)
}

/// The test hook that parks a wrapper after `RunLocal` (`MMRC_TEST_WRAPPER_PARK`): the
/// marker it writes, and the gate that lets it (and every later one) go once opened
/// ([`common::harness::make_go`]).
struct Park {
    at: PathBuf,
    go: PathBuf,
    open: Option<std::fs::File>,
}

impl Park {
    fn new(root: &Path) -> Park {
        let at = root.join("park");
        let go = root.join("park.go");
        common::harness::make_go(&go);
        Park { at, go, open: None }
    }

    fn parked(&self) -> bool {
        self.at.exists()
    }

    /// Let every parked wrapper go, and every later one pass.
    fn release(&mut self) {
        self.open = Some(common::harness::open_go(&self.go));
    }
}

/// A test that fails with a wrapper parked lets it go, so nothing it started outlives it.
impl Drop for Park {
    fn drop(&mut self) {
        if self.open.is_none() {
            self.release();
        }
    }
}

/// The notices the daemon has sent so far.
fn notices_sent(dir: &Path) -> u64 {
    stats(dir)["notices"].as_u64().unwrap_or(0)
}

/// Two worktrees build the same crate: the second follows the first, whose wrapper is parked
/// compiling. The follower's cargo stderr carries the Following line naming the leader's
/// worktree and its closing line; its artifacts are the leader's.
#[test]
fn follower_sees_following_notice() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "", 200, &[]);
    let (lead_ws, follow_ws) = (w.checkout("leader-wt"), w.checkout("follower-wt"));
    let (lt, ft) = (w.target("lead"), w.target("follow"));
    let mut lc = cargo(&lead_ws, &lt, &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let leader = spawn(&mut lc, "leader build");
    wait_for("the leader compiling", || park.parked());
    let follower = spawn(
        &mut cargo(&follow_ws, &ft, &dir, &["build", "-p", "macros"]),
        "follower build",
    );
    wait_for("the follower's notice", || notices_sent(&dir) >= 1);
    park.release();
    check(leader.wait(), "leader build");
    let o = check(follower.wait(), "follower build");
    let stderr = text(&o.stderr);
    let lines = ours(&o.stderr);
    let open = lines
        .iter()
        .find(|l| l.contains("for an identical compile led by"))
        .unwrap_or_else(|| panic!("no Following line:\n{stderr}"));
    assert!(open.starts_with("mmrc: macros: waiting "), "{open}");
    assert!(
        open.contains(&format!(
            "{}leader-wt on this machine (leader CPU ",
            std::path::MAIN_SEPARATOR
        )),
        "{open}"
    );
    assert!(open.ends_with("Do not cancel it"), "{open}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("mmrc: macros: identical compile done after ")),
        "{stderr}"
    );
    assert_eq!(stats(&dir)["follows"], 1, "{}", stats(&dir));
    let built = |t: &Path| {
        let p = common::harness::find_file(t, &|n| {
            n.starts_with(&format!("{}macros-", std::env::consts::DLL_PREFIX))
                && n.ends_with(std::env::consts::DLL_SUFFIX)
        })
        .expect("macros built");
        std::fs::read(p).unwrap()
    };
    assert_eq!(
        built(&lt),
        built(&ft),
        "the follower's artifact is the leader's"
    );
}

/// cores = 1, two compiles at once: the one left waiting prints the Queued line with its
/// place, and a closing line once it runs. Its `--message-format=json` stdout stays pure JSON.
fn queued_build(json: bool) -> Output {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\n", 200, &[]);
    let ws = w.checkout("ws");
    let mut lc = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let mut args = vec!["build", "--release", "-p", "macros"];
    if json {
        args.push("--message-format=json");
    }
    let second = spawn(&mut cargo(&ws, &w.target("b"), &dir, &args), "second build");
    wait_for("the queued compile's notice", || notices_sent(&dir) >= 1);
    park.release();
    check(first.wait(), "first build");
    check(second.wait(), "second build")
}

#[test]
fn queued_notice_when_slots_full() {
    let o = queued_build(false);
    let lines = ours(&o.stderr);
    let open = lines
        .iter()
        .find(|l| l.contains("for a compile slot"))
        .unwrap_or_else(|| panic!("no Queued line:\n{}", text(&o.stderr)));
    assert!(open.starts_with("mmrc: macros: queued "), "{open}");
    assert!(open.contains("for a compile slot, 1 of 1"), "{open}");
    assert!(open.contains("1 of 1 slots busy"), "{open}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("mmrc: macros: got a compile slot after ")),
        "{lines:#?}"
    );
}

/// cargo keeps what a rustc wrapper prints and prints it again whenever the unit is fresh: a
/// notice must not come back in later builds, and rustc's own warnings must.
#[test]
fn a_notice_is_not_replayed_by_a_fresh_build() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\n", 200, &[]);
    let ws = w.checkout("ws");
    let lib = common::harness::find_file(&ws.join("macros"), &|n| n == "lib.rs").unwrap();
    let mut src = std::fs::read_to_string(&lib).unwrap();
    src.push_str("\nfn never_called_here() {}\n");
    std::fs::write(&lib, src).unwrap();
    let mut lc = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let target = w.target("b");
    let args = ["build", "--release", "-p", "macros"];
    let second = spawn(&mut cargo(&ws, &target, &dir, &args), "second build");
    wait_for("the queued compile's notice", || notices_sent(&dir) >= 1);
    park.release();
    check(first.wait(), "first build");
    let o = check(second.wait(), "second build");
    assert!(!ours(&o.stderr).is_empty(), "{}", text(&o.stderr));
    // The daemon cleans up once it sees cargo exit.
    let deadline = Instant::now() + Duration::from_secs(20);
    let last = loop {
        let o = run(&mut cargo(&ws, &target, &dir, &args), "fresh build");
        if ours(&o.stderr).is_empty() || Instant::now() > deadline {
            break o;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let stderr = text(&last.stderr);
    assert!(ours(&last.stderr).is_empty(), "{stderr}");
    assert!(stderr.contains("never_called_here"), "{stderr}");
}

#[test]
fn json_message_format_unaffected() {
    let o = queued_build(true);
    assert!(
        ours(&o.stderr)
            .iter()
            .any(|l| l.contains("for a compile slot")),
        "{}",
        text(&o.stderr)
    );
    let stdout = text(&o.stdout);
    assert!(!stdout.trim().is_empty());
    for l in stdout.lines() {
        serde_json::from_str::<serde_json::Value>(l)
            .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {l}"));
    }
    assert!(!stdout.contains("mmrc:"), "{stdout}");
}

/// A build all of whose compiles are hits never blocks: no `mmrc:` line.
#[test]
fn no_notice_for_fast_requests() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let _d = daemon(&dir, "", 5000, &[]);
    let ws = w.checkout("ws");
    check(
        run(
            &mut cargo(&ws, &w.target("a"), &dir, &["build", "-p", "core_lib"]),
            "first build",
        ),
        "first build",
    );
    let o = check(
        run(
            &mut cargo(&ws, &w.target("b"), &dir, &["build", "-p", "core_lib"]),
            "hits",
        ),
        "hits",
    );
    assert!(ours(&o.stderr).is_empty(), "{}", text(&o.stderr));
    assert!(
        stats(&dir)["hits"].as_u64().unwrap() >= 1,
        "{}",
        stats(&dir)
    );
}

/// The memory gate holds a compile back (pressure critical, injected): its notice says it is
/// waiting for memory, with what it needs and what is free.
#[test]
fn memory_wait_notice() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(
        &dir,
        "cores = 4\n",
        200,
        &[("MMRC_TEST_MEM", "6442450944,68719476736,critical")],
    );
    let ws = w.checkout("ws");
    let mut lc = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile running", || park.parked());
    let second = spawn(
        &mut cargo(
            &ws,
            &w.target("b"),
            &dir,
            &["build", "--release", "-p", "macros"],
        ),
        "second build",
    );
    wait_for("the memory wait's notice", || notices_sent(&dir) >= 1);
    park.release();
    check(first.wait(), "first build");
    let o = check(second.wait(), "second build");
    let lines = ours(&o.stderr);
    let open = lines
        .iter()
        .find(|l| l.contains("waiting for memory"))
        .unwrap_or_else(|| panic!("no memory line:\n{}", text(&o.stderr)));
    assert!(
        open.starts_with("mmrc: macros: waiting for memory "),
        "{open}"
    );
    assert!(open.contains(" MB to spare. Nothing to do."), "{open}");
}

/// the ETA: 3 builds with 3 compiles queued each, cores 1, compiles timed at 10 s: the
/// last ticket is 9th of 9, about 90 s out, and its notice says so.
#[test]
fn queued_notice_reports_position_and_eta() {
    use mmrc::daemon::slots::{Admission, BuildId, Kind};
    let adm = Admission::new(1, 0, None);
    for _ in 0..5 {
        adm.record_compile(Duration::from_secs(10));
    }
    let _running = adm.try_acquire(Kind::Local).expect("the one slot");
    let mut tickets = Vec::new();
    for i in 0..9u32 {
        let build = BuildId {
            cargo_pid: 1000 + i / 3,
            target_dir: PathBuf::from(format!("/t/{}", i / 3)),
        };
        tickets.push(adm.ticket_for(Kind::Local, build, 0));
    }
    let wait = tickets.last().unwrap().wait_state();
    let state = wait().expect("a queued ticket's state");
    let line = render(&Notice {
        krate: "c8".into(),
        waited_secs: 5,
        state,
        closing: false,
    });
    assert!(line.contains("9 of 9"), "{line}");
    assert!(line.contains("~90 s"), "{line}");
    assert!(line.contains("1 of 1 slots busy, 4 builds"), "{line}");
}

/// `mmrc status --here` in a checkout lists its builds in the daemon now: the one holding
/// the only slot runs its crate, the other's waits queued; `--json` carries them as
/// `BuildStatus`. From elsewhere, none.
#[test]
fn status_here_lists_this_build() {
    use mmrc::protocol::BuildStatus;
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\n", 600_000, &[]);
    let ws = w.checkout("ws");
    let (ta, tb) = (w.target("a"), w.target("b"));
    let mut lc = cargo(&ws, &ta, &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let second = spawn(
        &mut cargo(&ws, &tb, &dir, &["build", "--release", "-p", "macros"]),
        "second build",
    );
    let here = |cwd: &Path, json: bool| {
        let mut c = common::harness::rf(&dir, &["status", "--here"]);
        if json {
            c.arg("--json");
        }
        c.current_dir(cwd);
        run(&mut c, "status --here")
    };
    let canon = |p: &Path| p.canonicalize().unwrap();
    let mut builds: Vec<BuildStatus> = Vec::new();
    wait_for("both builds on the board", || {
        let o = here(&ws.join("macros"), true);
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).expect("--json");
        builds = serde_json::from_value(v["builds"].clone()).expect("BuildStatus");
        builds.iter().any(|b| !b.queued.is_empty())
    });
    assert_eq!(builds.len(), 2, "{builds:?}");
    let by = |t: &Path| {
        builds
            .iter()
            .find(|b| canon(&b.target_dir) == canon(t))
            .unwrap_or_else(|| panic!("no build for {}: {builds:?}", t.display()))
    };
    let (a, b) = (by(&ta), by(&tb));
    assert_eq!(canon(&a.dir), canon(&ws));
    assert_eq!(a.running, ["macros"], "{a:?}");
    assert_eq!(b.queued, ["macros"], "{b:?}");
    let text_out = text(&here(&ws, false).stdout);
    assert!(
        text_out.contains(&format!("build      {}", a.dir.display())),
        "{text_out}"
    );
    assert!(
        text_out.contains("  running  macros: nothing to do"),
        "{text_out}"
    );
    assert!(
        text_out.contains("  queued   macros (longest wait "),
        "{text_out}"
    );
    let elsewhere = here(&w.root, true);
    let v: serde_json::Value = serde_json::from_slice(&elsewhere.stdout).unwrap();
    assert_eq!(v["builds"], serde_json::json!([]), "{v}");
    park.release();
    check(first.wait(), "first build");
    check(second.wait(), "second build");
}

/// A passthrough (here an incremental compile, which is never cached) is on status's board as
/// its build's, like a cached compile: queued behind the only slot, it is listed under its
/// own target dir.
#[test]
fn status_lists_a_queued_passthrough() {
    use mmrc::protocol::BuildStatus;
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\n", 600_000, &[]);
    let ws = w.checkout("ws");
    let (ta, tb) = (w.target("a"), w.target("b"));
    let mut lc = cargo(&ws, &ta, &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let mut incremental = cargo(&ws, &tb, &dir, &["build", "--release", "-p", "macros"]);
    incremental.env("CARGO_INCREMENTAL", "1");
    let second = spawn(&mut incremental, "incremental build");
    let status = |args: &[&str]| -> serde_json::Value {
        let mut c = common::harness::rf(&dir, args);
        c.current_dir(&ws);
        serde_json::from_slice(&run(&mut c, "status").stdout).expect("--json")
    };
    // Queued (admission's own count), then on the board.
    wait_for("the incremental compile queued", || {
        status(&["status", "--json"])["waiting"] == 1
    });
    let v = status(&["status", "--here", "--json"]);
    let builds: Vec<BuildStatus> = serde_json::from_value(v["builds"].clone()).expect("builds");
    let canon = |p: &Path| p.canonicalize().unwrap();
    let b = builds
        .iter()
        .find(|b| canon(&b.target_dir) == canon(&tb))
        .unwrap_or_else(|| panic!("the passthrough is not on the board: {builds:?}"));
    assert_eq!(canon(&b.dir), canon(&ws), "{b:?}");
    assert_eq!(b.queued, ["macros"], "{b:?}");
    park.release();
    check(first.wait(), "first build");
    check(second.wait(), "incremental build");
    let s = stats(&dir);
    assert!(
        s["passthrough_reasons"]["incremental"].as_u64() >= Some(1),
        "{s}"
    );
}

/// A compile whose wrapper runs with `MMRC_NOTICES=0` is sent no notices: neither sent nor
/// counted. It queues before a control compile with notices on, so its first notice falls due
/// first: once the control's has gone out, its own was due too.
#[test]
fn notices_off_in_env_are_not_sent() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\n", 200, &[]);
    let ws = w.checkout("ws");
    let mut lc = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let waiting = || {
        let o = run(
            &mut common::harness::rf(&dir, &["status", "--json"]),
            "status",
        );
        serde_json::from_slice::<serde_json::Value>(&o.stdout)
            .map_or(0, |v| v["waiting"].as_u64().unwrap_or(0))
    };
    let release = ["build", "--release", "-p", "macros"];
    let mut quiet = cargo(&ws, &w.target("b"), &dir, &release);
    quiet.env("MMRC_NOTICES", "0");
    let quiet = spawn(&mut quiet, "build with notices off");
    wait_for("the quiet compile queued", || waiting() >= 1);
    let told = spawn(
        &mut cargo(
            &ws,
            &w.target("c"),
            &dir,
            &["build", "-p", "macros", "--lib"],
        ),
        "build with notices on",
    );
    wait_for("the control compile told", || notices_sent(&dir) >= 1);
    park.release();
    check(first.wait(), "first build");
    let q = check(quiet.wait(), "build with notices off");
    let t = check(told.wait(), "build with notices on");
    assert!(ours(&q.stderr).is_empty(), "{:?}", ours(&q.stderr));
    let shown = ours(&t.stderr)
        .iter()
        .filter(|l| l.contains(" waiting ") || l.contains("queued "))
        .count() as u64;
    assert!(shown >= 1, "{:?}", ours(&t.stderr));
    assert_eq!(notices_sent(&dir), shown, "only the control's were sent");
}

/// The wrapper-drift notice reads cargo's config from the build's own `CARGO_HOME`, not the
/// daemon's: a build whose cargo names another rustc-wrapper is told.
#[test]
fn wrapper_drift_told_from_the_builds_cargo_home() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let _d = daemon(&dir, "", 600_000, &[]);
    let home = w.root.join("build-cargo-home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[build]\nrustc-wrapper = \"/tmp/x/mmrc\"\n",
    )
    .unwrap();
    let ws = w.checkout("ws");
    let mut c = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    c.env("CARGO_HOME", &home);
    let o = check(spawn(&mut c, "build").wait(), "build");
    let said = ours(&o.stderr);
    assert!(
        said.iter()
            .any(|l| l.contains("cargo's rustc-wrapper is /tmp/x/mmrc, the daemon runs ")),
        "{said:?}"
    );
}

/// `notices = "off"` in the daemon's config, the real way: the daemon marks its state dir as it
/// starts and sends a compile queued meanwhile nothing; a reload turning them on removes the
/// marker, and one turning them off writes it again. A control compile
/// queued after the first reload is told: its notice falls due after the quiet one's would
/// have, so no sleep stands in for "long enough".
#[test]
fn notices_off_in_config() {
    use mmrc::protocol::{Control, ControlReply};
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut park = Park::new(&w.root);
    let _d = daemon(&dir, "cores = 1\nnotices = \"off\"\n", 200, &[]);
    let marker = dir.join(mmrc::notice::OFF_MARKER);
    // The daemon starts on a socket the harness bound: it marks its state dir as it starts.
    wait_for("the daemon's notices.off marker", || marker.exists());
    let reload = |config: &str| {
        common::harness::write_config_in(&dir, config);
        let reply = mmrc::cli::control(&dir.join("daemon.sock"), Control::Reload).unwrap();
        assert_eq!(reply, ControlReply::Reloaded(None));
    };
    let ws = w.checkout("ws");
    let mut lc = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "macros"]);
    lc.env("MMRC_TEST_WRAPPER_PARK", &park.at);
    let first = spawn(&mut lc, "first build");
    wait_for("the first compile holding the slot", || park.parked());
    let second = spawn(
        &mut cargo(
            &ws,
            &w.target("b"),
            &dir,
            &["build", "--release", "-p", "macros"],
        ),
        "second build",
    );
    wait_for("the second compile queued", || {
        let o = run(
            &mut common::harness::rf(&dir, &["status", "--json"]),
            "status",
        );
        serde_json::from_slice::<serde_json::Value>(&o.stdout)
            .is_ok_and(|v| v["waiting"].as_u64().unwrap_or(0) >= 1)
    });
    reload("cores = 1\n");
    assert!(
        !marker.exists(),
        "the reload turning notices on kept the marker"
    );
    let told = spawn(
        &mut cargo(
            &ws,
            &w.target("c"),
            &dir,
            &["build", "-p", "macros", "--lib"],
        ),
        "control build",
    );
    wait_for("the control compile told", || notices_sent(&dir) >= 1);
    park.release();
    check(first.wait(), "first build");
    let o = check(second.wait(), "second build");
    let t = check(told.wait(), "control build");
    assert!(ours(&o.stderr).is_empty(), "{:?}", ours(&o.stderr));
    let shown = ours(&t.stderr)
        .iter()
        .filter(|l| l.contains(" waiting ") || l.contains("queued "))
        .count() as u64;
    assert_eq!(notices_sent(&dir), shown, "only the control's were sent");
    reload("cores = 1\nnotices = \"off\"\n");
    assert!(
        marker.exists(),
        "the reload turning notices off wrote no marker"
    );
}
