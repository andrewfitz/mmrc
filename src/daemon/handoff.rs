//! Handing the daemon over to its successor when its binary is replaced, so that compiles
//! never wait for a drain.
//!
//! The daemon whose binary was replaced (the predecessor) closes its farm listeners, saves
//! what it keeps in the state dir, and from then on writes none of those files. It starts the
//! new binary as its successor ([`spawn_successor`]) and hands it the listening socket and its
//! locked `daemon.lock` (Unix: as fds 3 and 4; Windows: the lock is let go for the successor
//! to take, and the successor puts its own listener at the socket path). The successor says
//! [`READY`] on its stdout once it accepts; then the predecessor stops accepting and drains:
//! its queued requests resubmit to the successor, and its running compiles end where they
//! started, with its jobserver.
//!
//! While it drains, the predecessor publishes `<dir>/handoff.<pid>` ([`Publisher`]): the
//! compile slots it holds, which the successor leaves free, and the units it leads, which a
//! request in the successor waits for and then finds in the store. The file is written before
//! the successor starts and removed when the drain ends. Right before, the predecessor leaves
//! what it counted while it drained in `<dir>/handoff.<pid>.counts` ([`counts_file_of`]).
//! When the drain is over the successor adds those counts to its own and indexes what the
//! predecessor wrote into the stores meanwhile.
//!
//! A stop (`SIGTERM`, `SIGINT`; on Windows the termination event) the predecessor is sent
//! once it has decided to hand over goes on to its successor as soon as that accepts, and
//! the predecessor drains: the stop ends the whole chain. One sent before the decision takes
//! effect means no successor is started.
//!
//! On Unix the process its service manager (or a terminal, or a supervisor) started is not
//! the one that ends: after its drain it becomes the keeper ([`keep`]), which holds the
//! service's place until the last daemon of the chain has exited, passing on the signals sent
//! to it. Successors exit after their drain.

use crate::Digest;
use crate::daemon::state::State;
use crate::protocol::StartedBy;
use crate::sys::Pid;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// The predecessor's pid, in a successor's environment.
pub const FROM_ENV: &str = "MMRC_HANDOFF_FROM";
/// How the predecessor was started ([`by_name`]), in a successor's environment.
pub const BY_ENV: &str = "MMRC_HANDOFF_BY";
/// Set to `1` for `mmrc daemon` to run as the keeper ([`keep`]).
pub const KEEPER_ENV: &str = "MMRC_KEEPER";
/// What a successor writes on its stdout once it accepts.
pub const READY: &str = "ready";
/// How long a predecessor waits for its successor's [`READY`]. It serves meanwhile; giving up
/// ends both, so only one that hangs is given up (seen: 19 s and over a minute on a busy drive).
pub const READY_WAIT: Duration = Duration::from_secs(300);
/// How often the predecessor's file is written (when it changed) and read.
pub const PUBLISH_EVERY: Duration = Duration::from_millis(100);
/// A successor keeps the jobserver FIFOs of earlier daemons this much longer than its
/// predecessor may stay ([`crate::daemon::server::HANDED_MAX`]).
pub const FIFO_GRACE: Duration = Duration::from_secs(60);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The predecessor this process was started to succeed ([`FROM_ENV`]), read once.
pub fn predecessor() -> Option<Pid> {
    static FROM: OnceLock<Option<Pid>> = OnceLock::new();
    *FROM.get_or_init(|| {
        std::env::var(FROM_ENV)
            .ok()
            .and_then(|v| v.trim().parse::<Pid>().ok())
            .filter(|&p| p > 0)
    })
}

/// How a predecessor started ([`BY_ENV`]), as a successor reads it.
pub fn by_from(s: &str) -> Option<StartedBy> {
    Some(match s {
        "launchd" => StartedBy::Launchd,
        "systemd" => StartedBy::Systemd,
        "autostart" => StartedBy::Autostart,
        "foreground" => StartedBy::Foreground,
        "task-scheduler" => StartedBy::TaskScheduler,
        _ => return None,
    })
}

/// `by` as [`BY_ENV`] carries it.
pub fn by_name(by: StartedBy) -> &'static str {
    match by {
        StartedBy::Launchd => "launchd",
        StartedBy::Systemd => "systemd",
        StartedBy::Autostart => "autostart",
        StartedBy::Foreground | StartedBy::InProcess => "foreground",
        StartedBy::TaskScheduler => "task-scheduler",
    }
}

/// `<dir>/handoff.<pid>`: what predecessor `pid` publishes while it drains.
pub fn file_of(dir: &Path, pid: Pid) -> PathBuf {
    dir.join(format!("handoff.{pid}"))
}

/// `<dir>/handoff.<pid>.counts`: what predecessor `pid` counted while it drained (a JSON
/// object of [`crate::daemon::stats::Stats::tally`] names), left for its successor.
pub fn counts_file_of(dir: &Path, pid: Pid) -> PathBuf {
    dir.join(format!("handoff.{pid}.counts"))
}

/// Remove the handoff files in `dir` of daemons that are no longer running, but those of
/// `keep` (this daemon's predecessor, which its successor reads).
pub fn sweep(dir: &Path, keep: Option<Pid>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(rest) = name.to_str().and_then(|n| n.strip_prefix("handoff.")) else {
            continue;
        };
        let pid = rest.strip_suffix(".counts").unwrap_or(rest);
        if let Ok(pid) = pid.parse::<Pid>()
            && Some(pid) != keep
            && !crate::sys::alive(pid)
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// What this process does to start, until it accepts ([`starting`]).
static STEP: Mutex<Option<&str>> = Mutex::new(None);
/// How often a start that takes long says what it is at.
const STEP_EVERY: Duration = Duration::from_secs(5);

/// The start is at `step`.
pub(crate) fn starting(step: &'static str) {
    *lock(&STEP) = Some(step);
}

/// Log what the start is at while it takes long, until this process accepts.
pub(crate) fn watch_start() {
    starting("its files");
    let began = std::time::Instant::now();
    let spawned = std::thread::Builder::new()
        .name("mmrc-start-watch".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            loop {
                std::thread::sleep(STEP_EVERY);
                let Some(step) = *lock(&STEP) else { return };
                let secs = began.elapsed().as_secs();
                tracing::warn!("starting for {secs} s, now: {step}");
            }
        });
    if let Err(e) = spawned {
        tracing::debug!("a slow start will not be logged: {e}");
    }
}

/// What a draining predecessor holds: its local compiles' slots, and the units it leads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Held {
    pub slots: u32,
    pub keys: HashSet<Digest>,
}

impl Held {
    fn text(&self) -> String {
        let mut keys: Vec<String> = self.keys.iter().map(crate::hashcache::hex).collect();
        keys.sort();
        let mut t = format!("slots {}\n", self.slots);
        for k in keys {
            t.push_str(&k);
            t.push('\n');
        }
        t
    }

    fn parse(text: &str) -> Option<Held> {
        let mut lines = text.lines();
        let slots = lines.next()?.strip_prefix("slots ")?.trim().parse().ok()?;
        let mut keys = HashSet::new();
        for l in lines {
            let b = l.trim().as_bytes();
            if b.len() != 64 {
                return None;
            }
            let mut d = [0u8; 32];
            for (i, pair) in b.chunks(2).enumerate() {
                let s = std::str::from_utf8(pair).ok()?;
                d[i] = u8::from_str_radix(s, 16).ok()?;
            }
            keys.insert(d);
        }
        Some(Held { slots, keys })
    }
}

/// What a successor knows of its predecessor while it drains.
#[derive(Debug, Default)]
struct Pred {
    /// Its pid, until its drain is over.
    pid: Option<Pid>,
    held: Held,
}

/// A stop asked of a daemon, and the successor it goes on to.
#[derive(Debug, Default)]
struct Stop {
    asked: bool,
    /// The successor, once it accepts.
    successor: Option<Pid>,
}

/// A daemon's part in a handoff, on either side.
#[derive(Debug, Default)]
pub struct Handoff {
    /// It hands over: it writes no state file other daemons may be writing.
    handing: AtomicBool,
    /// A stop asked of it, and its successor (see [`Handoff::stop`]).
    stop: Mutex<Stop>,
    /// Its counters when it decided to hand over: what it counts after goes to its successor.
    counted: Mutex<Option<BTreeMap<String, u64>>>,
    /// Its successor accepts: it only drains.
    handed: AtomicBool,
    /// No successor came up, and another daemon took `daemon.lock` meanwhile (Windows, where
    /// the lock is let go for the successor): the socket path is that daemon's.
    superseded: AtomicBool,
    /// Its locked `daemon.lock`, if it holds one (handed to the successor).
    lock: Mutex<Option<File>>,
    /// Its predecessor, while that drains.
    pred: Mutex<Pred>,
    changed: Condvar,
    /// The file this predecessor publishes while it drains.
    publisher: Mutex<Option<Publisher>>,
}

impl Handoff {
    /// It hands over (from the decision on): it saves no state another daemon may be writing.
    pub fn handing(&self) -> bool {
        self.handing.load(Ordering::Relaxed)
    }

    /// Its successor accepts.
    pub fn handed(&self) -> bool {
        self.handed.load(Ordering::Relaxed)
    }

    /// Decide to hand over, taking `state`'s counters as they are now as the start of what
    /// the successor is left ([`Handoff::leave_counts`]). False (nothing decided) if a stop
    /// was asked already.
    pub(crate) fn begin(&self, state: &State) -> bool {
        let g = lock(&self.stop);
        if g.asked {
            return false;
        }
        *lock(&self.counted) = Some(state.stats.tally());
        self.handing.store(true, Ordering::Relaxed);
        true
    }

    /// The handoff did not happen after all: this daemon drains as the only one, and saves
    /// its state files again.
    pub(crate) fn abandon(&self) {
        let _g = lock(&self.stop);
        self.handing.store(false, Ordering::Relaxed);
        *lock(&self.counted) = None;
    }

    /// Another daemon holds `daemon.lock` in this one's place.
    #[cfg(any(windows, test))]
    pub(crate) fn set_superseded(&self) {
        self.superseded.store(true, Ordering::Relaxed);
    }

    /// The socket path is another daemon's: this one leaves it.
    pub(crate) fn superseded(&self) -> bool {
        self.superseded.load(Ordering::Relaxed)
    }

    /// A stop was asked of this daemon: remembered, and sent on to its successor if it has
    /// one that accepts (else once it does, [`Handoff::set_successor`]). True if this daemon
    /// hands over (it drains, and the successor is told to stop).
    pub fn stop(&self) -> bool {
        let mut g = lock(&self.stop);
        g.asked = true;
        if let Some(pid) = g.successor {
            pass_stop(pid);
        }
        self.handing()
    }

    /// Its successor `pid` accepts: a stop asked meanwhile goes on to it now.
    pub(crate) fn set_successor(&self, pid: Pid) {
        let mut g = lock(&self.stop);
        g.successor = Some(pid);
        if g.asked {
            pass_stop(pid);
        }
    }

    /// The drain is over: leave what this daemon counted since it decided to hand over for its
    /// successor, in [`counts_file_of`] (written aside and renamed).
    pub(crate) fn leave_counts(&self, state: &State) {
        let Some(before) = lock(&self.counted).take() else {
            return;
        };
        let since = crate::daemon::stats::tally_since(&state.stats.tally(), &before);
        if since.is_empty() {
            return;
        }
        let path = counts_file_of(&state.paths.dir, std::process::id() as Pid);
        let Ok(body) = serde_json::to_vec(&since) else {
            return;
        };
        if let Err(e) = crate::daemon::ingest::write_atomic(&path, &body, 0o600) {
            tracing::warn!("writing {}: {e}", path.display());
        }
    }

    pub(crate) fn set_handed(&self) {
        self.handed.store(true, Ordering::Relaxed);
    }

    /// Keep the daemon's locked `daemon.lock` (it is held while the file is open).
    pub fn set_lock(&self, f: Option<File>) {
        *lock(&self.lock) = f;
    }

    /// Its raw descriptor, if it holds the lock.
    #[cfg(unix)]
    pub(crate) fn lock_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        lock(&self.lock).as_ref().map(|f| f.as_raw_fd())
    }

    /// Let go of the lock and return its file. Windows: unlocked, to be locked again or
    /// dropped. Unix: left locked; the lock lasts while a successor's copy of the descriptor
    /// is open.
    pub(crate) fn release_lock(&self) -> Option<File> {
        let f = lock(&self.lock).take()?;
        #[cfg(windows)]
        let _ = crate::sys::flock(&f, crate::sys::LOCK_UN);
        Some(f)
    }

    /// Whether a predecessor still drains.
    pub fn predecessor_draining(&self) -> bool {
        lock(&self.pred).pid.is_some()
    }

    /// The slots the draining predecessor holds (0 without one).
    pub fn predecessor_slots(&self) -> u32 {
        lock(&self.pred).held.slots
    }

    /// Whether the draining predecessor leads unit `key`.
    pub fn predecessor_leads(&self, key: &Digest) -> bool {
        let g = lock(&self.pred);
        g.pid.is_some() && g.held.keys.contains(key)
    }

    /// If the draining predecessor leads unit `key`: wait until it no longer does (or it is
    /// gone, or `give_up`, asked every second), and return true. False at once otherwise.
    pub fn wait_for_lead(&self, key: &Digest, give_up: &dyn Fn() -> bool) -> bool {
        let mut g = lock(&self.pred);
        if g.pid.is_none() || !g.held.keys.contains(key) {
            return false;
        }
        tracing::debug!(
            "{}: the previous daemon compiles it: waiting for it",
            crate::hashcache::hex(key)
        );
        while g.pid.is_some() && g.held.keys.contains(key) && !give_up() {
            g = self
                .changed
                .wait_timeout(g, Duration::from_secs(1))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        true
    }

    /// Follow predecessor `pid` until its drain is over: every [`PUBLISH_EVERY`], read what
    /// it holds; leave its slots free, and hold eviction off meanwhile. Over once its file is
    /// gone or it has exited.
    pub fn watch_predecessor(state: &Arc<State>, pid: Pid) {
        let file = file_of(&state.paths.dir, pid);
        lock(&state.handoff.pred).pid = Some(pid);
        state.stores.hold_eviction(true);
        let start = crate::daemon::procwatch::start_time(pid);
        // Once now, so the first request already knows.
        if !state.handoff.look(state, pid, start, &file) {
            return;
        }
        let weak = Arc::downgrade(state);
        let spawned = std::thread::Builder::new()
            .name("mmrc-predecessor".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                loop {
                    std::thread::sleep(PUBLISH_EVERY);
                    let Some(st) = weak.upgrade() else { return };
                    if !st.handoff.look(&st, pid, start, &file) {
                        return;
                    }
                }
            });
        if spawned.is_err() {
            state.handoff.predecessor_over(state);
        }
    }

    /// Read what predecessor `pid` (started at `start`) holds from `file`; false once its
    /// drain is over (its file is gone, or it has exited).
    fn look(&self, state: &Arc<State>, pid: Pid, start: Option<u64>, file: &Path) -> bool {
        // A zombie (killed, its parent not reaping yet) has exited.
        let alive = crate::sys::alive(pid)
            && (cfg!(windows) || crate::daemon::procwatch::sample_cpu(pid).is_some())
            && (start.is_none() || crate::daemon::procwatch::start_time(pid) == start);
        let text = std::fs::read_to_string(file);
        let gone = matches!(&text, Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        if !alive || gone {
            self.predecessor_over(state);
            let _ = std::fs::remove_file(file);
            return false;
        }
        // A file that can't be read or parsed leaves what was known.
        if let Some(held) = text.ok().as_deref().and_then(Held::parse) {
            let slots = held.slots;
            let mut g = lock(&self.pred);
            if g.held != held {
                g.held = held;
                drop(g);
                self.changed.notify_all();
                state.admission.set_predecessor(slots);
            }
        }
        true
    }

    /// The predecessor's drain is over: its slots and units are forgotten, what it counted
    /// meanwhile is added to this daemon's counters, what it wrote into the stores is indexed
    /// (in the background), and eviction resumes once that is done.
    fn predecessor_over(&self, state: &Arc<State>) {
        let pid = {
            let mut g = lock(&self.pred);
            let Some(pid) = g.pid.take() else {
                return;
            };
            g.held = Held::default();
            pid
        };
        self.changed.notify_all();
        state.admission.set_predecessor(0);
        let counts = counts_file_of(&state.paths.dir, pid);
        if let Some(t) = std::fs::read(&counts)
            .ok()
            .and_then(|b| serde_json::from_slice::<BTreeMap<String, u64>>(&b).ok())
        {
            state.stats.add_tally(&t);
        }
        let _ = std::fs::remove_file(&counts);
        let weak = Arc::downgrade(state);
        let spawned = std::thread::Builder::new()
            .name("mmrc-catch-up".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let Some(st) = weak.upgrade() else { return };
                let began = std::time::Instant::now();
                let stores = st.stores.open_stores();
                for s in &stores {
                    s.catch_up();
                }
                st.stores.hold_eviction(false);
                tracing::info!(
                    "the previous daemon's drain is over; what it stored is indexed ({} ms)",
                    began.elapsed().as_millis()
                );
            });
        if spawned.is_err() {
            state.stores.hold_eviction(false);
            tracing::info!("the previous daemon's drain is over");
        }
    }

    /// Start publishing what this predecessor holds ([`Publisher`]); written once before
    /// this returns.
    pub(crate) fn publish(&self, state: &Arc<State>) {
        *lock(&self.publisher) = Some(Publisher::start(state));
    }

    /// Stop publishing: the drain is over (the file is removed).
    pub(crate) fn unpublish(&self) {
        drop(lock(&self.publisher).take());
    }
}

/// Tell successor `pid` to stop, as this daemon was told.
fn pass_stop(pid: Pid) {
    tracing::info!("told to stop: telling the new daemon (pid {pid}) too");
    if let Err(e) = crate::sys::terminate(pid) {
        tracing::warn!("telling the new daemon (pid {pid}) to stop: {e}");
    }
}

/// What this daemon holds now: its local compiles' slots and its flights, and what its own
/// predecessor still does (two replaced soon after each other).
fn held_now(state: &State) -> Held {
    let mut held = lock(&state.handoff.pred).held.clone();
    held.slots += state.admission.local_in_use();
    (held.keys).extend(state.flights.list().into_iter().map(|(k, _)| k));
    held
}

/// Writes `<dir>/handoff.<pid>` every [`PUBLISH_EVERY`] when what this daemon holds changed;
/// dropping it stops and removes the file.
#[derive(Debug)]
pub(crate) struct Publisher {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Publisher {
    fn start(state: &Arc<State>) -> Publisher {
        let path = file_of(&state.paths.dir, std::process::id() as Pid);
        let write = |held: &Held| {
            let _ = crate::daemon::ingest::write_atomic(&path, held.text().as_bytes(), 0o600);
        };
        let mut last = held_now(state);
        write(&last);
        let stop = Arc::new(AtomicBool::new(false));
        let (s, weak, p) = (stop.clone(), Arc::downgrade(state), path.clone());
        let thread = std::thread::Builder::new()
            .name("mmrc-handoff-publish".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    std::thread::sleep(PUBLISH_EVERY);
                    let Some(st) = weak.upgrade() else { return };
                    let now = held_now(&st);
                    if now != last {
                        let _ =
                            crate::daemon::ingest::write_atomic(&p, now.text().as_bytes(), 0o600);
                        last = now;
                    }
                }
            })
            .ok();
        Publisher { path, stop, thread }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The environment a successor of this daemon (started as `by`) gets: ours, less what named
/// our own start, plus [`FROM_ENV`] and [`BY_ENV`] (and on Unix the descriptors' numbers).
fn successor_env(by: StartedBy, fds: bool) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    use crate::daemon::server::{LISTEN_FD_ENV, LOCK_FD_ENV};
    let drop = [
        FROM_ENV,
        BY_ENV,
        KEEPER_ENV,
        LISTEN_FD_ENV,
        LOCK_FD_ENV,
        "LISTEN_PID",
        "LISTEN_FDS",
        "LISTEN_FDNAMES",
    ];
    let mut env: Vec<_> = std::env::vars_os()
        .filter(|(k, _)| !drop.iter().any(|d| k == d))
        .collect();
    env.push((FROM_ENV.into(), std::process::id().to_string().into()));
    env.push((BY_ENV.into(), by_name(by).into()));
    if fds {
        env.push((LISTEN_FD_ENV.into(), "3".into()));
        env.push((LOCK_FD_ENV.into(), "4".into()));
    }
    env
}

/// A successor started and not yet ready.
pub(crate) struct Successor {
    child: crate::spawn::LongChild,
    ready: std::sync::mpsc::Receiver<bool>,
}

impl Successor {
    /// Wait for its [`READY`], at most `within`. On anything else (it exited, said something
    /// else, or the time is up) it is killed and reaped, and false returned.
    pub(crate) fn wait_ready(mut self, within: Duration) -> bool {
        if self.ready.recv_timeout(within).unwrap_or(false) {
            return true;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        false
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
}

/// `env` with the state dir, socket and config file it names as `paths` has them: a relative
/// one would be looked up from `/`, where this daemon runs now.
fn with_paths(
    env: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    paths: &crate::config::Paths,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let ours = [
        ("MMRC_DIR", &paths.dir),
        ("MMRC_SOCKET", &paths.socket),
        ("MMRC_CONFIG", &paths.config_file),
    ];
    env.map(|(k, v)| {
        let path = ours.iter().find(|(name, _)| k == *name && !v.is_empty());
        let v = path.map_or(v, |(_, p)| p.as_os_str().to_owned());
        (k, v)
    })
    .collect()
}

/// Start `exe daemon <our arguments>` as this daemon's successor, with the listening socket
/// `listener` and the locked `daemon.lock` `lock` as fds 3 and 4 (Unix; neither on Windows).
pub(crate) fn spawn_successor(
    exe: &Path,
    by: StartedBy,
    paths: &crate::config::Paths,
    #[cfg(unix)] listener: std::os::fd::RawFd,
    #[cfg(unix)] lock: Option<std::os::fd::RawFd>,
) -> std::io::Result<Successor> {
    use crate::spawn::{Io, Spec, spawn_long_lived};
    let spec = Spec {
        program: exe.to_path_buf(),
        args: std::env::args_os().skip(1).collect(),
        env: with_paths(successor_env(by, cfg!(unix)).into_iter(), paths),
        cwd: None,
    };
    #[cfg(unix)]
    let keep: Vec<(std::os::fd::RawFd, std::os::fd::RawFd)> = std::iter::once((listener, 3))
        .chain(lock.map(|l| (l, 4)))
        .collect();
    #[cfg(windows)]
    let keep: Vec<(i32, i32)> = Vec::new();
    // Windows: no console window of its own. Unix: the same session and process group, which
    // a service manager tracks.
    let start = || {
        spawn_long_lived(
            &spec,
            [Io::Null, Io::Pipe, Io::Inherit],
            &keep,
            cfg!(windows),
        )
    };
    // A daemon launchd started holds macOS's permissions by its own name, and its file was just
    // replaced. One started from a terminal uses the terminal's, and so does its successor.
    let mut child = if by == StartedBy::Launchd {
        crate::spawn::with_own_identity(start)
    } else {
        start()
    }?;
    let out = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    let listening = std::thread::Builder::new()
        .name("mmrc-successor-ready".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            use std::io::BufRead;
            let mut line = String::new();
            let ok = out.is_some_and(|o| {
                std::io::BufReader::new(o).read_line(&mut line).is_ok() && line.trim() == READY
            });
            let _ = tx.send(ok);
        });
    if let Err(e) = listening {
        // The caller drains now: this one would serve on beside the daemon started after.
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(Successor { child, ready: rx })
}

/// A successor says it accepts: [`READY`] on its stdout, once; its stdout goes to its stderr
/// from then on. Nothing for a daemon that is no successor.
pub fn announce_ready() {
    *lock(&STEP) = None;
    static SAID: AtomicBool = AtomicBool::new(false);
    if predecessor().is_none() || SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    // Tests: a successor says it accepts only once this path exists.
    #[cfg(feature = "test-hooks")]
    if let Some(gate) = std::env::var_os("MMRC_TEST_READY_GATE") {
        while !Path::new(&gate).exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{READY}");
    let _ = out.flush();
    crate::sys::stdout_to_stderr();
}

/// Replace this process (a predecessor whose drain is over) with the keeper: `exe daemon <our
/// arguments>` with [`KEEPER_ENV`]. Returns only if that failed.
#[cfg(unix)]
pub(crate) fn become_keeper(exe: &Path, paths: &crate::config::Paths) -> std::io::Error {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .envs(with_paths(std::env::vars_os(), paths))
        .env(KEEPER_ENV, "1");
    for k in [FROM_ENV, BY_ENV] {
        cmd.env_remove(k);
    }
    crate::sys::exec(&mut cmd)
}

/// Whether this `mmrc daemon` is to be the keeper ([`KEEPER_ENV`]).
pub fn is_keeper() -> bool {
    std::env::var_os(KEEPER_ENV).is_some_and(|v| v == "1")
}

/// The keeper: hold the service's place while the daemons of the chain this process started
/// serve, and (with `signals`, blocked in every thread) pass SIGTERM, SIGINT and SIGHUP on to
/// the one named in `daemon.pid`. Returns once nothing holds `daemon.lock` (the last daemon
/// has exited), so the service manager does what it does when its daemon exits.
#[cfg(unix)]
pub fn keep(dir: &Path, signals: Option<libc::sigset_t>) -> anyhow::Result<()> {
    use crate::daemon::server::{DAEMON_LOCK, PID_FILE};
    let pid_file = dir.join(PID_FILE);
    let me = std::process::id() as Pid;
    if let Some(signals) = signals {
        std::thread::Builder::new()
            .name("mmrc-keeper-signals".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                loop {
                    let mut sig = 0;
                    // SAFETY: sigwait on a set of signals blocked in every thread.
                    if unsafe { libc::sigwait(&signals, &mut sig) } != 0 {
                        return;
                    }
                    let pid = std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|t| t.trim().parse::<Pid>().ok())
                        .filter(|&p| p > 1 && p != me);
                    if let Some(p) = pid {
                        // SAFETY: kill reads no memory.
                        unsafe { libc::kill(p, sig) };
                    }
                }
            })?;
    }
    let Ok(f) = File::open(dir.join(DAEMON_LOCK)) else {
        return Ok(());
    };
    loop {
        match crate::sys::flock(&f, crate::sys::LOCK_SH) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
    // The daemons this process started, reaped if they are done.
    // SAFETY: waitpid on our own children only, without blocking.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::daemon::server::Options;
    use std::sync::atomic::Ordering;

    /// When its predecessor's drain is over, a successor adds what the predecessor counted
    /// since it decided to hand over to its own counters, and indexes what the predecessor
    /// put into the store meanwhile; eviction stays held until that is done.
    #[test]
    fn a_successor_takes_in_what_its_predecessor_counted_and_stored() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let succ = Arc::new(State::new(&p, Config::default(), Options::for_paths(&p)));
        let pred = State::new(&p, Config::default(), Options::for_paths(&p));
        let root = succ.opts.store_root.clone();
        let mine = succ.stores.store_at(&root).unwrap();
        let theirs = pred.stores.store_at(&root).unwrap();
        while !mine.indexed() || !theirs.indexed() {
            std::thread::sleep(Duration::from_millis(5));
        }
        pred.stats.hits.fetch_add(2, Ordering::Relaxed);
        assert!(pred.handoff.begin(&pred));
        pred.stats.hits.fetch_add(3, Ordering::Relaxed);
        pred.stats.cpu_ms_saved.fetch_add(4000, Ordering::Relaxed);
        let src = td.path().join("lib.rlib");
        std::fs::write(&src, vec![5u8; 7000]).unwrap();
        let d = theirs.put_blob(&src).unwrap();
        let e = crate::store::Entry {
            outputs: vec![crate::store::OutputRef {
                path: "lib.rlib".into(),
                digest: d,
                size: 7000,
                exec: false,
            }],
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: crate::depinfo::DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        theirs.put(&[4; 32], &e).unwrap();
        assert!(mine.bytes() < theirs.bytes());
        pred.handoff.leave_counts(&pred);
        let me = std::process::id() as Pid;
        assert!(counts_file_of(&p.dir, me).exists());
        // Its handoff file is gone: the drain is over.
        Handoff::watch_predecessor(&succ, me);
        assert!(!succ.handoff.predecessor_draining());
        let s = succ.stats.snapshot();
        assert_eq!((s.hits, s.cpu_ms_saved), (3, 4000));
        assert!(!counts_file_of(&p.dir, me).exists());
        let give_up = std::time::Instant::now() + Duration::from_secs(30);
        while mine.bytes() != theirs.bytes() {
            assert!(std::time::Instant::now() < give_up, "never indexed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A daemon runs in `/`: the next one gets the state paths it was given relative as the
    /// absolute ones it uses, and those it was not given not at all.
    #[test]
    fn the_next_daemon_gets_absolute_state_paths() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        let given = [
            ("MMRC_DIR", "state"),
            ("MMRC_SOCKET", ""),
            ("OTHER", "state"),
        ];
        let given = given.map(|(k, v)| (k.into(), v.into()));
        let got = with_paths(given.into_iter(), &p);
        let want: [(std::ffi::OsString, std::ffi::OsString); 3] = [
            ("MMRC_DIR".into(), p.dir.clone().into()),
            ("MMRC_SOCKET".into(), "".into()),
            ("OTHER".into(), "state".into()),
        ];
        assert_eq!(got, want);
    }

    /// A predecessor killed while it drains, and not reaped yet, is over.
    #[cfg(unix)]
    #[test]
    fn a_killed_predecessor_not_reaped_is_over() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let st = Arc::new(State::new(&p, Config::default(), Options::for_paths(&p)));
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as Pid;
        let file = file_of(&p.dir, pid);
        std::fs::write(&file, "slots 1\n").unwrap();
        let start = crate::daemon::procwatch::start_time(pid);
        assert!(start.is_some());
        lock(&st.handoff.pred).pid = Some(pid);
        assert!(st.handoff.look(&st, pid, start, &file));
        assert_eq!(st.handoff.predecessor_slots(), 1);
        child.kill().unwrap();
        // Dead, and left for `wait` below.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while st.handoff.look(&st, pid, start, &file) {
            assert!(std::time::Instant::now() < deadline, "taken for alive");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(st.handoff.predecessor_slots(), 0);
        child.wait().unwrap();
    }

    /// A stop asked before the decision to hand over means none is decided; one asked after
    /// it is passed on to the successor once that accepts, and at once if it already does.
    #[cfg(unix)]
    #[test]
    fn a_stop_goes_on_to_the_successor() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        let stopped = Handoff::default();
        assert!(!stopped.stop(), "not handing over");
        assert!(!stopped.begin(&st), "a stop came first");
        assert!(!stopped.handing());
        let sleeper = || {
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap()
        };
        let ended = |c: &mut std::process::Child| {
            use std::os::unix::process::ExitStatusExt;
            c.wait().unwrap().signal() == Some(libc::SIGTERM)
        };
        let h = Handoff::default();
        assert!(h.begin(&st));
        assert!(h.stop(), "handing over: drain, and tell the successor");
        let mut a = sleeper();
        h.set_successor(a.id() as Pid);
        assert!(ended(&mut a));
        let h = Handoff::default();
        assert!(h.begin(&st));
        let mut b = sleeper();
        h.set_successor(b.id() as Pid);
        assert!(h.stop());
        assert!(ended(&mut b));
    }

    #[test]
    fn what_a_predecessor_holds_reads_back() {
        let held = Held {
            slots: 3,
            keys: [[7u8; 32], [0xab; 32]].into_iter().collect(),
        };
        assert_eq!(Held::parse(&held.text()), Some(held));
        assert_eq!(Held::parse("slots 0\n"), Some(Held::default()));
        assert_eq!(Held::parse("slots x\n"), None);
        assert_eq!(Held::parse("slots 1\nzz\n"), None);
        assert_eq!(Held::parse(""), None);
    }

    #[test]
    fn how_a_predecessor_started_round_trips() {
        for by in [
            StartedBy::Launchd,
            StartedBy::Systemd,
            StartedBy::Autostart,
            StartedBy::Foreground,
            StartedBy::TaskScheduler,
        ] {
            assert_eq!(by_from(by_name(by)), Some(by));
        }
        assert_eq!(by_from("nonsense"), None);
    }
}
