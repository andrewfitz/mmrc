//! The `RUSTC_WRAPPER` entry point: ask the daemon what to do with one rustc invocation.
//!
//! Overriding rule: never break a build. Every problem before rustc has run ends in exec'ing the
//! real rustc with the original argv, so stdout, stderr and the exit code are exactly what plain
//! rustc would have produced.
//!
//! Agent scale: a daemon that is restarting is waited for (reconnect and
//! resubmit), and every compile that runs outside the daemon's admission goes through the
//! fallback cap ([`fallback`]) and is recorded ([`events`]). Only info-only queries and
//! `MMRC_DISABLE=1` run plain rustc unrecorded.

pub mod admit;
pub(crate) mod connect;
pub mod events;
pub mod fallback;
pub(crate) mod home;
mod remaps;
pub(crate) mod replay;
pub(crate) use remaps::sets_install_name;
pub mod scripts;

#[doc(hidden)]
pub use connect::{Reach, daemon_expected, probe, reach, reconnect_budget};

use crate::config::{self, Paths};
use crate::notice::Ending;
use crate::protocol::{
    ClientMsg, GiveUpReason, Request, ServerMsg, is_artifact_line, read_frame, write_frame,
};
use crate::sys::net::UnixStream;
use connect::{daemon_timeout, no_definition, probe_timeout, reach_with, start_on_demand};
use events::{WrapperEvent, WrapperFallback};
use remaps::with_remaps_info;
use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long to wait for the daemon to acknowledge ingestion after rustc exits.
const INGEST_ACK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the daemon's `Watching` answer to `Started` is waited for before rustc's output is
/// read. Later than that (an overloaded daemon), rustc goes on as told
/// before the answer existed: followed.
const WATCHING_TIMEOUT: Duration = Duration::from_secs(2);
/// A daemon that stops reading our frames for this long is abandoned (rustc keeps going).
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Read size for rustc's stdout.
const CHUNK: usize = 64 * 1024;
/// Resubmissions of one compile at most, each after a jittered pause: a daemon
/// that keeps hanging up after a frame (a handler dying after `Follow`, a frame this wrapper
/// can't read, a crash loop) must not spin a build forever. A drain hands a request back once
/// per restart.
const MAX_RESUBMITS: u32 = 8;

/// The daemon's notices for one request: each printed as it comes, then a
/// closing line once the wait is over. Printed only where notices are on
/// ([`crate::notice::enabled_in`]). A wait for a restarting daemon that this compile said it
/// is reconnecting through is one of them: its closing line is this compile's to print, under
/// its own crate name, however the wait ends.
#[derive(Debug, Default)]
pub(crate) struct Shown {
    /// The last notice printed, and when.
    last: Option<(crate::notice::Notice, Instant)>,
}

impl Shown {
    /// Whether the wait open now is for a restarting daemon.
    fn reconnecting(&self) -> bool {
        matches!(
            &self.last,
            Some((n, _)) if matches!(n.state, crate::notice::WaitState::Restarting { .. })
        )
    }

    /// The daemon is restarting and this compile has retried for `waited`: the notice, at most
    /// once per [`RESTART_WINDOW_SECS`] per cargo ([`restart_notice`]). If this compile printed
    /// it, the wait is open here until [`Shown::back`] or a fallback closes it. Nothing if this
    /// compile already said it is reconnecting.
    pub(crate) fn restarting(&mut self, dir: &Path, cargo_pid: u32, krate: &str, waited: Duration) {
        if self.reconnecting() {
            return;
        }
        if let Some(n) = restart_notice(dir, cargo_pid, krate, waited) {
            self.last = Some((n, Instant::now()));
        }
    }

    /// A daemon answered again: "the daemon is back after N s", if this compile said it was
    /// reconnecting.
    pub(crate) fn back(&mut self) {
        if self.reconnecting() {
            self.close(Ending::Done);
        }
    }

    /// Print `n` (if notices are on for state dir `dir`: a closing one too). A closing one
    /// ends the wait either way.
    pub(crate) fn show(&mut self, dir: &Path, n: crate::notice::Notice) {
        if n.closing {
            self.last = None;
        }
        if !crate::notice::enabled_in(dir) {
            return;
        }
        crate::notice::print(&n);
        replay::note();
        // A standing condition is said once: nothing closes it.
        if !n.closing && n.state.is_wait() {
            self.last = Some((n, Instant::now()));
        }
    }

    /// The wait is over, as `end` says: its closing line, if a notice was printed for it. A
    /// line saying the daemon restarted also says mmrc is reconnecting: that wait is open
    /// from then on ([`Shown::back`] closes it).
    pub(crate) fn close(&mut self, end: Ending) {
        if let Some((mut n, at)) = self.last.take() {
            let since = u32::try_from(at.elapsed().as_secs()).unwrap_or(u32::MAX);
            n.waited_secs = n.waited_secs.saturating_add(since);
            n.krate = crate::notice::own_unit(&n.krate).to_string();
            if let crate::notice::WaitState::Restarting { waited_secs } = &mut n.state {
                *waited_secs = waited_secs.saturating_add(since);
            }
            if let Some(line) = crate::notice::render_ending(&n, end) {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "{line}");
                let _ = err.flush();
                if end == Ending::Restarted {
                    let state = crate::notice::WaitState::Restarting { waited_secs: 0 };
                    n = crate::notice::Notice {
                        waited_secs: 0,
                        state,
                        closing: false,
                        ..n
                    };
                    self.last = Some((n, Instant::now()));
                }
            }
        }
    }
}

/// How frame `msg` ends a request's wait, if it does (`None`: the wait goes on, or this frame
/// is part of relaying the result).
pub(crate) fn ending(msg: &io::Result<ServerMsg>) -> Option<Ending> {
    Some(match msg {
        Ok(
            ServerMsg::Notice(_)
            | ServerMsg::Queued
            | ServerMsg::Heartbeat
            | ServerMsg::Hit
            | ServerMsg::Follow
            | ServerMsg::Remote { .. }
            | ServerMsg::Stderr(_)
            | ServerMsg::Stdout(_),
        ) => return None,
        Ok(ServerMsg::RunLocal { .. } | ServerMsg::RunIncremental { .. }) => Ending::RunsHere,
        Ok(ServerMsg::Admitted { .. } | ServerMsg::Done { .. }) => Ending::Done,
        Ok(ServerMsg::GiveUp(GiveUpReason::Restarting)) => Ending::Restarted,
        Ok(ServerMsg::GiveUp(GiveUpReason::QueueTimeout)) => Ending::QueueTimeout,
        Ok(ServerMsg::GiveUp(GiveUpReason::CargoGone)) => Ending::Quiet,
        Ok(ServerMsg::GiveUp(why)) => Ending::Fallback(gave_up(*why).describe()),
        Ok(ServerMsg::Busy(_)) => Ending::Fallback(WrapperFallback::Overloaded.describe()),
        Err(e) if is_timeout(e) => Ending::Silent,
        // EOF or a broken connection: the daemon went away (it is resubmitted to).
        Err(_) => Ending::Restarted,
        // Nothing a waiting request is sent: never said to have ended well.
        Ok(ServerMsg::IngestAck) => Ending::Fallback("the daemon sent an unexpected IngestAck"),
        Ok(ServerMsg::Control(_)) => Ending::Fallback("the daemon sent an unexpected Control"),
        Ok(ServerMsg::Watching(_)) => Ending::Fallback("the daemon sent an unexpected Watching"),
        Ok(ServerMsg::ScriptHit { .. } | ServerMsg::ScriptMiss { .. }) => {
            Ending::Fallback("the daemon sent an unexpected build-script answer")
        }
        Ok(ServerMsg::RunEnd(_)) => Ending::Fallback("the daemon sent an unexpected RunEnd"),
    })
}

/// [`ending`] for a follower's relay that already printed output (`emitted`): a daemon that
/// goes away then is not resubmitted to (the compile runs here under the cap).
pub(crate) fn ending_after(msg: &io::Result<ServerMsg>, emitted: bool) -> Option<Ending> {
    match ending(msg)? {
        Ending::Restarted | Ending::Quiet if emitted => Some(Ending::Fallback(
            "the daemon went away after relaying output",
        )),
        e => Some(e),
    }
}

/// Retries of a daemon that is restarting say so at most once per this long per cargo.
const RESTART_WINDOW_SECS: u64 = 30;

/// The window a once-per-cargo notice printed now falls in (unix seconds ÷ `len`).
fn window(len: u64) -> u64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    secs / len.max(1)
}

/// The daemon is restarting and `krate`'s compile has retried for `waited`: said
/// at most once per [`RESTART_WINDOW_SECS`] per cargo. The notice, if this compile printed
/// it: its closing line is then this compile's ([`Shown::restarting`]), never another's.
fn restart_notice(
    dir: &Path,
    cargo_pid: u32,
    krate: &str,
    waited: Duration,
) -> Option<crate::notice::Notice> {
    if !crate::notice::enabled_in(dir) {
        return None;
    }
    let secs = u32::try_from(waited.as_secs()).unwrap_or(u32::MAX);
    let n = crate::notice::Notice {
        krate: krate.to_string(),
        waited_secs: secs,
        state: crate::notice::WaitState::Restarting { waited_secs: secs },
        closing: false,
    };
    let key = format!("restarting-{}", window(RESTART_WINDOW_SECS));
    events::notice_once_keyed(dir, cargo_pid, &key, &crate::notice::render(&n)).then_some(n)
}

/// Wrapper entry point. `argv` excludes the `mmrc` program name: `argv[0]` is rustc (or
/// clippy-driver, followed by rustc). Returns the process exit code.
pub fn main(argv: Vec<OsString>) -> i32 {
    if argv.is_empty() {
        eprintln!("mmrc: usage: mmrc <rustc> [args...]  (see mmrc --help)");
        return 2;
    }
    // A build script's trampoline: `mmrc <out>.mmrc-real` (a mmrc older than the trampoline
    // takes it for an info-only rustc call, argless as cargo runs build scripts, and execs
    // the real script).
    if crate::trampoline::is_real_script(Path::new(&argv[0])) {
        return crate::trampoline::main(&argv);
    }
    // cargo's `build.rustc` (mmrc's rustc link) handed over as the rustc: the real one.
    let argv = crate::rustc_entry::substitute(argv);
    let ntools = tool_count(&argv);
    // Uncounted: not a compile, mmrc is off, or a probe of its source on stdin (a build
    // script asking what the compiler supports: nothing to cache or admit).
    if disabled() || info_only(&argv[ntools..]) || stdin_source(&argv[ntools..]) {
        return exec_rustc(&argv);
    }
    let mut argv = argv;
    let env = utf8_env();
    if let Some((args, vars)) = home::plain_compile(&argv[ntools..], &env) {
        argv.splice(ntools.., args);
        home::enter_real(&env);
        // SAFETY: called first thing in `main`, before this process starts any thread.
        unsafe { home::apply(vars) };
    }
    let paths = config::paths();
    // From here on every way of running rustc (fallbacks included) and the request sent to the
    // daemon use the argv with the remaps added.
    let (argv, fifo_jobserver) = match std::env::current_dir() {
        Ok(cwd) => match with_remaps_info(argv, ntools, &cwd, &utf8_env(), &paths.dir) {
            Ok(r) => {
                if r.unlock {
                    crate::reexec::changing("RUSTC_BOOTSTRAP".as_ref());
                    // SAFETY: as above, no other thread runs yet.
                    unsafe { std::env::set_var("RUSTC_BOOTSTRAP", "1") };
                }
                (r.argv, r.fifo_jobserver)
            }
            Err(argv) => return exec_rustc(&argv),
        },
        Err(_) => (argv, false),
    };
    let krate = crate_name(&argv[ntools..]);
    let build_script = build_script_output(&krate, &argv[ntools..]);
    let ctx = Ctx {
        krate,
        cargo_pid: crate::sys::parent_pid() as u32,
        paths,
        argv,
        // A build script is trampolined after its compile: never exec'd.
        exec_uncached: build_script.is_none(),
        fifo_jobserver,
        shown: std::cell::RefCell::new(Shown::default()),
        printed: Printed::new(std::env::current_dir().unwrap_or_default()),
        answers: std::cell::RefCell::default(),
        waits: std::cell::RefCell::default(),
    };
    replay::compiling(&ctx.paths.dir, ctx.cargo_pid, &ctx.argv[ntools..]);
    let code = ctx.compile(ntools);
    // A build script delivered (compiled, hit or followed) runs admitted.
    if code == 0
        && let Some(out) = build_script
    {
        trampoline_after_delivery(&out);
    }
    code
}

/// Whether a wrapper whose parent is `ppid` was started after its cargo died: it was
/// reparented to init before it ran. Admitted later, such work would run after the build it
/// belonged to was gone, alongside a rerun of that build in the same target dir: a build
/// script rewriting its `OUT_DIR` under the rerun's compile of its crate (seen in a soak: an
/// rlib bundled a half-written static library, and the link failed). Plain cargo runs such an
/// orphan at once, before a rerun starts; through admission it may wait long enough to
/// overlap one. Cargo itself may be pid 1 in a Linux container: then this is no orphan.
/// On Windows, which reparents nothing, its parent has gone.
pub(crate) fn orphaned(ppid: u32) -> bool {
    if cfg!(windows) {
        !crate::sys::child_of(ppid)
    } else {
        ppid == 1 && !cargo_is_init()
    }
}

#[cfg(target_os = "linux")]
fn cargo_is_init() -> bool {
    std::fs::read_to_string("/proc/1/comm").is_ok_and(|c| c.trim() == "cargo")
}

#[cfg(not(target_os = "linux"))]
fn cargo_is_init() -> bool {
    false
}

/// The binary a build script's compile (`args`, a crate named `krate`) writes, if it is one
/// ([`crate::trampoline::is_build_script`]: never a bin or example target, which cargo names
/// in `CARGO_BIN_NAME`).
fn build_script_output(krate: &str, args: &[OsString]) -> Option<PathBuf> {
    if !krate.starts_with("build_script_") {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let bin_name = std::env::var_os("CARGO_BIN_NAME");
    match crate::args::parse(args, &cwd) {
        crate::args::Parsed::Args(a)
            if crate::trampoline::is_build_script(&a, bin_name.as_deref()) =>
        {
            crate::trampoline::output(&a)
        }
        _ => None,
    }
}

/// Put the trampoline at `out` ([`crate::trampoline::install_if_safe`]), calling this mmrc
/// (never a link of another name, [`crate::service::mmrc_program`]). Any failure leaves the
/// real binary at `out`.
fn trampoline_after_delivery(out: &Path) {
    let Ok(me) = crate::service::mmrc_program() else {
        return;
    };
    if let Err(e) = crate::trampoline::install_if_safe(out, &me) {
        eprintln!(
            "mmrc: {}: the build script runs unadmitted ({e})",
            out.display()
        );
    }
}

/// The variable that names fallback slot `slot` to rustc and what it runs: a cargo that a proc
/// macro starts shares it instead of waiting behind it.
fn slot_env(slot: Option<&fallback::FallbackSlot>) -> Vec<(&'static str, String)> {
    slot.map(|s| (fallback::SLOT_ENV, s.env_value()))
        .into_iter()
        .collect()
}

/// How often [`CargoWatch`] looks for this process's cargo.
const CARGO_LOOK: Duration = Duration::from_secs(1);

/// Ends this process within [`CARGO_LOOK`] of its cargo's exit, for as long as this lives: while
/// work waits for its turn. A healthy daemon says so itself; one that is stopped, stalled or
/// restarting says nothing, and the waits for it add up to many minutes, in which every build
/// killed and started again leaves its waiting processes behind. Nothing is lost: the daemon
/// takes the closed connection for what it is.
pub(crate) struct CargoWatch(std::sync::Arc<std::sync::Mutex<bool>>);

impl CargoWatch {
    /// `gone` says whether the cargo is.
    pub(crate) fn start(gone: impl Fn() -> bool + Send + 'static) -> CargoWatch {
        let waits = std::sync::Arc::new(std::sync::Mutex::new(true));
        let watched = waits.clone();
        // Without a thread to spare, the waits end by their own bounds.
        let _ = std::thread::Builder::new()
            .name("mmrc-cargo-watch".into())
            .stack_size(64 << 10)
            .spawn(move || {
                loop {
                    std::thread::sleep(CARGO_LOOK);
                    // Held through the exit, so work never starts beside it.
                    let waits = watched.lock().unwrap_or_else(|p| p.into_inner());
                    if !*waits {
                        return;
                    }
                    if gone() {
                        // Nobody is left to read a word about it.
                        std::process::exit(1);
                    }
                }
            });
        CargoWatch(waits)
    }
}

impl Drop for CargoWatch {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    }
}

impl Ctx {
    /// Compile through the daemon, or the cap: the exit code.
    fn compile(&self, ntools: usize) -> i32 {
        let ctx = self;
        // Started after our cargo died: nobody waits for this compile, and run later (once
        // admitted) it would only race a rerun of the build in the same target dir.
        if orphaned(ctx.cargo_pid) {
            eprintln!("mmrc: cargo exited. Dropping this compile of {}", ctx.krate);
            return 1;
        }
        let cargo = ctx.cargo_pid;
        *ctx.waits.borrow_mut() = Some(CargoWatch::start(move || !crate::sys::child_of(cargo)));
        let Some(request) = build_request(&ctx.argv, ntools, ctx.cargo_pid) else {
            return ctx.cap(WrapperFallback::NoRequest);
        };
        let mut stream = match ctx.connect_daemon(connect::reconnect_budget(&ctx.paths)) {
            Ok((s, waited)) => {
                // Reached only after refused connects (a restart): a reconnect too.
                if let Some(w) = waited {
                    ctx.record(&WrapperEvent::Reconnected {
                        waited_ms: w.as_millis() as u64,
                    });
                }
                s
            }
            Err(why) => return ctx.cap(why),
        };
        // Since the first lost connection that no daemon has answered since: resubmissions are
        // bounded by one reconnect budget, and in number.
        let mut lost: Option<Instant> = None;
        let mut resubmits = 0;
        let mut pause = connect::Backoff::new();
        loop {
            let (next, heard) = ctx.session(stream, &request);
            if heard {
                lost = None;
            }
            match next {
                Next::Exit(code) => return code,
                Next::Cap(why) => return ctx.cap(why),
                Next::CapAfter(why) => return ctx.cap_run_local(why),
                Next::Resubmit => {
                    // No resubmitted session made progress: output relayed ends the compile here
                    // (`CapAfter`), so the bound holds per compile.
                    resubmits += 1;
                    if resubmits > MAX_RESUBMITS {
                        return ctx.cap(WrapperFallback::ReconnectBudget);
                    }
                    std::thread::sleep(pause.next());
                    let since = *lost.get_or_insert_with(Instant::now);
                    let left =
                        connect::reconnect_budget(&ctx.paths).saturating_sub(since.elapsed());
                    if left.is_zero() {
                        return ctx.cap(WrapperFallback::ReconnectBudget);
                    }
                    stream = match ctx.connect_daemon(left) {
                        Ok((s, _)) => s,
                        Err(why) => return ctx.cap(why),
                    };
                    ctx.record(&WrapperEvent::Reconnected {
                        waited_ms: since.elapsed().as_millis() as u64,
                    });
                }
            }
        }
    }
}

/// What every way of running this compile needs.
struct Ctx {
    paths: Paths,
    /// The argv with the remaps, tools first.
    argv: Vec<OsString>,
    /// The cargo that runs us (our parent).
    cargo_pid: u32,
    krate: String,
    /// Whether an uncached run `exec`s rustc: nothing is left to do after it.
    exec_uncached: bool,
    /// The rustc reads the daemon's `fifo:` jobserver: else it keeps cargo's.
    fifo_jobserver: bool,
    /// The daemon's notices for this compile.
    shown: std::cell::RefCell<Shown>,
    /// Every artifact notification printed for this compile, on any path.
    printed: Printed,
    /// What the daemon answered, in order: for [`Ctx::keep_both`].
    answers: std::cell::RefCell<Vec<String>>,
    /// Until rustc runs here.
    waits: std::cell::RefCell<Option<CargoWatch>>,
}

/// How one conversation with the daemon ended.
enum Next {
    /// rustc ran here, or the daemon's result was relayed: exit with this code.
    Exit(i32),
    /// Nothing was relayed and the daemon went away: send the request again.
    Resubmit,
    /// Nothing was relayed: run plain rustc through the cap.
    Cap(WrapperFallback),
    /// Output was relayed already: run rustc through the cap, dropping the artifact lines
    /// printed so far.
    CapAfter(WrapperFallback),
}

impl Ctx {
    fn record(&self, ev: &WrapperEvent) {
        events::record(&self.paths.dir, ev, self.cargo_pid, &self.krate);
    }

    /// Reach a daemon within `budget` ([`connect_daemon`]). A restart this compile said it is
    /// reconnecting through is over once one answers ([`Shown::back`]); if none does, the
    /// fallback closes it ([`Ctx::fall_back`]).
    fn connect_daemon(
        &self,
        budget: Duration,
    ) -> Result<(UnixStream, Option<Duration>), WrapperFallback> {
        let r = connect_daemon(&self.paths, budget, &|waited| {
            self.shown
                .borrow_mut()
                .restarting(&self.paths.dir, self.cargo_pid, &self.krate, waited)
        });
        if r.is_ok() {
            self.shown.borrow_mut().back();
        }
        r
    }

    /// Print one of the daemon's notices.
    fn show(&self, n: crate::notice::Notice) {
        self.shown.borrow_mut().show(&self.paths.dir, n);
    }

    /// The wait is over, as `msg` says (if it does; `emitted`: after output was relayed): its
    /// closing line, if one was announced.
    fn close_wait(&self, msg: &io::Result<ServerMsg>, emitted: bool) {
        if let Some(end) = ending_after(msg, emitted) {
            self.shown.borrow_mut().close(end);
        }
    }

    /// Send `request` on `stream` and act on the answer. Also whether the daemon sent any frame
    /// (it handled the request).
    fn session(&self, mut stream: UnixStream, request: &Request) -> (Next, bool) {
        // A read timeout bounds every wait for the daemon: silence means probing it.
        if connect::timeouts(&stream, daemon_timeout(), WRITE_TIMEOUT).is_err() {
            return (Next::Resubmit, false);
        }
        if let Err(e) = write_frame(&mut stream, &ClientMsg::Request(request.clone())) {
            // A daemon with no thread for us answers `GiveUp(Overloaded)` and closes at once,
            // maybe before the request went out: its frame is still there to read.
            // (macOS can say EPROTOTYPE for a send racing the peer's close.)
            let closed = matches!(
                e.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            ) || e.raw_os_error() == Some(libc::EPROTOTYPE);
            if !closed {
                return (Next::Resubmit, false);
            }
        }
        let mut heard = false;
        loop {
            let msg = read_frame::<_, ServerMsg>(&mut stream);
            heard |= msg.is_ok();
            if let Ok(ServerMsg::Notice(n)) = msg {
                self.show(n);
                continue;
            }
            // Anything else but a heartbeat ends the wait (a `Follow` begins one).
            self.close_wait(&msg, false);
            self.answered(&msg);
            let next = match msg {
                Ok(ServerMsg::Queued | ServerMsg::Heartbeat) => continue,
                Ok(ServerMsg::RunLocal { cache, jobserver }) => {
                    self.run_local_for(stream, cache, jobserver, None)
                }
                Ok(ServerMsg::RunIncremental { dir, jobserver }) => {
                    self.run_local_for(stream, false, jobserver, Some(&dir))
                }
                // A remote leader is relayed as a follower is.
                Ok(ServerMsg::Hit | ServerMsg::Follow | ServerMsg::Remote { .. }) => {
                    self.replay(stream)
                }
                Ok(ServerMsg::GiveUp(GiveUpReason::Restarting)) => Next::Resubmit,
                Ok(ServerMsg::GiveUp(GiveUpReason::CargoGone)) => self.cargo_gone(),
                Ok(ServerMsg::GiveUp(why)) => Next::Cap(gave_up(why)),
                Ok(ServerMsg::Busy(_)) => Next::Cap(WrapperFallback::Overloaded),
                Err(e) if is_timeout(&e) => self.silent(false),
                // EOF, a broken or confused connection: nothing was relayed.
                _ => Next::Resubmit,
            };
            return (next, heard);
        }
    }

    /// `RunLocal{cache, jobserver}`: run rustc here under the daemon's slot, dropping the
    /// artifact lines already printed (relayed from a leader); with `-C
    /// incremental=<incremental>` added for `RunIncremental`. A jobserver that
    /// is gone sends the compile through the cap.
    fn run_local_for(
        &self,
        stream: UnixStream,
        cache: bool,
        jobserver: Option<String>,
        incremental: Option<&Path>,
    ) -> Next {
        #[cfg(feature = "test-hooks")]
        park_after_run_local();
        self.waits.take();
        if self.cargo_died() {
            return self.drop_compile();
        }
        let jobserver = self.jobserver_for(jobserver);
        if (jobserver.as_deref()).is_some_and(crate::daemon::jobserver::gone) {
            // The daemon that named it restarted and its grace is over.
            let why = WrapperFallback::JobserverGone;
            return if self.printed.is_empty() {
                Next::Cap(why)
            } else {
                Next::CapAfter(why)
            };
        }
        // Only this rustc is pointed at the daemon's jobserver: every fallback keeps cargo's,
        // and so does a rustc that can't open it (on Windows, a semaphore another user made).
        let jobserver = jobserver.filter(|a| !cfg!(windows) || jobserver_exists(a));
        // What cargo has the metadata of is compiled with one thread, for the same again.
        let free = match &jobserver {
            Some(auth) if self.printed.metadata().is_none() => crate::daemon::jobserver::free(auth),
            _ => 0,
        };
        let env = jobserver
            .map(|auth| jobserver_env(|name| std::env::var(name).ok(), &auth))
            .unwrap_or_default();
        let argv = match incremental {
            Some(dir) => Cow::Owned(with_incremental(&self.argv, dir)),
            None => Cow::Borrowed(&self.argv),
        };
        if let Some(threaded) = crate::dev::with_threads(&argv, free) {
            self.answers
                .borrow_mut()
                .push("with several threads".into());
            return Next::Exit(self.unless_refused(&argv, || {
                let code = run_threaded(&threaded, stream, cache, &self.printed, &env);
                code.unwrap_or_else(|| {
                    eprintln!(
                        "mmrc: the compiler crashed on {} with several threads. Compiling it with \
                         one",
                        self.krate
                    );
                    self.same_again(|| run_local(&argv, None, false, &self.printed, &env))
                })
            }));
        }
        // Uncached: this process becomes rustc, unless it printed artifact lines
        // already (after a remote leader), which only `run_local` can skip.
        if !cache && self.exec_uncached && self.printed.is_empty() {
            return Next::Exit(exec_uncached(&argv, stream, &env, &self.printed));
        }
        Next::Exit(self.unless_refused(&argv, || {
            self.same_again(|| run_local(&argv, Some(stream), cache, &self.printed, &env))
        }))
    }

    /// `run` compiles the crate with `argv`; once more if macOS refused that compile a file
    /// ([`refused`]), under the cap and after a pause. Its errors are printed only if they are the
    /// last word.
    fn unless_refused(&self, argv: &[OsString], run: impl FnOnce() -> i32) -> i32 {
        self.printed.hold();
        let code = run();
        let held = self.printed.release();
        if held.is_empty() || code == 0 {
            emit(&mut io::stderr(), &held);
            return code;
        }
        eprintln!(
            "mmrc: macOS refused the compiler of {} a file, which it does for moments when memory \
             is short. Compiling it again",
            self.krate
        );
        std::thread::sleep(REFUSED_PAUSE);
        let slot = self.slot();
        if self.cargo_died() {
            return 1;
        }
        let env = slot_env(slot.as_ref());
        self.same_again(|| run_local(argv, None, false, &self.printed, &env))
    }

    /// `run` compiles the crate, for the second time if cargo was told of its metadata before.
    /// Its dependents may be compiled against that already: metadata of another hash
    /// (`crate::dev`) fails the unit, so cargo builds it and them again, where they would not
    /// find each other ("can't find crate").
    fn same_again(&self, run: impl FnOnce() -> i32) -> i32 {
        let hash = |p: &Path| crate_hash(&self.argv[0], p);
        let before = (self.printed.metadata()).and_then(|p| hash(&p).map(|h| (p, h)));
        let first = before.as_ref().and_then(|(p, _)| self.keep_first(p));
        let code = run();
        let differs = code == 0
            && (before.as_ref()).is_some_and(|(p, h)| hash(p).is_some_and(|now| now != *h));
        if let Some(first) = first {
            match &before {
                Some((p, _)) if differs => self.keep_both(&first, p),
                _ => {
                    let _ = crate::sys::fs::remove_file(&first);
                }
            }
        }
        if differs {
            eprintln!(
                "mmrc: {} was compiled twice, with different results, and crates that use it may \
                 have been compiled against the first. Run the build again",
                self.krate
            );
            return 1;
        }
        code
    }

    /// Note a decision of the daemon's for [`Ctx::keep_both`].
    fn answered(&self, msg: &io::Result<ServerMsg>) {
        let what = match msg {
            Ok(ServerMsg::Hit) => "a stored result".into(),
            Ok(ServerMsg::Follow) => "another build's compile".into(),
            Ok(ServerMsg::Remote { host }) => format!("compiled on {host}"),
            Ok(ServerMsg::RunLocal { .. }) => "compiled here".into(),
            Ok(ServerMsg::GiveUp(why)) => format!("given up on: {why:?}"),
            Err(e) => format!("daemon lost: {e}"),
            _ => return,
        };
        let mut answers = self.answers.borrow_mut();
        if answers.len() < 64 {
            answers.push(what);
        }
    }

    /// A clone of the metadata at `p` in [`TWICE_DIR`], before it is written again.
    fn keep_first(&self, p: &Path) -> Option<PathBuf> {
        let dir = self.paths.dir.join(TWICE_DIR);
        crate::store::make_private_dir(&dir).ok()?;
        let to = dir.join(format!("{}-{}.first", self.krate, std::process::id()));
        let _ = crate::sys::fs::remove_file(&to);
        crate::store::clone_file(p, &to).ok().map(|()| to)
    }

    /// Two compiles of this unit differ, which they never should: keep both, with the command
    /// line and where each came from, for whoever looks for the cause. The latest
    /// [`TWICE_KEPT`] stay.
    fn keep_both(&self, first: &Path, second: &Path) {
        let _ = crate::store::clone_file(second, &first.with_extension("second"));
        let mut text = self.answers.borrow().join("\n");
        for a in &self.argv {
            text.push('\n');
            text.push_str(&a.to_string_lossy());
        }
        let _ = std::fs::write(first.with_extension("txt"), text);
        let Some(Ok(dir)) = first.parent().map(std::fs::read_dir) else {
            return;
        };
        let mut old: Vec<(std::time::SystemTime, PathBuf)> = (dir.flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "txt"))
            .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
            .collect();
        old.sort();
        let gone = old.len().saturating_sub(TWICE_KEPT);
        for (_, p) in old.drain(..gone) {
            for x in ["first", "second", "txt"] {
                let _ = crate::sys::fs::remove_file(p.with_extension(x));
            }
        }
    }

    /// The daemon's jobserver for this rustc, if it reads that form ([`Ctx::fifo_jobserver`]):
    /// an older rustc that can't parse a `fifo:` one would drop cargo's too and make its own.
    fn jobserver_for(&self, jobserver: Option<String>) -> Option<String> {
        jobserver.filter(|a| self.fifo_jobserver || !a.starts_with("fifo:"))
    }

    /// Our cargo exited: it is our parent no more.
    fn cargo_died(&self) -> bool {
        !crate::sys::child_of(self.cargo_pid)
    }

    /// Nobody waits for this compile any more: drop it. Also checked right before rustc runs
    /// under the daemon, which stops only a rustc it was told of.
    fn drop_compile(&self) -> Next {
        eprintln!(
            "mmrc: cargo exited. Dropping this compile of {}",
            self.krate
        );
        Next::Exit(1)
    }

    /// The daemon says our cargo exited (`GiveUp(CargoGone)`): with our parent indeed gone,
    /// nobody waits for this compile, so drop it; otherwise the daemon was wrong about it:
    /// resubmit.
    fn cargo_gone(&self) -> Next {
        if self.cargo_died() {
            self.drop_compile()
        } else {
            Next::Resubmit
        }
    }

    /// No frame for the daemon timeout. A daemon that answers a probe left only this
    /// connection silent: the cap (after relaying output, `emitted`: without what was
    /// printed). One that doesn't is restarting or gone: resubmit (or, after output, the cap).
    fn silent(&self, emitted: bool) -> Next {
        let alive = connect::probe(&self.paths, probe_timeout());
        match (alive, emitted) {
            (true, false) => Next::Cap(WrapperFallback::SilentConnection),
            (true, true) => Next::CapAfter(WrapperFallback::SilentConnection),
            (false, false) => Next::Resubmit,
            (false, true) => Next::CapAfter(WrapperFallback::NoDaemon),
        }
    }

    /// `Hit` / `Follow` / `Remote`: relay the daemon's stdout/stderr frames byte-exact,
    /// flushing after each, and exit with `Done.code`. The daemon may still tell a follower
    /// `RunLocal` (it was re-elected leader, or reruns), and a remote leader whose peer
    /// failed `RunLocal`.
    ///
    /// Before `Done` the daemon forwards only artifact notifications, and a remote leader's
    /// lines up to its rmeta's, so if rustc runs here after some were
    /// printed, its output is forwarded (not exec'd) without what it repeats of them
    /// ([`Printed`]): cargo sees each artifact exactly once, and no line is printed twice.
    /// Until something was printed, a daemon that goes away is resubmitted to. An artifact
    /// line relayed twice (a re-elected committed follower's compile, for one) is printed once.
    ///
    fn replay(&self, mut stream: UnixStream) -> Next {
        let mut emitted = false;
        let after = |emitted: bool, why: WrapperFallback| {
            if emitted {
                Next::CapAfter(why)
            } else {
                Next::Cap(why)
            }
        };
        loop {
            let msg = read_frame::<_, ServerMsg>(&mut stream);
            // The follower's wait ends with the leader's result, a rerun, or a give-up (the
            // rmeta line relayed meanwhile does not end it).
            self.close_wait(&msg, emitted);
            self.answered(&msg);
            match msg {
                Ok(ServerMsg::Notice(n)) => self.show(n),
                Ok(ServerMsg::Stdout(b)) => {
                    emitted = true;
                    emit(&mut io::stdout().lock(), &b);
                }
                Ok(ServerMsg::Stderr(b)) => {
                    emitted = true;
                    emit(&mut io::stderr().lock(), &self.printed.unseen(&b));
                }
                Ok(ServerMsg::Done { code }) => return Next::Exit(code),
                // A stored result replayed: its output starts over.
                Ok(ServerMsg::Hit) => self.printed.restart(),
                Ok(
                    ServerMsg::Queued
                    | ServerMsg::Heartbeat
                    | ServerMsg::Follow
                    | ServerMsg::Remote { .. },
                ) => continue,
                // Re-elected leader or rerun, or the peer failed: rustc runs
                // here, the artifact lines printed so far not printed again.
                Ok(ServerMsg::RunLocal { cache, jobserver }) => {
                    return self.run_local_for(stream, cache, jobserver, None);
                }
                Ok(ServerMsg::RunIncremental { dir, jobserver }) => {
                    return self.run_local_for(stream, false, jobserver, Some(&dir));
                }
                Ok(ServerMsg::GiveUp(GiveUpReason::Restarting)) if !emitted => {
                    return Next::Resubmit;
                }
                Ok(ServerMsg::GiveUp(GiveUpReason::CargoGone)) if !emitted => {
                    return self.cargo_gone();
                }
                Ok(ServerMsg::GiveUp(why)) => return after(emitted, gave_up(why)),
                Err(e) if is_timeout(&e) => {
                    drop(stream);
                    return self.silent(emitted);
                }
                // Dead or confused daemon.
                _ if emitted => return Next::CapAfter(WrapperFallback::NoDaemon),
                _ => return Next::Resubmit,
            }
        }
    }

    /// A fallback slot ([`take_slot`]).
    fn slot(&self) -> Option<fallback::FallbackSlot> {
        take_slot(&self.paths.dir, self.cargo_pid, &self.krate, true)
    }

    /// Record the fallback and say once per cargo that work runs unmanaged ([`fall_back`]).
    /// Go through the cap for `why`: a wait still open (a restart this compile said it is
    /// reconnecting through) is closed first, as given up on.
    fn fall_back(&self, why: WrapperFallback) {
        self.shown
            .borrow_mut()
            .close(Ending::Fallback(why.describe()));
        fall_back(&self.paths.dir, self.cargo_pid, &self.krate, why, true);
    }

    /// The wait for a turn is over: whether our cargo exited in it.
    fn waited_in_vain(&self) -> bool {
        self.waits.take().is_some() && self.cargo_died()
    }

    /// The cap: a fallback slot, then plain rustc (exec'd: the slot passes to it, named in
    /// [`fallback::SLOT_ENV`], so a cargo a proc macro runs shares it instead of waiting
    /// behind it). A build script's rustc is our child: its trampoline comes after it, and has
    /// the script run under the cap too.
    fn cap(&self, why: WrapperFallback) -> i32 {
        if !self.exec_uncached {
            return self.cap_run_local(why);
        }
        let slot = self.slot();
        if self.waited_in_vain() {
            return 1;
        }
        self.fall_back(why);
        exec_rustc_with(&self.argv, &slot_env(slot.as_ref()))
    }

    /// The cap after output was relayed: rustc runs as our child, its already printed artifact
    /// lines dropped.
    fn cap_run_local(&self, why: WrapperFallback) -> i32 {
        let slot = self.slot();
        if self.waited_in_vain() {
            return 1;
        }
        self.fall_back(why);
        let env = slot_env(slot.as_ref());
        self.same_again(|| run_local(&self.argv, None, false, &self.printed, &env))
    }
}

/// Before a compile that was [`refused`] a file is repeated: the service is back within a second.
const REFUSED_PAUSE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 3 });

/// Whether `line` of a rustc's stderr says macOS refused it a file. It asks a service of its own
/// whether a program may use an external drive or a protected folder, and refuses while that is
/// not there: short of memory, it stops the service over and over.
fn refused(line: &[u8]) -> bool {
    const SAYS: &[u8] = b"Operation not permitted (os error 1)";
    cfg!(target_os = "macos") && line.windows(SAYS.len()).any(|w| w == SAYS)
}

/// Where [`Ctx::keep_both`] keeps metadata that differed between two compiles, in the state dir.
const TWICE_DIR: &str = "twice";

/// How many pairs it keeps.
const TWICE_KEPT: usize = 8;

/// The crate hash in the metadata at `rmeta`, as `rustc` reads it. `None` if it can't.
fn crate_hash(rustc: &std::ffi::OsStr, rmeta: &Path) -> Option<String> {
    let out = Command::new(rustc)
        .arg("-Zls=root")
        .arg(rmeta)
        .env("RUSTC_BOOTSTRAP", "1")
        .env(crate::rustc_entry::RAN_BY_MMRC, "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find_map(|l| l.strip_prefix("hash "))?;
    line.split_whitespace().next().map(str::to_owned)
}

/// Take a fallback slot (held until we exit: across `exec`, by the work), waiting if every
/// one is busy; a wait of [`fallback::CAP_NOTICE_AFTER`] or more is recorded. Under capped work
/// its slot is shared ([`fallback::SLOT_ENV`]). `None` without a usable state dir, or after
/// [`fallback::CAP_MAX_WAIT`]: then the work runs uncapped.
/// The once-per-cargo notice it may say is said only if `heard` ([`fall_back`]).
pub(crate) fn take_slot(
    dir: &Path,
    cargo_pid: u32,
    krate: &str,
    heard: bool,
) -> Option<fallback::FallbackSlot> {
    let started = Instant::now();
    let cap = u32::try_from(fallback::cap(dir)).unwrap_or(u32::MAX);
    let notice = |waited: Duration, waits_for: fallback::WaitsFor| {
        if heard {
            let reason = match waits_for {
                fallback::WaitsFor::Slot => {
                    format!("the daemon is unavailable. All {cap} slots are busy")
                }
                fallback::WaitsFor::Memory => {
                    "the daemon is unavailable. Memory is short".to_string()
                }
            };
            unmanaged_notice(dir, cargo_pid, krate, &reason, cap, waited);
        }
    };
    let slot = fallback::take(dir, &notice).ok()?;
    let waited = started.elapsed();
    if waited >= fallback::CAP_NOTICE_AFTER {
        let ev = WrapperEvent::CapWait {
            waited_ms: waited.as_millis() as u64,
        };
        events::record(dir, &ev, cargo_pid, krate);
    }
    slot
}

/// Record fallback `why` and say once per cargo that work runs unmanaged, if `heard`: what this
/// process prints reaches the user. A build script's stderr is cargo's to keep (shown only if
/// it fails), so a build script saying it first would leave the cargo's compiles silent.
pub(crate) fn fall_back(
    dir: &Path,
    cargo_pid: u32,
    krate: &str,
    why: WrapperFallback,
    heard: bool,
) {
    events::record(dir, &WrapperEvent::Fallback(why), cargo_pid, krate);
    if heard {
        let cap = u32::try_from(fallback::cap(dir)).unwrap_or(u32::MAX);
        unmanaged_notice(dir, cargo_pid, krate, why.describe(), cap, Duration::ZERO);
    }
}

/// Work of this cargo runs unmanaged (`reason`), through `cap` slots: said once per cargo
/// invocation, whichever compile says it first.
fn unmanaged_notice(
    dir: &Path,
    cargo_pid: u32,
    krate: &str,
    reason: &str,
    cap: u32,
    waited: Duration,
) {
    if !crate::notice::enabled_in(dir) {
        return;
    }
    let n = crate::notice::Notice {
        krate: krate.to_string(),
        waited_secs: u32::try_from(waited.as_secs()).unwrap_or(u32::MAX),
        state: crate::notice::WaitState::Unmanaged {
            reason: reason.to_string(),
            cap,
        },
        closing: false,
    };
    events::notice_once_keyed(dir, cargo_pid, "unmanaged", &crate::notice::render(&n));
}

/// Reach a daemon within `budget`: retried while one is expected;
/// with none expected, ask the service manager for one and reach that. The stream, and how
/// long retries took (if any); or why the work goes through the cap. `notice(waited)` runs
/// when the daemon is restarting.
pub(crate) fn connect_daemon(
    paths: &Paths,
    budget: Duration,
    notice: &dyn Fn(Duration),
) -> Result<(UnixStream, Option<Duration>), WrapperFallback> {
    let connected = |r: (connect::Reach, Option<Duration>)| match r {
        (connect::Reach::Connected(s), waited) => Some(Ok((s, waited))),
        (connect::Reach::Mismatch(h), _) => Some(Err(mismatched(&h))),
        (connect::Reach::Spent, _) => Some(Err(WrapperFallback::ReconnectBudget)),
        (connect::Reach::Down, _) => None,
    };
    // `Down`: no daemon is expected (none spent the budget), so one is asked for; one that came
    // up meanwhile is found by `start_on_demand` and waited for.
    if let Some(r) = connected(connect::reach_expected(paths, budget, &notice)) {
        return r;
    }
    if std::env::var_os("MMRC_AUTOSTART").is_some_and(|v| v == "0") {
        return Err(WrapperFallback::NoDaemon);
    }
    let start = match start_on_demand(paths, budget) {
        Err(e) if no_definition(&e) => return Err(WrapperFallback::NoDaemon),
        Err(_) => return Err(WrapperFallback::StartFailed),
        Ok(a) => a,
    };
    let pending = || start.pending(paths);
    // A daemon found listening was asked for by nobody: waiting for it is no restart, so no
    // notice says one is.
    let quiet = |_: Duration| {};
    let notice: &dyn Fn(Duration) = if start.asked() { notice } else { &quiet };
    match reach_with(paths, start.left().min(budget), notice, &pending) {
        // Waiting for a daemon asked for is no reconnect.
        (connect::Reach::Connected(s), _) => Ok((s, None)),
        (connect::Reach::Mismatch(h), _) => Err(mismatched(&h)),
        (connect::Reach::Down | connect::Reach::Spent, _) => {
            start.give_up(paths);
            Err(WrapperFallback::StartFailed)
        }
    }
}

/// A daemon that can't talk to this mmrc (its hello `daemon`): this process runs again as the
/// installed mmrc if that one can ([`crate::reexec::run_installed`]: no return then); else
/// the fallback.
fn mismatched(daemon: &crate::protocol::Hello) -> WrapperFallback {
    if let Some(e) = crate::reexec::run_installed(daemon, crate::protocol::Channel::Local) {
        eprintln!("mmrc: running the installed mmrc again failed: {e}");
    }
    WrapperFallback::VersionMismatch
}

/// The wrapper fallback a `GiveUp` other than `Restarting` stands for.
fn gave_up(why: GiveUpReason) -> WrapperFallback {
    match why {
        GiveUpReason::Stalled => WrapperFallback::HandlerStalled,
        GiveUpReason::Overloaded => WrapperFallback::Overloaded,
        GiveUpReason::QueueTimeout => WrapperFallback::QueueTimeout,
        // Only after output was relayed (before, it is resubmitted, or dropped with its
        // cargo).
        GiveUpReason::Restarting | GiveUpReason::CargoGone => WrapperFallback::NoDaemon,
    }
}

/// The jobserver `auth` names still exists ([`crate::daemon::jobserver::exists`]).
pub(crate) fn jobserver_exists(auth: &str) -> bool {
    crate::daemon::jobserver::exists(auth)
}

/// Test hook (`MMRC_TEST_WRAPPER_PARK=<path>`): after `RunLocal`, before its jobserver is
/// checked, write `<path>`, then wait for `<path>.go` ([`crate::daemon::hooks::wait_go`]).
#[cfg(feature = "test-hooks")]
fn park_after_run_local() {
    let Some(p) = std::env::var_os("MMRC_TEST_WRAPPER_PARK").map(PathBuf::from) else {
        return;
    };
    let _ = std::fs::write(&p, b"");
    let mut go = p.into_os_string();
    go.push(".go");
    crate::daemon::hooks::wait_go(Path::new(&go));
}

/// `MMRC_DISABLE=1`: plain rustc, uncounted.
fn disabled() -> bool {
    std::env::var_os("MMRC_DISABLE").is_some_and(|v| v == "1")
}

/// The `--crate-name` of a command line (`-` if none).
fn crate_name(args: &[OsString]) -> String {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let a = a.to_string_lossy();
        if a == "--crate-name" {
            return it
                .next()
                .map_or("-".into(), |n| n.to_string_lossy().into_owned());
        }
        if let Some(n) = a.strip_prefix("--crate-name=") {
            return n.to_string();
        }
    }
    "-".into()
}

/// Number of leading argv entries that are tools: `[rustc]` or `[clippy-driver, rustc]`.
fn tool_count(argv: &[OsString]) -> usize {
    let clippy = Path::new(&argv[0])
        .file_stem()
        .is_some_and(|s| s == "clippy-driver");
    if clippy && argv.len() > 1 { 2 } else { 1 }
}

/// Info-only invocations (`-vV`, none at all, a `--print` that stops rustc, or one with
/// nothing to compile), which go straight to rustc: not compiles, so neither admitted nor
/// counted. A compile that also prints (`--print=native-static-libs`) is a compile:
/// it runs capped ([`build_request`]).
pub(crate) fn info_only(args: &[OsString]) -> bool {
    if args.is_empty()
        || args
            .iter()
            .any(|a| matches!(a.as_encoded_bytes(), b"-vV" | b"-V" | b"--version"))
    {
        return true;
    }
    let kinds = print_kinds(args);
    if kinds.is_empty() {
        return false;
    }
    // Any other print request stops rustc once it is printed.
    kinds.iter().any(|k| !PRINTS_WHILE_COMPILING.contains(k)) || !has_input(args)
}

/// Whether rustc reads its source from stdin (the input `-`).
pub(crate) fn stdin_source(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "-")
}

/// The print requests rustc answers while it compiles (at link time), not instead of it.
const PRINTS_WHILE_COMPILING: [&[u8]; 2] = [b"native-static-libs", b"link-args"];

/// The kinds of a command line's `--print` requests (`--print K`, `--print=K`, either with
/// `=PATH`); a `--print` without a value has the empty kind.
fn print_kinds(args: &[OsString]) -> Vec<&[u8]> {
    let mut kinds = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let b = a.as_encoded_bytes();
        let v = if b == b"--print" {
            it.next().map_or(&b""[..], |v| v.as_encoded_bytes())
        } else if let Some(v) = b.strip_prefix(b"--print=") {
            v
        } else {
            continue;
        };
        kinds.push(v.split(|&c| c == b'=').next().unwrap_or_default());
    }
    kinds
}

/// Whether a command line has something to compile: an input file, or source on stdin. One
/// that can't be parsed is taken to (it goes the way of a compile).
fn has_input(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "-")
        || match crate::args::parse(args, Path::new("/")) {
            crate::args::Parsed::Args(a) => a.input.is_some(),
            crate::args::Parsed::Unsupported(_) => true,
        }
}

/// Whether `rustdoc` reads a `fifo:` jobserver ([`remaps::rustdoc_reads_fifo`]).
pub(crate) fn rustdoc_reads_fifo(rustdoc: &Path) -> bool {
    std::env::current_dir().is_ok_and(|cwd| {
        remaps::rustdoc_reads_fifo(rustdoc, &cwd, &utf8_env(), &config::paths().dir)
    })
}

/// The environment variables that are valid UTF-8 (what the remaps consult).
fn utf8_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// `argv` with `-C incremental=<dir>` added at the end.
fn with_incremental(argv: &[OsString], dir: &Path) -> Vec<OsString> {
    let mut flag = OsString::from("incremental=");
    flag.push(dir.as_os_str());
    let mut out = argv.to_vec();
    out.push("-C".into());
    out.push(flag);
    out
}

/// The daemon request, or `None` if argv, cwd or the environment is not valid UTF-8 (dropping or
/// mangling a value could make two different compiles share a key), the source comes from stdin
/// (which can't be keyed), or the compile also prints (`--print` output, which may go to a file,
/// is no output the store keeps), in which case rustc runs through the cap.
fn build_request(argv: &[OsString], ntools: usize, cargo_pid: u32) -> Option<Request> {
    if argv[ntools..].iter().any(|a| a == "-") || !print_kinds(&argv[ntools..]).is_empty() {
        return None;
    }
    let strings = |v: &[OsString]| -> Option<Vec<String>> {
        v.iter().map(|s| s.to_str().map(str::to_owned)).collect()
    };
    let env = std::env::vars_os()
        .map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect::<Option<Vec<_>>>()?;
    Some(Request {
        tools: strings(&argv[..ntools])?,
        args: strings(&argv[ntools..])?,
        cwd: std::env::current_dir()
            .ok()?
            .into_os_string()
            .into_string()
            .ok()?,
        env,
        cargo_pid,
    })
}

/// A read that ran into the socket's read timeout.
fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Replace this process with the real rustc and the original argv. Returns only on failure.
fn exec_rustc(argv: &[OsString]) -> i32 {
    exec_rustc_with(argv, &[])
}

/// [`exec_rustc`] with `env` set.
fn exec_rustc_with(argv: &[OsString], env: &[(&str, String)]) -> i32 {
    let err = crate::sys::exec(
        Command::new(&argv[0])
            .args(&argv[1..])
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env(crate::rustc_entry::RAN_BY_MMRC, "1"),
    );
    match run_by_argfile(argv, env, &err) {
        Some(code) => code,
        None => cannot_run(&argv[0], &err),
    }
}

/// Run a rustc (`argv`, with `env` set) whose command line the system refused as too long
/// (`err`) with its arguments in a file (`@<file>`, one a line), as cargo does when its own
/// spawn is refused: what mmrc adds can take a line over the limit that cargo's was under. Its
/// exit code; `None` if `err` is another error, or the arguments can't be put in a file.
fn run_by_argfile(argv: &[OsString], env: &[(&str, String)], err: &io::Error) -> Option<i32> {
    // `ERROR_FILENAME_EXCED_RANGE`: a command line over 32,767 characters.
    let too_long = if cfg!(windows) { 206 } else { libc::E2BIG };
    if err.raw_os_error() != Some(too_long) {
        return None;
    }
    let (tools, args) = argv.split_at(tool_count(argv));
    let mut text = String::new();
    for a in args {
        let a = a.to_str().filter(|a| !a.contains('\n'))?;
        text.push_str(a);
        text.push('\n');
    }
    let file = std::env::temp_dir().join(format!("mmrc-args-{}", std::process::id()));
    // A leftover of an earlier process of this pid.
    let _ = std::fs::remove_file(&file);
    std::fs::File::create_new(&file)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .ok()?;
    let mut at = OsString::from("@");
    at.push(&file);
    let st = Command::new(&tools[0])
        .args(&tools[1..])
        .arg(at)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env(crate::rustc_entry::RAN_BY_MMRC, "1")
        .status();
    let _ = std::fs::remove_file(&file);
    let st = st.ok()?;
    Some(match crate::sys::exit_signal(&st) {
        Some(sig) => die_of(sig),
        None => st.code().unwrap_or(1),
    })
}

/// Say that `program` could not be run (`err`): the exit code a shell gives (127 not found,
/// else 126).
fn cannot_run(program: &std::ffi::OsStr, err: &io::Error) -> i32 {
    eprintln!(
        "mmrc: could not execute `{}`: {err}",
        Path::new(program).display()
    );
    let name = Path::new(program);
    if err.kind() == io::ErrorKind::NotFound {
        // A mistyped command is run as a rustc; a real one is named by its path, or is one
        // of these.
        if name.components().count() == 1
            && !["rustc", "clippy-driver"]
                .iter()
                .any(|r| name == Path::new(r))
        {
            eprintln!("mmrc: unknown command? see `mmrc help`");
        }
        127
    } else {
        126
    }
}

/// The stderr this invocation printed, on every path: relayed from the daemon, replayed, or
/// from a rustc run here. Shared with the stderr pump's thread.
///
/// - An artifact notification (rustc's `--json=artifacts` lines) is printed once wherever it
///   comes from: cargo panics on one it sees twice.
/// - The other lines relayed (a remote leader's, up to its rmeta's) are
///   kept in order. An output that starts over (a rustc run here, a replayed hit) is not
///   printed while it repeats them, in order, from its start; from its first other line on,
///   everything is.
#[derive(Clone)]
struct Printed {
    inner: Arc<Mutex<PrintedLines>>,
    /// What relative paths are taken against, so the daemon's (absolute) and rustc's (as
    /// given) spellings of one file match.
    cwd: PathBuf,
}

#[derive(Default)]
struct PrintedLines {
    artifacts: HashSet<(PathBuf, String)>,
    /// The other lines relayed, in order.
    relayed: Vec<Vec<u8>>,
    /// An output that started over has repeated this many of `relayed` so far; `None` while
    /// relaying (or once it differed: `diverged`).
    repeated: Option<usize>,
    diverged: bool,
    /// Since the output last started over, a line spoke of an error.
    error: bool,
    /// Lines are held back from the first that says a file was [`refused`] on: `held`, for
    /// [`Ctx::unless_refused`].
    holding: bool,
    held: Vec<u8>,
}

impl Printed {
    fn new(cwd: PathBuf) -> Self {
        Printed {
            inner: Arc::default(),
            cwd,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PrintedLines> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Nothing was printed yet.
    fn is_empty(&self) -> bool {
        let g = self.lock();
        g.artifacts.is_empty() && g.relayed.is_empty()
    }

    /// The metadata file cargo was told is there, if it was.
    fn metadata(&self) -> Option<PathBuf> {
        let g = self.lock();
        let mut it = g.artifacts.iter();
        it.find(|(_, emit)| emit == "metadata")
            .map(|(p, _)| p.clone())
    }

    /// The output starts over: a rustc runs here, or a stored result is replayed.
    fn restart(&self) {
        let mut g = self.lock();
        g.repeated = Some(0);
        g.diverged = false;
        g.error = false;
    }

    fn hold(&self) {
        self.lock().holding = true;
    }

    /// The lines held back, and no more are.
    fn release(&self) -> Vec<u8> {
        let mut g = self.lock();
        g.holding = false;
        std::mem::take(&mut g.held)
    }

    /// Whether `line`, to be printed, is held back instead. What cargo acts on never is.
    fn holds(&self, line: &[u8]) -> bool {
        let mut g = self.lock();
        let held =
            g.holding && (!g.held.is_empty() || refused(line)) && is_artifact_line(line).is_none();
        if held {
            g.held.extend_from_slice(line);
        }
        held
    }

    /// Whether a line since [`Printed::restart`] spoke of an error.
    fn said_error(&self) -> bool {
        self.lock().error
    }

    /// Whether `line` may be printed: not an artifact notification printed before, nor a
    /// line an output that started over repeats ([`Printed`]). A line it allows counts as
    /// printed from now on.
    fn first(&self, line: &[u8]) -> bool {
        let mut g = self.lock();
        g.error |= crate::sys::says_error(line);
        if let Some((p, emit)) = is_artifact_line(line) {
            return g.artifacts.insert((self.cwd.join(p), emit));
        }
        match g.repeated {
            Some(n) if !g.diverged && g.relayed.get(n).is_some_and(|l| l == line) => {
                g.repeated = Some(n + 1);
                false
            }
            Some(_) => {
                g.diverged = true;
                true
            }
            None => {
                g.relayed.push(line.to_vec());
                true
            }
        }
    }

    /// `bytes` (whole lines) without the lines [`Printed::first`] drops; byte-exact when there
    /// are none.
    fn unseen<'a>(&self, bytes: &'a [u8]) -> std::borrow::Cow<'a, [u8]> {
        let lines: Vec<&[u8]> = bytes.split_inclusive(|&c| c == b'\n').collect();
        let keep: Vec<bool> = lines.iter().map(|l| self.first(l)).collect();
        if keep.iter().all(|&k| k) {
            return std::borrow::Cow::Borrowed(bytes);
        }
        let kept = lines
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(l, _)| *l);
        std::borrow::Cow::Owned(kept.flatten().copied().collect())
    }
}

/// Write to our own stdio and flush. Errors (e.g. cargo closed the pipe) are ignored.
fn emit(w: &mut dyn Write, bytes: &[u8]) {
    let _ = w.write_all(bytes);
    let _ = w.flush();
}

/// The daemon connection used for output frames; `None` once a write failed (or when not
/// caching), after which no more frames are sent.
type Sink = Arc<Mutex<Option<UnixStream>>>;

fn send(sink: &Sink, msg: &ClientMsg) {
    let mut guard = sink.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(s) = guard.as_mut()
        && write_frame(s, msg).is_err()
    {
        *guard = None;
    }
}

/// `RunLocal{cache: false}`: nothing of rustc's output is the daemon's, so
/// this process becomes rustc. The daemon hears `Started` with our own pid (the slot follows
/// it; the connection closes before the `exec`, and the daemon holds the slot until the pid
/// exits). As in [`run_local`], the watched rustc gets a process group of its own. Returns only
/// if rustc can't be executed, or with its exit code if it ran by argfile ([`run_by_argfile`]).
fn exec_uncached(
    argv: &[OsString],
    mut stream: UnixStream,
    env: &[(&str, String)],
    printed: &Printed,
) -> i32 {
    let started = ClientMsg::Started {
        pid: std::process::id(),
        threaded: crate::dev::several_threads(argv),
    };
    if write_frame(&mut stream, &started).is_err() {
        // The daemon is gone: nothing follows our pid; stay rustc's parent.
        return run_local(argv, None, false, printed, env);
    }
    // Only a pid the daemon follows may outlive the connection with the slot.
    match read_frame::<_, ServerMsg>(&mut stream) {
        Ok(ServerMsg::Watching(true)) => {}
        // Not followed: its rustc stays in our group too.
        Ok(_) => return run_local_in(argv, Some(stream), false, printed, env, false),
        Err(_) => return run_local(argv, None, false, printed, env),
    }
    // SAFETY: isatty has no memory effects; setpgid on ourselves only changes our group.
    #[cfg(unix)]
    if unsafe { libc::isatty(0) } == 0 {
        unsafe { libc::setpgid(0, 0) };
    }
    drop(stream);
    exec_rustc_with(argv, env)
}

/// Run rustc ourselves (inheriting env, including jobserver fds, and stdin; `env` overrides
/// variables), forwarding its stderr line by line and stdout chunk by chunk to our own stdio as
/// it arrives and, if `cache`, also to the daemon as frames. Stderr artifact lines `printed`
/// already are not printed again (the daemon still gets them). `stream` is
/// held (keeping the daemon's slot) until we exit; `None` runs without the daemon. Returns
/// rustc's exit code; a rustc killed by a signal kills us with it ([`die_of`]).
///
/// The daemon hears `Started{pid}` right after the spawn: the slot follows that rustc, also if
/// we die. A rustc the daemon watches gets a process group of its own, which the daemon signals
/// if our cargo dies: a Ctrl-C reaches it that way, a Ctrl-Z not at all. (Cargo gives its rustc
/// no terminal on stdin; run by hand with one, it stays in our group.) Without the daemon (a
/// fallback), or with one that doesn't follow it, rustc stays in our group: nothing else would
/// stop it with its cargo, and a Ctrl-C reaches it.
///
fn run_local(
    argv: &[OsString],
    stream: Option<UnixStream>,
    cache: bool,
    printed: &Printed,
    env: &[(&str, String)],
) -> i32 {
    run_local_in(argv, stream, cache, printed, env, true)
}

/// [`run_local`] for a rustc with several front-end threads ([`crate::dev::with_threads`]);
/// `None` if the compiler crashed, which with one thread it may not.
fn run_threaded(
    argv: &[OsString],
    stream: UnixStream,
    cache: bool,
    printed: &Printed,
    env: &[(&str, String)],
) -> Option<i32> {
    match run_child(argv, Some(stream), cache, printed, env, true) {
        (code, signal) if crashed(code, signal) => None,
        (_, Some(sig)) => Some(die_of(sig)),
        (code, None) => Some(code),
    }
}

/// Whether a rustc that ended with `code`, by `signal` if one ended it, crashed by itself: it
/// panicked, or died of a fault of its own. Nobody stopped it, and the source is not at fault.
fn crashed(code: i32, signal: Option<i32>) -> bool {
    #[cfg(unix)]
    let fault = signal
        .is_some_and(|s| [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT, libc::SIGILL].contains(&s));
    // An exception's code, as Windows gives it, but for a Ctrl-C's.
    #[cfg(windows)]
    let fault = code as u32 >> 28 == 0xC && code as u32 != 0xC000_013A;
    fault || (signal.is_none() && code == 101)
}

/// [`run_local`]; rustc gets a process group of its own only if `group` allows it.
fn run_local_in(
    argv: &[OsString],
    stream: Option<UnixStream>,
    cache: bool,
    printed: &Printed,
    env: &[(&str, String)],
    group: bool,
) -> i32 {
    match run_child(argv, stream, cache, printed, env, group) {
        (_, Some(sig)) => die_of(sig),
        (code, None) => code,
    }
}

/// [`run_local_in`], giving rustc's exit code and the signal that ended it, if one did.
fn run_child(
    argv: &[OsString],
    mut stream: Option<UnixStream>,
    cache: bool,
    printed: &Printed,
    env: &[(&str, String)],
    group: bool,
) -> (i32, Option<i32>) {
    // Its output starts over: what it repeats of the lines relayed already is not printed.
    printed.restart();
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env(crate::rustc_entry::RAN_BY_MMRC, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: isatty has no memory effects.
    #[cfg(unix)]
    let grouped = group && stream.is_some() && unsafe { libc::isatty(0) } == 0;
    #[cfg(unix)]
    if grouped {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    // Windows has no process groups to leave: rustc stays in cargo's job.
    #[cfg(windows)]
    let grouped = {
        let _ = group;
        false
    };
    let mut child = match spawn_rustc(&mut cmd, argv, printed, &mut Command::spawn) {
        Ok(c) => c,
        Err(code) => return (code, None),
    };
    // Tests name another process, to check the daemon believes only ours.
    #[cfg(feature = "test-hooks")]
    let started = std::env::var("MMRC_TEST_STARTED_PID")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(child.id());
    #[cfg(not(feature = "test-hooks"))]
    let started = child.id();
    let threaded = crate::dev::several_threads(argv);
    let told = stream.as_mut().map(|s| tell_started(s, started, threaded));
    if grouped && matches!(told, Some(Told::Watching(false) | Told::Gone)) {
        // rustc left our process group for the daemon to watch, and the daemon is gone or
        // doesn't follow it: nothing would stop it with its cargo. It has only just started
        // and none of its output was read: stop it, and run it again in our group (unless it
        // was done already, which is also why a daemon can't follow it). It keeps
        // the jobserver it was given (`env`): the daemon admitted it (a restarted daemon
        // keeps that FIFO for its grace), so it still runs managed. SAFETY: signals the
        // process group of our own child, which is its own.
        #[cfg(unix)]
        unsafe {
            libc::kill(-(child.id() as crate::sys::Pid), libc::SIGKILL)
        };
        #[cfg(windows)]
        let _ = child.kill();
        #[cfg(unix)]
        let done = crate::pool::wait_exited(child.id() as crate::sys::Pid) == Some(1);
        #[cfg(windows)]
        let done = false;
        if !done {
            let _ = child.wait();
            if matches!(told, Some(Told::Gone)) {
                return run_child(argv, None, false, printed, env, true);
            }
            // Still under the daemon's slot (and caching), which ends with the connection.
            return run_child(argv, stream, cache, printed, env, false);
        }
    }
    if matches!(told, Some(Told::Gone)) {
        // The daemon is gone: rustc runs on, its output still ours.
        stream = None;
    }
    let frames: Sink = Arc::new(Mutex::new(match &stream {
        Some(s) if cache => s.try_clone().ok(),
        _ => None,
    }));

    let out = spawn_or_return(
        OutPump {
            reader: child.stdout.take().expect("piped stdout"),
            frames: frames.clone(),
        },
        OutPump::run,
    );
    let err = spawn_or_return(
        ErrPump {
            reader: child.stderr.take().expect("piped stderr"),
            frames: frames.clone(),
            printed: printed.clone(),
        },
        ErrPump::run,
    );
    drain(out, err, &mut io::stdout(), &mut io::stderr());

    let (code, max_rss, signal) = reap(&mut child);
    if signal.is_some() {
        // We may die of it too.
        emit(&mut io::stderr(), &printed.release());
    }
    let exit = ClientMsg::Exit {
        code: crate::sys::death_code(code, printed.said_error()),
        max_rss,
    };
    if let Some(mut stream) = stream {
        if cache {
            send(&frames, &exit);
            let healthy = frames.lock().unwrap_or_else(|p| p.into_inner()).is_some();
            if healthy {
                wait_for_ack(stream);
            }
        } else {
            // Informational only: the daemon does not acknowledge uncached runs.
            let _ = write_frame(&mut stream, &exit);
        }
    }
    (code, signal)
}

/// How the daemon took a `Started` ([`tell_started`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Told {
    /// Its answer: whether it follows the pid.
    Watching(bool),
    /// No answer within [`WATCHING_TIMEOUT`]: taken as followed.
    Late,
    /// The daemon is gone (or confused): the write or the read failed.
    Gone,
}

/// Send `Started{pid, threaded}` on `stream` and read the daemon's `Watching` answer.
fn tell_started(stream: &mut UnixStream, pid: u32, threaded: bool) -> Told {
    if write_frame(stream, &ClientMsg::Started { pid, threaded }).is_err() {
        return Told::Gone;
    }
    if stream
        .set_read_timeout(Some(WATCHING_TIMEOUT.min(daemon_timeout())))
        .is_err()
    {
        return Told::Late;
    }
    loop {
        match read_frame::<_, ServerMsg>(stream) {
            Ok(ServerMsg::Watching(w)) => return Told::Watching(w),
            Ok(ServerMsg::Heartbeat | ServerMsg::Notice(_)) => continue,
            Err(e) if is_timeout(&e) => return Told::Late,
            _ => return Told::Gone,
        }
    }
}

/// Pauses before each retry of a rustc that could not be spawned after artifact lines were
/// printed ([`spawn_rustc`]).
const SPAWN_RETRIES: [Duration; 4] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
];

/// Spawn rustc as `cmd` (with `spawn`), or the exit code to end with. A spawn that fails
/// before anything was printed execs rustc (`argv`) instead, as every fallback does. After
/// artifact lines were printed (`printed`: relayed from a leader, or the cap after output),
/// an exec'd rustc would print them again and cargo would panic: the spawn is retried after
/// short pauses (it fails for want of processes or memory), and if it keeps failing the
/// compile fails, as plain cargo's would.
fn spawn_rustc(
    cmd: &mut Command,
    argv: &[OsString],
    printed: &Printed,
    spawn: &mut dyn FnMut(&mut Command) -> io::Result<std::process::Child>,
) -> Result<std::process::Child, i32> {
    let mut err = match spawn(cmd) {
        Ok(c) => return Ok(c),
        Err(_) if printed.is_empty() => return Err(exec_rustc(argv)),
        Err(e) => e,
    };
    for pause in SPAWN_RETRIES {
        std::thread::sleep(pause);
        match spawn(cmd) {
            Ok(c) => return Ok(c),
            Err(e) => err = e,
        }
    }
    Err(cannot_run(&argv[0], &err))
}

/// Die of signal `sig` as rustc did (cargo then reports the signal, as with plain rustc, not
/// exit code 128 + n): its default action restored and unblocked, without a core dump of our
/// own. Returns 128 + `sig` only if that did not end this process.
#[cfg(unix)]
pub(crate) fn die_of(sig: libc::c_int) -> i32 {
    // SAFETY: plain libc calls on this process; the structs are zeroed, then filled.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_CORE, &mut lim) == 0 {
            lim.rlim_cur = 0;
            libc::setrlimit(libc::RLIMIT_CORE, &lim);
        }
        libc::signal(sig, libc::SIG_DFL);
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(sig);
    }
    128 + sig
}

/// Windows: no signal ends a process.
#[cfg(windows)]
pub(crate) fn die_of(sig: i32) -> i32 {
    128 + sig
}

/// Wait for `child`: its exit code and its peak working set in bytes (0 if unknown). No
/// signal kills a Windows process.
#[cfg(windows)]
fn reap(child: &mut std::process::Child) -> (i32, u64, Option<i32>) {
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
    let peak = crate::sys::windows::peak_rss(child).unwrap_or(0);
    (code, peak, None)
}

/// Wait for `child` with `wait4`: its exit code (128 + n if signal n killed it), its peak RSS
/// in bytes (`ru_maxrss`: bytes on macOS, KiB on Linux; 0 if unknown; on macOS its peak
/// footprint if that is more), and the signal that killed it, if one did.
#[cfg(unix)]
fn reap(child: &mut std::process::Child) -> (i32, u64, Option<libc::c_int>) {
    let pid = child.id() as crate::sys::Pid;
    let mut status = 0;
    // What was compressed is in no RSS; the footprint can be read until the child is reaped.
    #[cfg(target_os = "macos")]
    let peak = crate::sys::footprint_at_exit(pid).unwrap_or(0);
    #[cfg(not(target_os = "macos"))]
    let peak = 0;
    // SAFETY: an all-zero rusage is valid for wait4 to fill.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: waits for our own child, filling `status` and `ru`.
        let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
        if r == pid {
            break;
        }
        if r < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        // Not reapable here (cannot happen for our own child): ask std.
        let st = child.wait().ok();
        let sig = st.and_then(|s| crate::sys::exit_signal(&s));
        let code = st.and_then(|s| s.code()).or(sig.map(|n| 128 + n));
        return (code.unwrap_or(1), 0, sig);
    }
    let (code, sig) = if libc::WIFEXITED(status) {
        (libc::WEXITSTATUS(status), None)
    } else if libc::WIFSIGNALED(status) {
        let sig = libc::WTERMSIG(status);
        (128 + sig, Some(sig))
    } else {
        (1, None)
    };
    let unit = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let rss = u64::try_from(ru.ru_maxrss).unwrap_or(0) * unit;
    (code, rss.max(peak), sig)
}

/// Run `run(item)` on a new thread; if the thread cannot be created, hand `item` back so the
/// caller can run it itself.
fn spawn_or_return<T: Send + 'static>(item: T, run: fn(T)) -> Result<JoinHandle<()>, T> {
    let slot = Arc::new(Mutex::new(Some(item)));
    let theirs = slot.clone();
    let spawned = std::thread::Builder::new().spawn(move || {
        let item = theirs.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(item) = item {
            run(item);
        }
    });
    spawned.map_err(|_| {
        // The closure never ran (it was dropped), so the item is still here.
        let item = slot.lock().unwrap_or_else(|p| p.into_inner()).take();
        item.expect("thread was never created")
    })
}

/// Wait for both pumps to finish. A pump whose thread could not be created runs here instead,
/// while the other's thread runs; with neither thread created, both run here together
/// ([`pump_both`], copying to `stdout` and `stderr`).
fn drain(
    out: Result<JoinHandle<()>, OutPump>,
    err: Result<JoinHandle<()>, ErrPump>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) {
    let (out, err) = match (out, err) {
        (Err(out), Err(err)) => return pump_both(out, err, stdout, stderr),
        (out, err) => (out.map_err(OutPump::run), err.map_err(ErrPump::run)),
    };
    if let Ok(h) = out {
        let _ = h.join();
    }
    if let Ok(h) = err {
        let _ = h.join();
    }
}

/// Both pumps on this thread: each pipe is read as `poll` finds output on it, so rustc never
/// waits on a full pipe while the other is read. stdout goes to `stdout` chunk by chunk, stderr
/// to `stderr` line by line (a last line without its newline once the pipe closes).
fn pump_both(mut out: OutPump, mut err: ErrPump, stdout: &mut dyn Write, stderr: &mut dyn Write) {
    let raw = [
        crate::sys::raw_pipe(&out.reader),
        crate::sys::raw_pipe(&err.reader),
    ];
    let mut open = [true, true];
    let mut buf = vec![0u8; CHUNK];
    let mut line = Vec::new();
    while open.iter().any(|o| *o) {
        let ready = match crate::sys::wait_readable(&[0, 1].map(|i| open[i].then_some(raw[i]))) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for i in 0..2 {
            if !open[i] || !ready[i] {
                continue;
            }
            let read = if i == 0 {
                out.reader.read(&mut buf)
            } else {
                err.reader.read(&mut buf)
            };
            match read {
                Ok(0) => open[i] = false,
                Ok(n) if i == 0 => out.chunk(stdout, &buf[..n]),
                Ok(n) => {
                    line.extend_from_slice(&buf[..n]);
                    while let Some(at) = line.iter().position(|b| *b == b'\n') {
                        let rest = line.split_off(at + 1);
                        ErrPump::line(&err.frames, &err.printed, stderr, &line);
                        line = rest;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => open[i] = false,
            }
        }
    }
    if !line.is_empty() {
        ErrPump::line(&err.frames, &err.printed, stderr, &line);
    }
}

/// Copies rustc's stdout chunk by chunk to ours (and to the daemon).
struct OutPump {
    reader: ChildStdout,
    frames: Sink,
}

impl OutPump {
    fn run(mut self) {
        let mut buf = vec![0u8; CHUNK];
        loop {
            match self.reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.chunk(&mut io::stdout().lock(), &buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    /// One chunk of stdout: to `to` and to the daemon.
    fn chunk(&self, to: &mut dyn Write, bytes: &[u8]) {
        emit(to, bytes);
        send(&self.frames, &ClientMsg::Stdout(bytes.to_vec()));
    }
}

/// Copies rustc's stderr line by line to ours (dropping already-printed artifact
/// notifications) and to the daemon (every line).
struct ErrPump {
    reader: ChildStderr,
    frames: Sink,
    printed: Printed,
}

impl ErrPump {
    fn run(self) {
        let mut reader = BufReader::new(self.reader);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => Self::line(&self.frames, &self.printed, &mut io::stderr().lock(), &line),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    /// One line of stderr: to `to` unless `printed` printed it already (an artifact
    /// notification), and to the daemon (`frames`), which gets every line for the entry it
    /// stores.
    fn line(frames: &Sink, printed: &Printed, to: &mut dyn Write, line: &[u8]) {
        if printed.first(line) && !printed.holds(line) {
            emit(to, line);
        }
        send(frames, &ClientMsg::Stderr(line.to_vec()));
    }
}

/// Make-style flags (`CARGO_MAKEFLAGS`, `MAKEFLAGS`, `MFLAGS`) pointing at the jobserver `auth`
/// (`fifo:<path>`): every `--jobserver-auth=`/`--jobserver-fds=` token becomes one
/// `--jobserver-auth=<auth>` (at the first one's place), added if there is none (before make's
/// `--` variable overrides). Every other token, `-j`/`-jN` included, is kept in order.
pub fn rewrite_makeflags(flags: &str, auth: &str) -> String {
    let ours = format!("--jobserver-auth={auth}");
    let mut out: Vec<&str> = Vec::new();
    let mut placed = false;
    for tok in flags.split_ascii_whitespace() {
        if tok.starts_with("--jobserver-auth=") || tok.starts_with("--jobserver-fds=") {
            if !placed {
                out.push(&ours);
                placed = true;
            }
        } else {
            out.push(tok);
        }
    }
    if !placed {
        let at = out.iter().position(|t| *t == "--").unwrap_or(out.len());
        out.insert(at, &ours);
    }
    out.join(" ")
}

/// The jobserver variables to set for rustc so it draws on the daemon's jobserver `auth`, given
/// the current values (`get`): each of `CARGO_MAKEFLAGS`, `MAKEFLAGS`, `MFLAGS` that is set is
/// rewritten; with neither of the first two set, `CARGO_MAKEFLAGS` is set.
pub fn jobserver_env(
    get: impl Fn(&str) -> Option<String>,
    auth: &str,
) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    for name in ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"] {
        if let Some(v) = get(name) {
            env.push((name, rewrite_makeflags(&v, auth)));
        }
    }
    if !env.iter().any(|(k, _)| *k != "MFLAGS") {
        env.push(("CARGO_MAKEFLAGS", rewrite_makeflags("-j", auth)));
    }
    env
}

/// Wait up to [`INGEST_ACK_TIMEOUT`] for `IngestAck`, so the next cargo unit can hit the entry.
fn wait_for_ack(mut stream: UnixStream) {
    let deadline = Instant::now() + INGEST_ACK_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return;
        }
        match read_frame::<_, ServerMsg>(&mut stream) {
            Ok(ServerMsg::IngestAck) | Err(_) => return,
            Ok(_) => continue,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_util::os;

    #[test]
    fn incremental_is_added_at_the_end() {
        let argv = os(&["rustc", "--crate-name", "a", "src/lib.rs"]);
        assert_eq!(
            with_incremental(&argv, Path::new("/t/debug/incremental")),
            os(&[
                "rustc",
                "--crate-name",
                "a",
                "src/lib.rs",
                "-C",
                "incremental=/t/debug/incremental"
            ])
        );
    }

    /// A context for compile `argv` under cargo `cargo_pid`, state in `dir`.
    fn ctx(dir: &Path, argv: &[&str], cargo_pid: u32, fifo_jobserver: bool) -> Ctx {
        Ctx {
            paths: Paths {
                dir: dir.to_path_buf(),
                socket: dir.join("d.sock"),
                config_file: dir.join("none.toml"),
            },
            argv: os(argv),
            cargo_pid,
            krate: "t".into(),
            exec_uncached: false,
            fifo_jobserver,
            shown: std::cell::RefCell::new(Shown::default()),
            printed: Printed::new(dir.to_path_buf()),
            answers: std::cell::RefCell::default(),
            waits: std::cell::RefCell::default(),
        }
    }

    /// Metadata cargo was told of, compiled again: the same crate is fine, another one fails
    /// the unit rather than leave dependents that can't find it.
    #[test]
    fn a_second_compile_gives_the_same_crate_or_fails() {
        let td = tempfile::tempdir().unwrap();
        let (src, out) = (td.path().join("p.rs"), td.path().join("libp.rmeta"));
        let c = ctx(td.path(), &["rustc"], 1, true);
        let compile = |code: &str| {
            std::fs::write(&src, code).unwrap();
            let done = Command::new("rustc")
                .args(["--crate-name=p", "--crate-type=lib", "--emit=metadata"])
                .arg("-o")
                .args([&out, &src])
                .status()
                .unwrap();
            i32::from(!done.success())
        };
        assert_eq!(compile("pub fn a() {}"), 0);
        // Nothing was said of it yet.
        assert_eq!(c.same_again(|| compile("pub fn b() {}")), 0);
        let said = serde_json::json!({"artifact": out, "emit": "metadata"}).to_string();
        assert!(c.printed.first(said.as_bytes()));
        assert_eq!(c.printed.metadata(), Some(out.clone()));
        assert_eq!(c.same_again(|| compile("pub fn b() {}")), 0);
        let kept = |x: &str| {
            let name = format!("t-{}.{x}", std::process::id());
            std::fs::read(td.path().join(TWICE_DIR).join(name))
        };
        assert!(
            kept("first").is_err(),
            "the same twice: nothing to look into"
        );
        c.answered(&Ok(ServerMsg::Follow));
        let b = std::fs::read(&out).unwrap();
        assert_eq!(c.same_again(|| compile("pub fn c() {}")), 1);
        assert_eq!(kept("first").unwrap(), b);
        assert_eq!(kept("second").unwrap(), std::fs::read(&out).unwrap());
        assert_eq!(kept("txt").unwrap(), b"another build's compile\nrustc");
        assert_eq!(c.same_again(|| 101), 101);
        assert!(kept("first").is_err());
    }

    const ARTIFACT: &[u8] = b"{\"artifact\":\"/x/libp.rmeta\",\"emit\":\"metadata\"}\n";

    /// With neither pump's thread created, both pipes are still read as output arrives: a
    /// rustc that fills stdout before it writes stderr finishes, and everything is copied.
    #[test]
    fn both_pumps_inline_drain_both_pipes() {
        let td = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "yes o | head -c 300000; yes e | head -c 300000 >&2; echo end >&2",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let frames: Sink = Arc::new(Mutex::new(None));
        let out = OutPump {
            reader: child.stdout.take().unwrap(),
            frames: frames.clone(),
        };
        let err = ErrPump {
            reader: child.stderr.take().unwrap(),
            frames,
            printed: Printed::new(td.path().to_path_buf()),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut o, mut e) = (Vec::new(), Vec::new());
            drain(Err(out), Err(err), &mut o, &mut e);
            let _ = tx.send((o, e));
        });
        let got = rx.recv_timeout(Duration::from_secs(30));
        if got.is_err() {
            let _ = child.kill();
        }
        let _ = child.wait();
        let (o, e) = got.expect("both pipes drained");
        assert_eq!(o.len(), 300000);
        assert!(o.iter().all(|&b| b == b'o' || b == b'\n'));
        assert_eq!(e.len(), 300004);
        assert!(e.ends_with(b"\nend\n"));
    }

    /// The lines relayed before a rustc runs here (a remote leader's, through
    /// its rmeta's) are not printed again while that rustc repeats them in order; from its
    /// first other line on, everything is. A line repeated later on is printed.
    #[test]
    fn output_starting_over_prints_no_relayed_line_twice() {
        let p = Printed::new("/".into());
        let (a, b, c) = (
            &b"warning: a\n"[..],
            &b"warning: b\n"[..],
            &b"warning: c\n"[..],
        );
        for l in [a, b, ARTIFACT] {
            assert!(p.first(l), "relayed");
        }
        assert!(!p.is_empty(), "not exec'd after relayed lines");
        p.restart();
        assert_eq!(
            [a, b, ARTIFACT, c, a].map(|l| p.first(l)),
            [false, false, false, true, true]
        );
        // One that differs from its first line on prints every line.
        p.restart();
        assert_eq!([b, a].map(|l| p.first(l)), [true, true]);
        // Without relayed lines nothing but artifacts is dropped.
        let q = Printed::new("/".into());
        q.restart();
        assert_eq!([a, a].map(|l| q.first(l)), [true, true]);
    }

    /// A compile macOS refused a file is repeated once; its errors are not printed, but what cargo
    /// acts on is, and once only.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_compile_refused_a_file_is_repeated() {
        const NO: &str = "echo 'error: x.rs: Operation not permitted (os error 1)' >&2; exit 1";
        let d = tempfile::tempdir().unwrap();
        let tries = d.path().join("tries");
        let count = || std::fs::read_to_string(&tries).map_or(0, |s| s.lines().count());
        let run = |then: &str| {
            let _ = std::fs::remove_file(&tries);
            let script = format!(
                "echo t >> {t}; [ $(wc -l < {t}) -gt 1 ] && {{ {then}; }}; {NO}",
                t = tries.display()
            );
            let c = ctx(
                d.path(),
                &["/bin/sh", "-c", &script],
                std::os::unix::process::parent_id(),
                false,
            );
            let code =
                c.unless_refused(&c.argv, || run_local(&c.argv, None, false, &c.printed, &[]));
            (code, count(), c.printed.release().len())
        };
        assert_eq!(run("exit 0"), (0, 2, 0));
        // Refused for good: the second one's errors are printed, and it stays at that.
        assert_eq!(run("true"), (1, 2, 0));

        let p = Printed::new("/".into());
        p.hold();
        let no = &b"error: Operation not permitted (os error 1)\n"[..];
        assert!(!p.holds(b"error: other\n"));
        assert!(p.holds(no) && p.holds(b"error: other\n") && !p.holds(ARTIFACT));
        assert!(p.release().starts_with(no));
        assert!(!p.holds(no));
    }

    /// After artifact lines were printed, a rustc that can't be spawned is never exec'd (it
    /// would print them again: cargo panics). The spawn is retried; if it keeps failing the
    /// compile fails. Before anything was printed, rustc is exec'd as ever (here a missing
    /// one: 127). The exec runs in a child test process, whose signal state it changes.
    #[test]
    fn spawn_failure_after_artifacts_never_execs() {
        let d = tempfile::tempdir().unwrap();
        let st = child_test("spawn_failure_after_artifacts_child", d.path());
        assert!(st.success(), "{st:?}");
        assert!(d.path().join("done").exists(), "the child ran no test");
        // SAFETY: reads this process's SIGPIPE action into a zeroed struct.
        let pipe = unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut old);
            old.sa_sigaction
        };
        assert_eq!(pipe, libc::SIG_IGN, "SIGPIPE is still ignored here");
    }

    /// The child of [`spawn_failure_after_artifacts_never_execs`].
    #[test]
    #[ignore = "run by spawn_failure_after_artifacts_never_execs"]
    fn spawn_failure_after_artifacts_child() {
        let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
            return;
        };
        let d = dir.as_path();
        let argv = os(&["/nonexistent/mmrc-test/rustc"]);
        let printed = Printed::new(d.to_path_buf());
        let tries = std::cell::Cell::new(0);
        let mut never = |_: &mut Command| {
            tries.set(tries.get() + 1);
            Err(io::Error::from_raw_os_error(libc::EAGAIN))
        };
        let mut cmd = Command::new(&argv[0]);
        let r = spawn_rustc(&mut cmd, &argv, &printed, &mut never);
        assert_eq!(
            (r.err(), tries.get()),
            (Some(127), 1),
            "nothing printed: exec'd"
        );
        assert!(printed.first(ARTIFACT));
        tries.set(0);
        let mut cmd = Command::new(&argv[0]);
        let r = spawn_rustc(&mut cmd, &argv, &printed, &mut never);
        assert_eq!(r.err(), Some(126));
        assert!(tries.get() > 1, "not retried");
        let mut tries = 0;
        let mut once = |_: &mut Command| {
            tries += 1;
            if tries == 1 {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            Command::new("/bin/sh").args(["-c", "exit 7"]).spawn()
        };
        let mut cmd = Command::new(&argv[0]);
        let mut child = spawn_rustc(&mut cmd, &argv, &printed, &mut once).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
        std::fs::write(d.join("done"), "").unwrap();
    }

    /// A command line over the system's limit runs with its arguments in a file, which is gone
    /// afterwards. In a child process: a failed exec changes the signal actions.
    #[test]
    fn too_long_a_line_runs_by_argfile() {
        let d = tempfile::tempdir().unwrap();
        let st = child_test("too_long_a_line_child", d.path());
        assert!(st.success(), "{st:?}");
        let got = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert_eq!(got.lines().count(), 2000);
        assert!(got.lines().next().unwrap().starts_with("--cfg=0 "));
    }

    /// The child of [`too_long_a_line_runs_by_argfile`].
    #[test]
    #[ignore = "run by too_long_a_line_runs_by_argfile"]
    fn too_long_a_line_child() {
        use crate::sys::fs::PermissionsExt;
        let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
            return;
        };
        let rustc = dir.join("rustc");
        let script =
            "#!/bin/sh\ncat \"${1#@}\" > \"${0%/*}/args\"\necho \"$1\" > \"${0%/*}/at\"\nexit 9\n";
        std::fs::write(&rustc, script).unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        // 8 MB: over macOS's limit (1 MB) and Linux's largest (6 MB).
        let mut argv = vec![rustc.into_os_string()];
        argv.extend((0..2000).map(|i| OsString::from(format!("--cfg={i} {}", "x".repeat(4000)))));
        assert_eq!(exec_rustc(&argv), 9);
        let at = std::fs::read_to_string(dir.join("at")).unwrap();
        assert!(!Path::new(at.trim().trim_start_matches('@')).exists());
    }

    const CHILD_DIR: &str = "MMRC_WRAPPER_TEST_DIR";

    /// Run `wrapper::tests::<name>` (ignored) in a child test process with [`CHILD_DIR`] =
    /// `dir`: its exit status.
    fn child_test(name: &str, dir: &Path) -> std::process::ExitStatus {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("wrapper::tests::{name}"), "--ignored"])
            .env(CHILD_DIR, dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
    }

    /// A rustc killed by a signal is reported to cargo as that signal (the wrapper dies
    /// of it too), not as exit code 128 + n.
    #[test]
    fn signal_death_passed_on() {
        let d = tempfile::tempdir().unwrap();
        let st = child_test("signal_death_child", d.path());
        assert_eq!(crate::sys::exit_signal(&st), Some(libc::SIGTERM), "{st:?}");
    }

    /// The child of [`signal_death_passed_on`].
    #[test]
    #[ignore = "run by signal_death_passed_on"]
    fn signal_death_child() {
        let Some(dir) = std::env::var_os(CHILD_DIR) else {
            return;
        };
        let argv = os(&["/bin/sh", "-c", "kill -TERM $$"]);
        let code = run_local(&argv, None, false, &Printed::new(dir.into()), &[]);
        std::process::exit(code);
    }

    /// The wrapper's own cap execs rustc naming its fallback slot,
    /// so a cargo run under it (a proc macro's) shares the slot instead of waiting for it.
    #[test]
    fn cap_names_its_slot() {
        let d = tempfile::tempdir().unwrap();
        let st = child_test("cap_names_its_slot_child", d.path());
        assert!(st.success(), "{st:?}");
        let got = std::fs::read_to_string(d.path().join("slot")).unwrap();
        let (n, fd) = got.split_once(':').unwrap_or_else(|| panic!("{got:?}"));
        assert!(
            n.parse::<usize>().is_ok() && fd.parse::<i32>().is_ok(),
            "{got:?}"
        );
    }

    /// So does the cap after output was relayed.
    #[test]
    fn cap_after_output_names_its_slot() {
        let d = tempfile::tempdir().unwrap();
        let c = ctx(
            d.path(),
            &["/bin/sh", "-c", &slot_script(d.path())],
            1,
            true,
        );
        assert_eq!(c.cap_run_local(WrapperFallback::NoDaemon), 0);
        let got = std::fs::read_to_string(d.path().join("slot")).unwrap();
        assert!(got.contains(':'), "{got:?}");
    }

    /// Writes the slot it was given to `slot` in `dir`.
    fn slot_script(dir: &Path) -> String {
        format!(
            "printf %s \"$MMRC_FALLBACK_SLOT\" > '{}'",
            dir.join("slot").display()
        )
    }

    /// The child of [`cap_names_its_slot`].
    #[test]
    #[ignore = "run by cap_names_its_slot"]
    fn cap_names_its_slot_child() {
        let Some(dir) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
            return;
        };
        let mut c = ctx(&dir, &["/bin/sh", "-c", &slot_script(&dir)], 1, true);
        c.exec_uncached = true;
        std::process::exit(c.cap(WrapperFallback::NoDaemon));
    }

    /// Writes its process group to `out`; with `stays`, leading one of its own, it then runs
    /// until it is stopped.
    fn pgid_script(out: &Path, stays: bool) -> String {
        let stay = if stays { "[ $g -ne $$ ] ||" } else { "true ||" };
        format!(
            "g=$(ps -o pgid= -p $$); echo $g > '{}'; {stay} exec sleep 600",
            out.display()
        )
    }

    /// A rustc put in a process group of its own for the daemon to watch,
    /// whose `Started` could not be sent (the daemon went away), is run again in ours: nothing
    /// else would stop it with its cargo.
    #[test]
    fn rustc_unwatched_stays_in_our_group() {
        if unsafe { libc::isatty(0) } != 0 {
            return; // With a terminal, rustc keeps our group anyway.
        }
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("pgid");
        let script = pgid_script(&out, true);
        let argv = os(&["/bin/sh", "-c", &script]);
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        let printed = Printed::new(d.path().to_path_buf());
        assert_eq!(run_local(&argv, Some(ours), true, &printed, &[]), 0);
        let pgid: i32 = std::fs::read_to_string(&out)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(pgid, unsafe { libc::getpgrp() });
    }

    /// The daemon answers each `Started` whether it follows the pid. A
    /// rustc it doesn't follow is run again in our group (so its cargo's end reaches it),
    /// still under the daemon's connection; one it follows keeps a group of its own.
    #[test]
    fn rustc_not_followed_runs_in_our_group() {
        if unsafe { libc::isatty(0) } != 0 {
            return; // With a terminal, rustc keeps our group anyway.
        }
        for watching in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let out = d.path().join("pgid");
            let script = pgid_script(&out, !watching);
            let argv = os(&["/bin/sh", "-c", &script]);
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            let daemon = std::thread::spawn(move || {
                let mut started = 0;
                while let Ok(m) = read_frame::<_, ClientMsg>(&mut theirs) {
                    if let ClientMsg::Started { .. } = m {
                        started += 1;
                        write_frame(&mut theirs, &ServerMsg::Watching(watching)).unwrap();
                    }
                }
                started
            });
            let printed = Printed::new(d.path().to_path_buf());
            assert_eq!(run_local(&argv, Some(ours), false, &printed, &[]), 0);
            let started = daemon.join().unwrap();
            let pgid: i32 = std::fs::read_to_string(&out)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let ours = unsafe { libc::getpgrp() };
            if watching {
                assert_ne!(pgid, ours, "a followed rustc leads its own group");
                assert_eq!(started, 1);
            } else {
                assert_eq!(pgid, ours, "a rustc not followed stays in our group");
                assert_eq!(started, 2, "run again under the daemon's connection");
            }
        }
    }

    /// A rustc that was done before the daemon looked at its pid (and so doesn't follow it) is
    /// not run a second time: its output and exit code stand.
    #[test]
    fn rustc_done_before_it_is_followed_runs_once() {
        if unsafe { libc::isatty(0) } != 0 {
            return; // With a terminal, rustc keeps our group anyway.
        }
        let d = tempfile::tempdir().unwrap();
        let runs = d.path().join("runs");
        let script = format!("echo ran >> '{}'; echo out; exit 3", runs.display());
        let argv = os(&["/bin/sh", "-c", &script]);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let daemon = std::thread::spawn(move || {
            let mut got = Vec::new();
            while let Ok(m) = read_frame::<_, ClientMsg>(&mut theirs) {
                if let ClientMsg::Started { pid, .. } = m {
                    crate::pool::wait_exited(pid as crate::sys::Pid).unwrap();
                    write_frame(&mut theirs, &ServerMsg::Watching(false)).unwrap();
                }
                got.push(m);
            }
            got
        });
        let printed = Printed::new(d.path().to_path_buf());
        assert_eq!(run_local(&argv, Some(ours), false, &printed, &[]), 3);
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "ran\n");
        let got = daemon.join().unwrap();
        assert!(
            matches!(
                got[..],
                [ClientMsg::Started { .. }, ClientMsg::Exit { code: 3, .. }]
            ),
            "{got:?}"
        );
    }

    /// A compile whose cargo died (we were reparented) before rustc started is
    /// dropped, not started.
    #[test]
    fn compile_dropped_when_cargo_died() {
        let d = tempfile::tempdir().unwrap();
        let marker = d.path().join("ran");
        let script = format!("touch '{}'", marker.display());
        let c = ctx(d.path(), &["/bin/sh", "-c", &script], u32::MAX, true);
        let (ours, _theirs) = UnixStream::pair().unwrap();
        assert!(matches!(
            c.run_local_for(ours, true, None, None),
            Next::Exit(1)
        ));
        let (ours, _theirs) = UnixStream::pair().unwrap();
        assert!(matches!(
            c.run_local_for(ours, false, None, None),
            Next::Exit(1)
        ));
        assert!(!marker.exists(), "rustc ran");
    }

    /// The daemon's `fifo:` jobserver goes only to a rustc that reads it.
    #[test]
    fn fifo_jobserver_only_where_read() {
        let d = tempfile::tempdir().unwrap();
        let fifo = Some("fifo:/d/j".to_string());
        let old = ctx(d.path(), &["rustc"], 1, false);
        assert_eq!(old.jobserver_for(fifo.clone()), None);
        assert_eq!(old.jobserver_for(Some("3,4".into())), Some("3,4".into()));
        let new = ctx(d.path(), &["rustc"], 1, true);
        assert_eq!(new.jobserver_for(fifo.clone()), fifo);
    }

    #[test]
    fn clippy_driver_takes_two_tools() {
        assert_eq!(tool_count(&os(&["rustc", "a.rs"])), 1);
        assert_eq!(tool_count(&os(&["/x/clippy-driver", "rustc", "a.rs"])), 2);
        assert_eq!(tool_count(&os(&["/x/clippy-driver"])), 1);
        assert_eq!(tool_count(&os(&["/x/clippy-driver-x", "rustc"])), 1);
    }

    /// No service, and a socket no daemon of ours can be reached on (a path too
    /// long for a socket address; a socket file this user may not connect to, as a `sudo` run
    /// leaves): the compile runs capped at once as `NoDaemon`, never after a whole wait for a
    /// daemon nobody asked for, and no notice says the daemon is restarting.
    #[test]
    fn unreachable_socket_is_no_daemon_at_once() {
        use crate::sys::fs::PermissionsExt;
        if std::env::var_os("MMRC_AUTOSTART").is_some() {
            eprintln!("MMRC_AUTOSTART is set: skipped");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let check = |p: &Paths| {
            assert!(!connect::daemon_expected(p));
            let noticed = std::cell::Cell::new(false);
            let started = Instant::now();
            let r = connect_daemon(p, Duration::from_secs(60), &|_| noticed.set(true));
            let took = started.elapsed();
            assert!(
                matches!(r, Err(WrapperFallback::NoDaemon)),
                "{}: {r:?} after {took:?}",
                p.socket.display()
            );
            assert!(took < Duration::from_secs(30), "{took:?}");
            assert!(!noticed.get());
        };
        // Longer than a socket address holds (104 bytes on macOS, 108 on Linux).
        let deep = d.path().join("x".repeat(120));
        std::fs::create_dir_all(&deep).unwrap();
        check(&crate::test_util::paths_in(&deep, "daemon.sock"));
        // A socket file of mode 000 (connecting needs write permission on it).
        let p = crate::test_util::paths_in(d.path(), "d.sock");
        let _listener = crate::sys::net::UnixListener::bind(&p.socket).unwrap();
        std::fs::set_permissions(&p.socket, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = connect::connect(&p, Duration::from_millis(50)).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied, "{denied}");
        check(&p);
    }

    #[test]
    fn info_queries_pass_through() {
        assert!(info_only(&os(&["-vV"])));
        assert!(info_only(&os(&[
            "-",
            "--crate-name",
            "___",
            "--print=file-names"
        ])));
        assert!(info_only(&os(&["--print", "sysroot"])));
        assert!(info_only(&os(&[])));
        assert!(!info_only(&os(&["--crate-name", "a", "src/lib.rs"])));
        // A compile that also prints is a compile, and runs capped, not sent...
        for print in [
            &["--print=native-static-libs"][..],
            &["--print", "link-args"],
            &["--print=native-static-libs=/t/libs.txt"],
        ] {
            let mut args = vec![
                "--crate-name",
                "a",
                "--crate-type",
                "staticlib",
                "src/lib.rs",
            ];
            args.extend_from_slice(print);
            assert!(!info_only(&os(&args)), "{args:?}");
            let mut argv = vec!["rustc"];
            argv.extend_from_slice(&args);
            assert!(build_request(&os(&argv), 1, 7).is_none(), "{args:?}");
        }
        // ...but a print that stops rustc, or one with nothing to compile, is a query.
        assert!(info_only(&os(&[
            "--print=cfg",
            "--crate-name",
            "a",
            "src/lib.rs"
        ])));
        assert!(info_only(&os(&[
            "--print=native-static-libs",
            "--print=crate-name",
            "src/lib.rs"
        ])));
        assert!(info_only(&os(&["--print=native-static-libs"])));
        assert!(build_request(&os(&["rustc", "--crate-name", "a", "src/lib.rs"]), 1, 7).is_some());
        // Source from stdin is a compile, but one that can't be sent: the cap.
        assert!(!info_only(&os(&["-", "--crate-name", "a"])));
        assert!(build_request(&os(&["rustc", "-", "--crate-name", "a"]), 1, 7).is_none());
    }

    #[test]
    fn crate_name_found_in_either_spelling() {
        assert_eq!(crate_name(&os(&["--crate-name", "a", "x.rs"])), "a");
        assert_eq!(crate_name(&os(&["--crate-name=b"])), "b");
        assert_eq!(crate_name(&os(&["x.rs"])), "-");
    }

    #[test]
    fn jobserver_checked_only_for_fifos() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("j.fifo");
        assert!(!jobserver_exists(&format!("fifo:{}", p.display())));
        std::fs::write(&p, b"").unwrap();
        assert!(jobserver_exists(&format!("fifo:{}", p.display())));
        assert!(jobserver_exists("3,4"));
    }

    #[test]
    fn makeflags_rewritten_to_fifo() {
        let auth = "fifo:/d/jobserver.fifo";
        let r = |flags: &str| rewrite_makeflags(flags, auth);
        assert_eq!(
            r("-j18 --jobserver-auth=3,4"),
            "-j18 --jobserver-auth=fifo:/d/jobserver.fifo"
        );
        assert_eq!(
            r("--jobserver-fds=3,4 -j"),
            "--jobserver-auth=fifo:/d/jobserver.fifo -j"
        );
        // make writes both spellings: exactly one auth remains, where the first was.
        assert_eq!(
            r("-j --jobserver-fds=3,4 --jobserver-auth=3,4"),
            "-j --jobserver-auth=fifo:/d/jobserver.fifo"
        );
        assert_eq!(
            r("-j4 --jobserver-auth=fifo:/old/fifo --jobserver-auth=5,6"),
            "-j4 --jobserver-auth=fifo:/d/jobserver.fifo"
        );
        // Absent: appended, before make's variable overrides if any.
        assert_eq!(r("-j4"), "-j4 --jobserver-auth=fifo:/d/jobserver.fifo");
        assert_eq!(
            r("rR -j2 -- CC=cc"),
            "rR -j2 --jobserver-auth=fifo:/d/jobserver.fifo -- CC=cc"
        );
        assert_eq!(r(""), "--jobserver-auth=fifo:/d/jobserver.fifo");
        assert_eq!(r("  "), "--jobserver-auth=fifo:/d/jobserver.fifo");
    }

    #[test]
    fn jobserver_env_rewrites_present_variables() {
        let auth = "fifo:/d/j";
        let env = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            jobserver_env(
                |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()),
                auth,
            )
        };
        let pairs = |v: &[(&str, &str)]| -> Vec<(&'static str, String)> {
            v.iter()
                .map(|(k, val)| {
                    let k: &'static str = match *k {
                        "CARGO_MAKEFLAGS" => "CARGO_MAKEFLAGS",
                        "MAKEFLAGS" => "MAKEFLAGS",
                        "MFLAGS" => "MFLAGS",
                        other => panic!("{other}"),
                    };
                    (k, val.to_string())
                })
                .collect()
        };
        // Neither CARGO_MAKEFLAGS nor MAKEFLAGS: rustc is told about the FIFO anyway.
        assert_eq!(
            env(&[]),
            pairs(&[("CARGO_MAKEFLAGS", "-j --jobserver-auth=fifo:/d/j")])
        );
        assert_eq!(
            env(&[("MFLAGS", "-j")]),
            pairs(&[
                ("MFLAGS", "-j --jobserver-auth=fifo:/d/j"),
                ("CARGO_MAKEFLAGS", "-j --jobserver-auth=fifo:/d/j"),
            ])
        );
        assert_eq!(
            env(&[
                ("CARGO_MAKEFLAGS", "-j18 --jobserver-auth=3,4"),
                ("MAKEFLAGS", "-j --jobserver-fds=5,6 --jobserver-auth=5,6"),
                ("MFLAGS", "-j"),
            ]),
            pairs(&[
                ("CARGO_MAKEFLAGS", "-j18 --jobserver-auth=fifo:/d/j"),
                ("MAKEFLAGS", "-j --jobserver-auth=fifo:/d/j"),
                ("MFLAGS", "-j --jobserver-auth=fifo:/d/j"),
            ])
        );
        assert_eq!(
            env(&[("MAKEFLAGS", "")]),
            pairs(&[("MAKEFLAGS", "--jobserver-auth=fifo:/d/j")])
        );
    }
}
