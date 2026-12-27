//! Process watching for admission: run something when a process
//! exits, from one kqueue thread for the whole daemon (`NOTE_EXIT`; Linux: pidfds), and read a
//! process's resident size and start time.
//!
//! A slot follows its rustc, not the wrapper (`SlotGuard::hold_until_exit`), and a cargo that
//! dies takes its queued tickets and running rustc with it. Leader liveness ([`Liveness`])
//! samples each flight leader's rustc tree for being stopped and for CPU progress.

use crate::Digest;
use crate::daemon::flight::{Flight, LeaderProgress};
use crate::sys::net::UnixStream;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Names one [`ProcWatch::on_exit`] registration, for [`ProcWatch::cancel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WatchId(u64);

#[cfg(target_os = "macos")]
pub(in crate::daemon) use sys::all_pids;

type Callback = Box<dyn FnOnce() + Send>;

/// What becomes of a watch if the watcher's thread is lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IfLost {
    /// Run the callback then (as if the process exited: a held slot is released).
    Run,
    /// Drop it unrun (a cargo can't be watched any more: that is not its death).
    Drop,
}

/// Runs callbacks when processes exit: one thread waiting on one kqueue for every process
/// watched.
pub struct ProcWatch {
    /// `None` if no kqueue could be had.
    sys: Option<sys::Sys>,
    /// Its thread runs. Without it every callback runs at once, which is what admission did
    /// before (a slot ends with its wrapper), and nothing is watched ([`ProcWatch::running`]).
    running: AtomicBool,
    inner: Mutex<Inner>,
    /// Tests: the thread dies at its next wakeup, outside any callback.
    #[cfg(test)]
    die: AtomicBool,
}

/// Set before the watcher starts: its thread "fails" to spawn (tests:
/// `MMRC_TEST_FAIL_PROCWATCH`).
static FAIL_THREAD: AtomicBool = AtomicBool::new(false);

/// Make the watcher's thread fail to start, as a thread spawn can under load (tests). Only
/// effective before the first [`ProcWatch::global`].
pub fn fail_thread_start() {
    FAIL_THREAD.store(true, Ordering::SeqCst);
}

/// One registration: its id, callback, and what becomes of it if the watcher is lost.
type Watch = (WatchId, Callback, IfLost);

/// The watches of one process: the generation its kernel watch was added with (an exit
/// reported for another generation is an earlier process's of that pid), its start time
/// when first watched (`None`: unknown), and its callbacks in registration order.
struct Watches {
    generation: u64,
    start: Option<u64>,
    watches: Vec<Watch>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    /// The watches per watched pid.
    by_pid: HashMap<crate::sys::Pid, Watches>,
    pid_of: HashMap<WatchId, crate::sys::Pid>,
}

impl std::fmt::Debug for ProcWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProcWatch")
    }
}

fn lock(m: &Mutex<Inner>) -> std::sync::MutexGuard<'_, Inner> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl ProcWatch {
    /// The daemon's one watcher. Its thread starts on first use: the daemon calls this at
    /// start-up, so a thread that can't be had is known (and said by `status`) before any
    /// request.
    pub fn global() -> &'static ProcWatch {
        static GLOBAL: OnceLock<&'static ProcWatch> = OnceLock::new();
        GLOBAL.get_or_init(|| ProcWatch::start(FAIL_THREAD.load(Ordering::SeqCst)))
    }

    /// A watcher with its thread started (unless `fail`, standing for a spawn that failed),
    /// for the life of the process.
    fn start(fail: bool) -> &'static ProcWatch {
        let w: &'static ProcWatch = Box::leak(Box::new(ProcWatch {
            sys: sys::Sys::new()
                .inspect_err(|e| {
                    tracing::error!(
                        "process watching unavailable: {e}; slots end with their wrapper, not \
                         their rustc"
                    )
                })
                .ok(),
            running: AtomicBool::new(false),
            inner: Mutex::new(Inner::default()),
            #[cfg(test)]
            die: AtomicBool::new(false),
        }));
        if w.sys.is_none() {
            return w;
        }
        // Running before the thread exists, so a thread lost at once is never marked running
        // after it.
        w.running.store(true, Ordering::SeqCst);
        let spawned = if fail {
            Err(io::Error::other("thread refused"))
        } else {
            std::thread::Builder::new()
                .name("mmrc-procwatch".into())
                .stack_size(256 * 1024)
                .spawn(move || w.run())
                .map(drop)
        };
        if let Err(e) = spawned {
            w.running.store(false, Ordering::SeqCst);
            tracing::error!(
                "process watching thread: {e}; slots end with their wrapper, not their rustc"
            );
        }
        w
    }

    /// Whether processes are watched. If not, [`ProcWatch::on_exit`] runs its callback at once.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Run `f` once `pid` exits: on the watcher's thread, or here at once if `pid` is gone
    /// already, or the watcher isn't running (see [`ProcWatch::running`]). If the kernel refuses
    /// the registration, `pid` is looked at every second instead ([`poll_exit`]; that one can't
    /// be cancelled). `f` must not block for long: every other watch waits.
    pub fn on_exit(&self, pid: crate::sys::Pid, f: Box<dyn FnOnce() + Send>) -> WatchId {
        self.register(pid, f, IfLost::Run)
            .expect("a watch that cannot be had runs at once")
    }

    /// [`ProcWatch::on_exit`] for a process whose watch must never be mistaken for its exit:
    /// `f` runs at once only if `pid` is gone; if `pid` can't be watched (no watcher, or the
    /// kernel refuses), or the watcher is lost later, `f` is dropped unrun (`None` here).
    pub fn on_exit_unless_lost(
        &self,
        pid: crate::sys::Pid,
        f: Box<dyn FnOnce() + Send>,
    ) -> Option<WatchId> {
        self.register(pid, f, IfLost::Drop)
    }

    /// A pid watched already under another start time names a new process: the earlier one
    /// exited, so its callbacks run now, and the new one gets a kernel watch of its own.
    fn register(&self, pid: crate::sys::Pid, f: Callback, if_lost: IfLost) -> Option<WatchId> {
        let start = start_time(pid);
        let mut g = lock(&self.inner);
        let id = WatchId(g.next);
        g.next += 1;
        let earlier = match g.by_pid.get(&pid) {
            Some(w) if w.start.is_some() && start.is_some() && w.start != start => {
                let w = g.by_pid.remove(&pid).expect("found above");
                for (i, _, _) in &w.watches {
                    g.pid_of.remove(i);
                }
                if let Some(s) = &self.sys {
                    s.remove(pid);
                }
                w.watches
            }
            _ => Vec::new(),
        };
        let added = if g.by_pid.contains_key(&pid) {
            Ok(())
        } else if pid > 0 && self.running() {
            match &self.sys {
                Some(s) => s.add(pid, id.0),
                None => Err(io::Error::other("no watcher")),
            }
        } else {
            Err(io::Error::other("no watcher"))
        };
        let mine = match added {
            Ok(()) => {
                let w = g.by_pid.entry(pid).or_insert_with(|| Watches {
                    generation: id.0,
                    start,
                    watches: Vec::new(),
                });
                w.watches.push((id, f, if_lost));
                g.pid_of.insert(id, pid);
                None
            }
            Err(e) => Some((e, f)),
        };
        drop(g);
        for (_, f, _) in earlier {
            run_callback(f);
        }
        let Some((e, f)) = mine else {
            return Some(id);
        };
        let gone = sys::gone(&e);
        if !gone && if_lost == IfLost::Run && self.running() && start.is_some() {
            // Refused for now (no descriptor left, say), not gone.
            poll_exit(pid, start, f);
            Some(id)
        } else if gone || if_lost == IfLost::Run {
            run_callback(f);
            Some(id)
        } else {
            None
        }
    }

    /// Forget watch `id` (its callback never runs); a no-op once it ran.
    pub fn cancel(&self, id: WatchId) {
        let mut g = lock(&self.inner);
        let Some(pid) = g.pid_of.remove(&id) else {
            return;
        };
        let empty = g.by_pid.get_mut(&pid).is_some_and(|w| {
            w.watches.retain(|(i, _, _)| *i != id);
            w.watches.is_empty()
        });
        if empty {
            g.by_pid.remove(&pid);
            if let Some(s) = &self.sys {
                s.remove(pid);
            }
        }
    }

    /// Pids watched now (tests).
    pub fn watched(&self) -> usize {
        lock(&self.inner).by_pid.len()
    }

    /// The watcher's thread: wait for exits, run their callbacks (outside the lock).
    /// A callback that panics is caught (its watch is over; the thread lives on). If the
    /// thread dies anyway, the watcher is lost ([`ProcWatch::lost`]).
    fn run(&'static self) {
        struct OnDeath(&'static ProcWatch);
        impl Drop for OnDeath {
            fn drop(&mut self) {
                self.0.lost();
            }
        }
        let _on_death = OnDeath(self);
        let Some(sys) = &self.sys else { return };
        loop {
            let exited = sys.wait();
            #[cfg(test)]
            if self.die.load(Ordering::SeqCst) {
                panic!("process watcher killed (test)");
            }
            for (pid, generation) in exited {
                for (_, f, _) in self.exited(pid, generation) {
                    run_callback(f);
                }
            }
        }
    }

    /// The callbacks to run for the exit of `pid`'s process watched with generation `generation`,
    /// taken out of the watch; none if `pid` is watched under another generation now (that
    /// exit was an earlier process's).
    fn exited(&self, pid: crate::sys::Pid, generation: u64) -> Vec<Watch> {
        let mut g = lock(&self.inner);
        if g.by_pid
            .get(&pid)
            .is_none_or(|w| w.generation != generation)
        {
            return Vec::new();
        }
        let w = g.by_pid.remove(&pid).expect("found above");
        for (id, _, _) in &w.watches {
            g.pid_of.remove(id);
        }
        if let Some(s) = &self.sys {
            s.remove(pid);
        }
        w.watches
    }

    /// The thread is gone: from now on nothing is watched (`running` false, `status` says so).
    /// Watches that release held slots run now, as when a slot ended with its wrapper; cargo
    /// watches are dropped unrun.
    fn lost(&self) {
        // Before taking the lock: a registration that sees `running` true is in the map below.
        self.running.store(false, Ordering::SeqCst);
        tracing::error!(
            "process watching thread died; slots end with their wrapper, not their rustc"
        );
        let all: Vec<(crate::sys::Pid, Watches)> = {
            let mut g = lock(&self.inner);
            g.pid_of.clear();
            g.by_pid.drain().collect()
        };
        for (pid, w) in all {
            if let Some(s) = &self.sys {
                s.remove(pid);
            }
            for (_, f, if_lost) in w.watches {
                if if_lost == IfLost::Run {
                    run_callback(f);
                }
            }
        }
    }
}

/// Run `f` once `pid`, started at `start`, is gone, looking every [`POLL_EXIT`]; at once if no
/// thread can be had.
fn poll_exit(pid: crate::sys::Pid, start: Option<u64>, f: Callback) {
    let f = Arc::new(Mutex::new(Some(f)));
    let mine = f.clone();
    let run = move |f: &Mutex<Option<Callback>>| {
        if let Some(f) = f.lock().unwrap_or_else(|p| p.into_inner()).take() {
            run_callback(f);
        }
    };
    let polled = std::thread::Builder::new()
        .name("mmrc-exit-poll".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            while start_time(pid) == start {
                std::thread::sleep(POLL_EXIT);
            }
            run(&mine);
        });
    if polled.is_err() {
        run(&f);
    }
}

/// How often a process the kernel can't tell of is looked at.
const POLL_EXIT: Duration = Duration::from_secs(1);

/// Run a watch's callback; one that panics is logged, and nothing else is affected.
fn run_callback(f: Callback) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
        tracing::error!("a process-exit callback panicked");
    }
}

/// The memory `pid` holds in bytes, what the system compressed or swapped out of it included
/// (macOS: its footprint; Linux: `VmRSS` and `VmSwap`; Windows: its working set, or what it
/// committed if that is more), `None` if it is gone. What is in RAM alone says too little
/// once memory is short (seen: a rustc of 17 GB with 2 in RAM, and more let in beside it).
pub fn rss(pid: crate::sys::Pid) -> Option<u64> {
    sys::rss(pid).map(|m| m.0)
}

/// [`rss`], and how much of it is in swap (Linux; 0 elsewhere).
pub fn rss_and_swap(pid: crate::sys::Pid) -> Option<(u64, u64)> {
    sys::rss(pid)
}

/// `pid`'s parent and start time (µs since the epoch), read in one look
/// (`PROC_PIDTBSDINFO`; Linux `/proc/<pid>/stat`). `None` if it is gone or can't be read.
pub fn parent_and_start(pid: crate::sys::Pid) -> Option<(crate::sys::Pid, u64)> {
    sys::parent_and_start(pid)
}

/// A connected client, from its socket's credentials (`LOCAL_PEERPID` and `getpeereid`;
/// Linux `SO_PEERCRED`): the process that connected, its user, and its start time when the
/// connection was accepted (`None`: gone already).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub pid: crate::sys::Pid,
    pub uid: crate::sys::Uid,
    pub start: Option<u64>,
}

/// `stream`'s peer, if the kernel says, with its start time read now: later, `pid` is believed
/// to be that client only while it still has that start time.
pub fn peer(stream: &UnixStream) -> Option<Peer> {
    sys::peer(stream).map(|p| Peer {
        start: start_time(p.pid),
        ..p
    })
}

impl Peer {
    /// Run by the daemon's own user (only those are believed about their processes).
    fn ours(&self) -> bool {
        self.uid == crate::sys::euid()
    }

    /// Its pid still names the process that connected: the start time read at accept is
    /// unchanged (a client that handed its socket on and exited leaves a number another
    /// process may reuse).
    fn still_here(&self) -> bool {
        self.start.is_some() && start_time(self.pid) == self.start
    }

    /// `pid`, which this peer says is its rustc (`Started`), as a process the daemon may watch
    /// and signal: only the peer itself (a wrapper that `exec`s rustc) or a child of it, never
    /// `me` (the daemon), and only with a known start time, which it returns, while the peer is
    /// still the process that connected. Anything else is refused: no client can have the
    /// daemon signal a process it could not signal itself.
    pub fn rustc(&self, pid: crate::sys::Pid, me: crate::sys::Pid) -> Option<u64> {
        if !self.ours() || pid <= 1 || pid == me {
            return None;
        }
        let (parent, start) = parent_and_start(pid)?;
        if pid == self.pid {
            // The same snapshot: still the process that connected.
            return (Some(start) == self.start).then_some(start);
        }
        // Checked after reading the child's parent: a peer unchanged now was that parent then.
        (parent == self.pid && self.still_here()).then_some(start)
    }

    /// `cargo_pid` as the cargo to watch for this peer's request: only its parent (what the
    /// wrapper sends, `getppid()`), or with `via` its parent's parent (`via` being its parent),
    /// while the peer is still the process that connected; else 0 (watched by no one).
    pub fn cargo(&self, cargo_pid: u32, via: Option<u32>) -> u32 {
        let parent_is = |p: crate::sys::Pid, want: u32| u32::try_from(p).ok() == Some(want);
        let ok = self.ours()
            && cargo_pid > 1
            && parent_and_start(self.pid).is_some_and(|(p, start)| {
                Some(start) == self.start
                    && match via {
                        None => parent_is(p, cargo_pid),
                        Some(via) => {
                            via > 1
                                && parent_is(p, via)
                                && parent_and_start(p)
                                    .is_some_and(|(pp, _)| parent_is(pp, cargo_pid))
                        }
                    }
            });
        if ok { cargo_pid } else { 0 }
    }
}

/// When `pid` started: on macOS in µs since the epoch (`pbi_start_tvsec`/`usec`), on Linux the
/// raw `starttime` of `/proc/<pid>/stat` (clock ticks since boot; never derived from
/// `/proc/stat`'s `btime`, which the kernel recomputes from the wall clock on every read, so it
/// moves when the clock steps and a live process would read as another). With the pid, it names
/// one process, whatever reuses the number later; compare it only for equality. `None` if it is
/// gone.
pub fn start_time(pid: crate::sys::Pid) -> Option<u64> {
    sys::start_time(pid)
}

/// One look at a process tree, for leader liveness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcSample {
    /// The process itself is stopped (`SSTOP`; Linux state `T`/`t`).
    pub stopped: bool,
    /// CPU time (user + system) of the process and its live descendants, in ns.
    pub cpu_ns: u64,
}

/// Descendants looked at in one [`sample_tree`], at most: a fork bomb under rustc can't make
/// one sample take long.
const TREE_MAX: usize = 4096;

/// `pid`'s state (`pbi_status == SSTOP`) and the CPU time of it and its live descendants
/// (`proc_listchildpids`, recursively: the linker is rustc's child; Linux `/proc/<pid>/stat`
/// and the task `children` lists). `None` if it is gone or a zombie.
pub fn sample_tree(pid: crate::sys::Pid) -> Option<ProcSample> {
    let (stopped, own) = sys::state_and_cpu(pid)?;
    let mut cpu = own;
    walk_descendants(pid, &sys::children, &mut |_, t| cpu = cpu.saturating_add(t));
    Some(ProcSample {
        stopped,
        cpu_ns: cpu,
    })
}

/// `pid`'s own CPU time (user + system) in ns. `None` if it is gone or a zombie.
pub fn sample_cpu(pid: crate::sys::Pid) -> Option<u64> {
    sys::state_and_cpu(pid).map(|(_, ns)| ns)
}

/// The CPU time (ns) of `pid` and of each of its live descendants, `pid` first (empty if it
/// is gone or a zombie): the farm's CPU share takes each process's growth.
pub fn tree_cpus(pid: crate::sys::Pid) -> Vec<(u32, u64)> {
    tree_cpus_by(pid, &sys::children)
}

/// Trees looked at one by one, at most: finding one process's children costs the kernel a walk of
/// all processes, and some 30 of those what reading every process's parent once does (macOS;
/// Windows takes a snapshot of them all each time).
const FEW_TREES: usize = if cfg!(windows) { 1 } else { 32 };

/// [`tree_cpus`] of each of `pids`. Beyond [`FEW_TREES`] of them, every process's parent is read
/// once instead of each process's children.
pub fn trees_cpus(pids: &[crate::sys::Pid]) -> Vec<Vec<(u32, u64)>> {
    let many = pids.len() > FEW_TREES;
    let Some(parents) = many.then(sys::parents).flatten() else {
        return pids.iter().map(|&p| tree_cpus(p)).collect();
    };
    let mut children: HashMap<crate::sys::Pid, Vec<crate::sys::Pid>> = HashMap::new();
    for (pid, parent) in parents {
        children.entry(parent).or_default().push(pid);
    }
    let of = |pid| {
        let Some(all) = children.get(&pid) else {
            return Vec::new();
        };
        // Started after it: a parent's number may be reused.
        let born = start_time(pid);
        (all.iter().copied())
            .filter(|&c| c != pid && start_time(c) >= born)
            .collect()
    };
    pids.iter().map(|&p| tree_cpus_by(p, &of)).collect()
}

/// [`tree_cpus`], a process's children found by `children`.
fn tree_cpus_by(
    pid: crate::sys::Pid,
    children: &dyn Fn(crate::sys::Pid) -> Vec<crate::sys::Pid>,
) -> Vec<(u32, u64)> {
    let Some((_, own)) = sys::state_and_cpu(pid) else {
        return Vec::new();
    };
    let mut out = vec![(pid as u32, own)];
    walk_descendants(pid, children, &mut |c, t| out.push((c as u32, t)));
    out
}

/// Call `f` with each live descendant of `pid` (a process's children: `children`) and its CPU
/// time, at most [`TREE_MAX`].
fn walk_descendants(
    pid: crate::sys::Pid,
    children: &dyn Fn(crate::sys::Pid) -> Vec<crate::sys::Pid>,
    f: &mut dyn FnMut(crate::sys::Pid, u64),
) {
    let mut todo = children(pid);
    let mut seen = 0;
    while let Some(c) = todo.pop() {
        seen += 1;
        if seen > TREE_MAX {
            break;
        }
        // A descendant gone meanwhile counts nothing.
        if let Some((_, t)) = sys::state_and_cpu(c) {
            f(c, t);
            todo.extend(children(c));
        }
    }
}

/// CPU time a leader's tree must gain (or lose: a child exited) to count as moving. A blocked
/// or stopped process is still charged a few µs now and then.
const CPU_MOVED: u64 = 1_000_000;

/// Why a flight leader was found stalled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallCause {
    /// Its rustc was stopped (`SSTOP`) for `stopped_for`.
    Stopped,
    /// Its rustc and descendants used no CPU for `leader_stall`.
    NoCpu,
    /// Its rustc exited, but no `Exit` from its wrapper followed within `stopped_for`: the
    /// wrapper is stuck, say blocked writing to a pipe nobody reads.
    NoExit,
}

impl StallCause {
    /// Every cause, in index order.
    pub const ALL: [StallCause; 3] = [StallCause::Stopped, StallCause::NoCpu, StallCause::NoExit];

    /// The cause's key in `stats.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            StallCause::Stopped => "stopped",
            StallCause::NoCpu => "no_cpu",
            StallCause::NoExit => "no_exit",
        }
    }
}

/// What [`Liveness`] tells its owner: leader `pid` (of `flight`, under `key`) stalled
/// (`Some(cause)`), or moves again (`None`, after it stalled).
pub type LivenessFn =
    Box<dyn Fn(crate::sys::Pid, &Weak<Flight>, &Digest, Option<StallCause>) + Send + Sync>;

/// What [`LivenessHandle::watch_stopped`] tells its owner: the process has been stopped for
/// `stopped_for` (true), or runs again after that (false).
pub type StoppedFn = Box<dyn Fn(bool) + Send + Sync>;

/// Liveness: one thread samples every watched rustc each `every`.
///
/// A flight leader's rustc ([`Liveness::watch`]) is reported when it has been stopped for
/// `stopped_for`, when its tree's CPU time hasn't moved for `leader_stall` ([`sample_tree`]),
/// or when it exited and no `Exit` (the watch's [`Liveness::cancel`]) followed within
/// `stopped_for`. A slot's rustc ([`LivenessHandle::watch_stopped`]) is
/// reported when it has been stopped for `stopped_for`, and when it runs again. The thread
/// starts with the first watch and waits on nothing but watches while none is left: no timer
/// runs without a watched rustc.
pub struct Liveness {
    shared: Arc<LiveShared>,
}

/// A [`Liveness`] for admission to watch its slots' rustc with; it doesn't keep it alive.
#[derive(Clone, Default)]
pub struct LivenessHandle(Weak<LiveShared>);

struct LiveShared {
    every: Duration,
    stopped_for: Duration,
    leader_stall: Duration,
    on_change: OnceLock<LivenessFn>,
    inner: Mutex<LiveInner>,
    cv: Condvar,
}

#[derive(Default)]
struct LiveInner {
    next: u64,
    watched: HashMap<u64, Watched>,
    /// The sampling thread runs.
    thread: bool,
    /// The last try to start it failed (thread exhaustion): nothing is watched until a later
    /// watch starts it (never given up for the life of the daemon).
    spawn_failed: bool,
    /// Starts to fail before one is let through (tests).
    #[cfg(test)]
    fail_spawns: u32,
    shutdown: bool,
}

/// One watched rustc.
struct Watched {
    pid: crate::sys::Pid,
    /// Its start time: a pid reused by another process is not this rustc.
    start: Option<u64>,
    /// Since when it has been seen stopped, sample after sample.
    stopped_since: Option<Instant>,
    what: What,
}

enum What {
    Leader(Lead),
    /// A slot's rustc: reported to `report` when stopped for `stopped_for` (`stopped`), and
    /// when it runs again.
    Slot {
        stopped: bool,
        report: Arc<dyn Fn(bool) + Send + Sync>,
    },
}

/// A watched flight leader.
struct Lead {
    flight: Weak<Flight>,
    key: Digest,
    /// Its tree's CPU time when it last moved ([`CPU_MOVED`]), and when that was (or when
    /// the watch began).
    cpu_ns: u64,
    moved: Instant,
    /// Reported stalled (and why).
    stalled: Option<StallCause>,
    /// Its exit ([`ProcWatch`]), which starts the wait for its `Exit`.
    exit: Option<WatchId>,
    /// When its rustc was found gone: its `Exit` is due within `stopped_for`.
    exited: Option<Instant>,
}

/// One report, made outside every lock.
enum Report {
    Leader(crate::sys::Pid, Weak<Flight>, Digest, Option<StallCause>),
    Slot(Arc<dyn Fn(bool) + Send + Sync>, bool),
}

impl std::fmt::Debug for Liveness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Liveness")
    }
}

impl std::fmt::Debug for LivenessHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LivenessHandle")
    }
}

fn live_lock(m: &Mutex<LiveInner>) -> std::sync::MutexGuard<'_, LiveInner> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Liveness {
    /// Watching with these intervals; nothing is reported until [`Liveness::on_change`].
    pub fn new(every: Duration, stopped_for: Duration, leader_stall: Duration) -> Liveness {
        Liveness {
            shared: Arc::new(LiveShared {
                every: every.max(Duration::from_millis(1)),
                stopped_for,
                leader_stall,
                on_change: OnceLock::new(),
                inner: Mutex::new(LiveInner::default()),
                cv: Condvar::new(),
            }),
        }
    }

    /// Report leaders' stalls (and recoveries) to `f`, on the sampling thread. Only the first
    /// call has effect.
    pub fn on_change(&self, f: LivenessFn) {
        let _ = self.shared.on_change.set(f);
    }

    /// A handle to watch slots' rustc with.
    pub fn handle(&self) -> LivenessHandle {
        LivenessHandle(Arc::downgrade(&self.shared))
    }

    /// Watch `pid`, the rustc leading `flight` (in the table under `key`), until
    /// [`Liveness::cancel`] (its `Exit`, or its handler's end): once it exits, the cancel is
    /// due within `stopped_for`. A pid that is gone already is not watched.
    pub fn watch(&self, pid: crate::sys::Pid, flight: Weak<Flight>, key: Digest) -> WatchId {
        let s = &self.shared;
        let id = s.next_id();
        let (start, Some(sample)) = (start_time(pid), sample_tree(pid)) else {
            tracing::debug!(pid, "liveness: leader gone already, not watched");
            return WatchId(id);
        };
        tracing::debug!(pid, id, "liveness: watching a leader");
        if let Some(f) = flight.upgrade() {
            f.set_progress(LeaderProgress {
                cpu_ns: sample.cpu_ns,
                ..LeaderProgress::default()
            });
        }
        let lead = Lead {
            flight,
            key,
            cpu_ns: sample.cpu_ns,
            moved: Instant::now(),
            stalled: None,
            exit: None,
            exited: None,
        };
        if !s.insert(id, pid, start, What::Leader(lead)) {
            return WatchId(id);
        }
        // Its exit starts the wait for its `Exit` at once (else the next sample finds it gone).
        let weak = Arc::downgrade(s);
        let exit = ProcWatch::global().on_exit_unless_lost(
            pid,
            Box::new(move || {
                if let Some(s) = weak.upgrade() {
                    s.exited(id);
                }
            }),
        );
        if let Some(Watched {
            what: What::Leader(l),
            ..
        }) = live_lock(&s.inner).watched.get_mut(&id)
        {
            l.exit = exit;
        }
        WatchId(id)
    }

    /// Stop watching `id` (a no-op once it ended). Nothing is reported: what a stall marked
    /// stays marked ([`crate::daemon::slots::Admission::rustc_stalled`]).
    pub fn cancel(&self, id: WatchId) {
        if let Some(exit) = self.shared.forget(id.0) {
            ProcWatch::global().cancel(exit);
        }
    }

    /// Whether the last try to start the sampling thread failed: until a later watch starts
    /// it, stopped slots keep their tokens and stalled leaders are not demoted (status says
    /// so). False before the first watch.
    pub fn unavailable(&self) -> bool {
        let g = live_lock(&self.shared.inner);
        g.spawn_failed && !g.thread
    }

    /// Make the next `n` starts of the sampling thread fail, as a spawn can under thread
    /// exhaustion (tests).
    #[cfg(test)]
    fn fail_spawns(&self, n: u32) {
        live_lock(&self.shared.inner).fail_spawns = n;
    }

    /// Processes watched now (tests).
    pub fn watched(&self) -> usize {
        live_lock(&self.shared.inner).watched.len()
    }
}

impl Drop for Liveness {
    fn drop(&mut self) {
        live_lock(&self.shared.inner).shutdown = true;
        self.shared.cv.notify_all();
    }
}

impl LivenessHandle {
    /// Watch `pid` (started at `start`), a slot's rustc, until [`LivenessHandle::cancel`] or
    /// until it is gone: `f(true)` once it has been stopped for `stopped_for`, `f(false)` when
    /// it runs again. `None` if it is gone already, or nothing can watch.
    pub fn watch_stopped(&self, pid: crate::sys::Pid, start: u64, f: StoppedFn) -> Option<WatchId> {
        let s = self.0.upgrade()?;
        if start_time(pid) != Some(start) {
            return None;
        }
        let id = s.next_id();
        let what = What::Slot {
            stopped: false,
            report: Arc::from(f),
        };
        s.insert(id, pid, Some(start), what).then_some(WatchId(id))
    }

    /// Stop watching `id` (a no-op once it ended). Never reports.
    pub fn cancel(&self, id: WatchId) {
        if let Some(s) = self.0.upgrade()
            && let Some(exit) = s.forget(id.0)
        {
            ProcWatch::global().cancel(exit);
        }
    }
}

impl LiveShared {
    fn next_id(&self) -> u64 {
        let mut g = live_lock(&self.inner);
        g.next += 1;
        g.next
    }

    /// Watch `pid` as `id`, starting the thread if need be; false if it can't be had (this
    /// time: the next watch tries again, as the heartbeat thread does).
    fn insert(
        self: &Arc<Self>,
        id: u64,
        pid: crate::sys::Pid,
        start: Option<u64>,
        what: What,
    ) -> bool {
        let mut g = live_lock(&self.inner);
        if g.shutdown {
            return false;
        }
        if !g.thread {
            let mine = self.clone();
            #[cfg(test)]
            let fail = g.fail_spawns.checked_sub(1).inspect(|n| g.fail_spawns = *n);
            #[cfg(not(test))]
            let fail: Option<u32> = None;
            let spawned = match fail {
                Some(_) => Err(io::Error::from_raw_os_error(libc::EAGAIN)),
                None => std::thread::Builder::new()
                    .name("mmrc-liveness".into())
                    .stack_size(256 * 1024)
                    .spawn(move || mine.run())
                    .map(drop),
            };
            match spawned {
                Ok(()) => {
                    if g.spawn_failed {
                        tracing::info!("liveness thread started after all");
                    }
                    g.thread = true;
                    g.spawn_failed = false;
                }
                Err(e) => {
                    g.spawn_failed = true;
                    crate::log::limited("liveness_thread", |n| {
                        tracing::error!(
                            "liveness thread: {e}; stopped and stalled rustc go unseen until a \
                             later compile starts it{}",
                            crate::log::more(n)
                        )
                    });
                    return false;
                }
            }
        }
        g.watched.insert(
            id,
            Watched {
                pid,
                start,
                stopped_since: None,
                what,
            },
        );
        if g.watched.len() == 1 {
            self.cv.notify_all();
        }
        true
    }

    /// Leader `id`'s rustc exited: its `Exit` is due within `stopped_for`. It no longer
    /// stalls.
    fn exited(&self, id: u64) {
        let flight = match live_lock(&self.inner).watched.get_mut(&id) {
            Some(Watched {
                what: What::Leader(l),
                ..
            }) => {
                l.exited.get_or_insert_with(Instant::now);
                l.flight.clone()
            }
            _ => return,
        };
        clear_stall(&flight);
    }

    /// Drop watch `id`, without a report; its exit watch, if it had one. A leader's stall is
    /// no longer told to its followers.
    fn forget(&self, id: u64) -> Option<WatchId> {
        let w = live_lock(&self.inner).watched.remove(&id)?;
        match w.what {
            What::Leader(l) => {
                clear_stall(&l.flight);
                l.exit
            }
            What::Slot { .. } => None,
        }
    }

    /// Tell the owner, outside every lock; a report that panics is logged and forgotten.
    fn report(&self, r: Report) {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match r {
            Report::Leader(pid, flight, key, cause) => {
                tracing::debug!(pid, ?cause, "liveness: leader");
                if let Some(f) = self.on_change.get() {
                    f(pid, &flight, &key, cause)
                }
            }
            Report::Slot(f, stopped) => f(stopped),
        }));
        if r.is_err() {
            tracing::error!("a liveness report panicked");
        }
    }

    /// The sampling thread: while anything is watched, sample every rustc each `every`
    /// (outside the lock), then report what changed (outside it too).
    fn run(self: Arc<Self>) {
        let mut g = live_lock(&self.inner);
        let mut next = Instant::now() + self.every;
        loop {
            if g.shutdown {
                return;
            }
            if g.watched.is_empty() {
                g = self.cv.wait(g).unwrap_or_else(|p| p.into_inner());
                next = Instant::now() + self.every;
                continue;
            }
            let left = next.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                g = self
                    .cv
                    .wait_timeout(g, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
                continue;
            }
            next = Instant::now() + self.every;
            // A leader's tree, a slot's rustc alone; an exited leader isn't sampled.
            let probes: Vec<(u64, crate::sys::Pid, bool)> = g
                .watched
                .iter()
                .filter_map(|(&i, w)| match &w.what {
                    What::Leader(l) if l.exited.is_some() => None,
                    What::Leader(_) => Some((i, w.pid, true)),
                    What::Slot { .. } => Some((i, w.pid, false)),
                })
                .collect();
            drop(g);
            let samples: HashMap<u64, (Option<u64>, Option<ProcSample>)> = probes
                .into_iter()
                .map(|(i, pid, tree)| {
                    let s = if tree {
                        sample_tree(pid)
                    } else {
                        sys::state_and_cpu(pid)
                            .map(|(stopped, cpu_ns)| ProcSample { stopped, cpu_ns })
                    };
                    (i, (start_time(pid), s))
                })
                .collect();
            let now = Instant::now();
            let (mut reports, mut ended, mut progress) = (Vec::new(), Vec::new(), Vec::new());
            // Leaders whose rustc is gone: no stall to tell (a sample from before may have
            // been set since `exited` cleared it).
            let mut gone = Vec::new();
            g = live_lock(&self.inner);
            for (&id, w) in g.watched.iter_mut() {
                let exited = matches!(&w.what, What::Leader(l) if l.exited.is_some());
                let alive = match samples.get(&id) {
                    Some((start, s)) => s.filter(|_| start.is_some() && *start == w.start),
                    // Watched since the samples were taken: next time.
                    None if !exited => continue,
                    None => None,
                };
                if let Some(s) = alive {
                    w.stopped_since = if s.stopped {
                        Some(w.stopped_since.unwrap_or(now))
                    } else {
                        None
                    };
                }
                let stopped_since = w.stopped_since;
                let long_stopped =
                    stopped_since.is_some_and(|t| now.duration_since(t) >= self.stopped_for);
                match &mut w.what {
                    What::Slot { stopped, report } => {
                        if alive.is_none() {
                            // Gone (or its pid reused): what it marked stays until its slot
                            // goes.
                            ended.push(id);
                        } else if long_stopped != *stopped {
                            *stopped = long_stopped;
                            reports.push(Report::Slot(report.clone(), long_stopped));
                        }
                    }
                    What::Leader(l) => {
                        let Some(s) = alive else {
                            // Gone: its `Exit` is due within `stopped_for`.
                            gone.push(l.flight.clone());
                            let t = *l.exited.get_or_insert(now);
                            if now.duration_since(t) >= self.stopped_for {
                                ended.push(id);
                                if l.stalled != Some(StallCause::NoExit) {
                                    reports.push(Report::Leader(
                                        w.pid,
                                        l.flight.clone(),
                                        l.key,
                                        Some(StallCause::NoExit),
                                    ));
                                }
                            }
                            continue;
                        };
                        if s.cpu_ns.abs_diff(l.cpu_ns) >= CPU_MOVED {
                            l.cpu_ns = s.cpu_ns;
                            l.moved = now;
                        }
                        progress.push((
                            l.flight.clone(),
                            self.progress(s.cpu_ns, l, stopped_since, now),
                        ));
                        let cause = if long_stopped {
                            Some(StallCause::Stopped)
                        } else if now.duration_since(l.moved) >= self.leader_stall {
                            Some(StallCause::NoCpu)
                        } else {
                            None
                        };
                        if cause.is_some() != l.stalled.is_some() {
                            l.stalled = cause;
                            reports.push(Report::Leader(w.pid, l.flight.clone(), l.key, cause));
                        }
                    }
                }
            }
            let exits: Vec<WatchId> = ended
                .into_iter()
                .filter_map(|id| match g.watched.remove(&id)?.what {
                    What::Leader(l) => l.exit,
                    What::Slot { .. } => None,
                })
                .collect();
            drop(g);
            for exit in exits {
                ProcWatch::global().cancel(exit);
            }
            // Notices read it; a flight's own lock, never this one's.
            for (flight, p) in progress {
                if let Some(f) = flight.upgrade() {
                    f.set_progress(p);
                }
            }
            for flight in gone {
                clear_stall(&flight);
            }
            for r in reports {
                self.report(r);
            }
            g = live_lock(&self.inner);
        }
    }

    /// What followers' notices say of leader `l`, sampled at `now` with tree CPU `cpu_ns`,
    /// seen stopped since `stopped_since`: a stall is worth saying once it is stopped, or once
    /// its CPU hasn't moved for a quarter of `leader_stall` (at least two samples); with when
    /// it is demoted unless it moves first.
    fn progress(
        &self,
        cpu_ns: u64,
        l: &Lead,
        stopped_since: Option<Instant>,
        now: Instant,
    ) -> LeaderProgress {
        let worth = (self.leader_stall / 4).max(self.every * 2);
        let (stalled_since, demoted_at) = match stopped_since {
            Some(t) => (Some(t), Some(t + self.stopped_for)),
            None if now.duration_since(l.moved) >= worth => {
                (Some(l.moved), Some(l.moved + self.leader_stall))
            }
            None => (None, None),
        };
        LeaderProgress {
            cpu_ns,
            stalled_since,
            demoted_at,
            stopped: stopped_since.is_some(),
        }
    }
}

/// `flight`'s leader's rustc no longer runs here (it exited, or is no longer watched): its
/// followers are told its CPU still, but no stall that keeps growing.
fn clear_stall(flight: &Weak<Flight>) {
    let Some(f) = flight.upgrade() else {
        return;
    };
    let p = f.progress();
    if p.stalled_since.is_some() || p.demoted_at.is_some() || p.stopped {
        f.set_progress(LeaderProgress {
            cpu_ns: p.cpu_ns,
            ..LeaderProgress::default()
        });
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;

    /// The registration failed because the process is gone (`ESRCH`).
    pub(super) fn gone(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::ESRCH)
    }
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub(super) struct Sys {
        kq: OwnedFd,
    }

    /// A change to `pid`'s watch, carrying generation `generation` back in its event.
    fn change(pid: crate::sys::Pid, flags: u16, generation: u64) -> libc::kevent {
        libc::kevent {
            ident: pid as usize,
            filter: libc::EVFILT_PROC,
            flags,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: generation as usize as *mut libc::c_void,
        }
    }

    impl Sys {
        pub(super) fn new() -> io::Result<Sys> {
            // SAFETY: kqueue takes no arguments; the fd is owned from here.
            let fd = unsafe { libc::kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor we own.
            let kq = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: fcntl on our own descriptor.
            unsafe { libc::fcntl(kq.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
            Ok(Sys { kq })
        }

        /// Watch `pid` for `NOTE_EXIT`, its event carrying `generation`: `ESRCH` if it is gone (an
        /// exiting process fires at once).
        pub(super) fn add(&self, pid: crate::sys::Pid, generation: u64) -> io::Result<()> {
            let ev = change(pid, libc::EV_ADD | libc::EV_ONESHOT, generation);
            // SAFETY: one change, no events out, on our kqueue.
            let r = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    &ev,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Stop watching `pid`; an exit of it not yet reported never is.
        pub(super) fn remove(&self, pid: crate::sys::Pid) {
            let ev = change(pid, libc::EV_DELETE, 0);
            // SAFETY: as in `add`; a pid no longer registered is ENOENT, ignored.
            unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    &ev,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
        }

        /// Block until some watched process exits; the pids that did, each with the generation
        /// it was watched with.
        pub(super) fn wait(&self) -> Vec<(crate::sys::Pid, u64)> {
            // SAFETY: an all-zero kevent array is a valid output buffer.
            let mut evs: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
            loop {
                // SAFETY: no changes in, up to 64 events out, no timeout.
                let n = unsafe {
                    libc::kevent(
                        self.kq.as_raw_fd(),
                        std::ptr::null(),
                        0,
                        evs.as_mut_ptr(),
                        evs.len() as libc::c_int,
                        std::ptr::null(),
                    )
                };
                if n < 0 {
                    if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    // Not expected on a kqueue we own; don't spin.
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    continue;
                }
                return evs[..n as usize]
                    .iter()
                    .filter(|e| e.filter == libc::EVFILT_PROC)
                    .map(|e| (e.ident as crate::sys::Pid, e.udata as usize as u64))
                    .collect();
            }
        }
    }

    pub(super) fn rss(pid: crate::sys::Pid) -> Option<(u64, u64)> {
        if let Some(r) = crate::sys::footprint(pid) {
            return Some((r.ri_phys_footprint, 0));
        }
        // SAFETY: proc_pidinfo writes at most `size` bytes into the zeroed struct.
        unsafe {
            let mut ti: libc::proc_taskinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut ti as *mut libc::proc_taskinfo).cast(),
                size,
            );
            (n == size).then_some((ti.pti_resident_size, 0))
        }
    }

    pub(super) fn start_time(pid: crate::sys::Pid) -> Option<u64> {
        parent_and_start(pid).map(|(_, start)| start)
    }

    pub(super) fn parent_and_start(pid: crate::sys::Pid) -> Option<(crate::sys::Pid, u64)> {
        // SAFETY: as in `rss`.
        unsafe {
            let mut bi: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut bi as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            (n == size).then(|| {
                (
                    bi.pbi_ppid as crate::sys::Pid,
                    bi.pbi_start_tvsec * 1_000_000 + bi.pbi_start_tvusec,
                )
            })
        }
    }

    /// `mach_timebase_info_data_t` (libc's binding is deprecated in favour of the `mach2`
    /// crate).
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        /// `<mach/mach_time.h>`.
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// Nanoseconds per Mach time unit, as (numer, denom): task times are in Mach units, which
    /// are not nanoseconds on Apple silicon.
    fn timebase() -> (u64, u64) {
        static TB: OnceLock<(u64, u64)> = OnceLock::new();
        *TB.get_or_init(|| {
            let mut tb = Timebase { numer: 0, denom: 0 };
            // SAFETY: fills the struct.
            let ok = unsafe { mach_timebase_info(&mut tb) } == 0 && tb.denom != 0;
            if ok {
                (u64::from(tb.numer), u64::from(tb.denom))
            } else {
                (1, 1)
            }
        })
    }

    /// Whether `pid` is stopped, and its own CPU time in ns. `None` if gone or a zombie.
    pub(super) fn state_and_cpu(pid: crate::sys::Pid) -> Option<(bool, u64)> {
        // SAFETY: as in `rss`, for both structs.
        let (bi, ti) = unsafe {
            let mut bi: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut bi as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            if n != size {
                return None;
            }
            let mut ti: libc::proc_taskinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut ti as *mut libc::proc_taskinfo).cast(),
                size,
            );
            // A zombie has no task.
            if n != size {
                return None;
            }
            (bi, ti)
        };
        if bi.pbi_status == libc::SZOMB {
            return None;
        }
        let (numer, denom) = timebase();
        let units = u128::from(ti.pti_total_user) + u128::from(ti.pti_total_system);
        let ns = u64::try_from(units * u128::from(numer) / u128::from(denom)).unwrap_or(u64::MAX);
        Some((bi.pbi_status == libc::SSTOP, ns))
    }

    /// `pid`'s children now (empty if none, or gone).
    pub(super) fn children(pid: crate::sys::Pid) -> Vec<crate::sys::Pid> {
        let mut cap = 64usize;
        loop {
            let mut buf: Vec<crate::sys::Pid> = vec![0; cap];
            let bytes = (cap * std::mem::size_of::<crate::sys::Pid>()) as libc::c_int;
            // SAFETY: writes at most `bytes` into `buf`; returns how many pids it wrote.
            let n = unsafe { libc::proc_listchildpids(pid, buf.as_mut_ptr().cast(), bytes) };
            let Ok(n) = usize::try_from(n) else {
                return Vec::new();
            };
            if n < cap || cap >= super::TREE_MAX {
                buf.truncate(n.min(cap));
                buf.retain(|&p| p > 0);
                return buf;
            }
            cap *= 4;
        }
    }

    /// Every process now.
    pub(in crate::daemon) fn all_pids() -> Vec<crate::sys::Pid> {
        let mut cap = 4096usize;
        loop {
            let mut buf: Vec<crate::sys::Pid> = vec![0; cap];
            let bytes = (cap * std::mem::size_of::<crate::sys::Pid>()) as libc::c_int;
            // SAFETY: writes at most `bytes` into `buf`; returns how many pids it wrote.
            let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
            let Ok(n) = usize::try_from(n) else {
                return Vec::new();
            };
            if n < cap || cap >= 1 << 20 {
                buf.truncate(n.min(cap));
                return buf;
            }
            cap *= 4;
        }
    }

    /// Every process of this user now, and its parent.
    pub(super) fn parents() -> Option<Vec<(crate::sys::Pid, crate::sys::Pid)>> {
        let all = all_pids().into_iter().filter(|&p| p > 0);
        Some(
            all.filter_map(|p| Some((p, parent_and_start(p)?.0)))
                .collect(),
        )
    }

    pub(super) fn peer(stream: &UnixStream) -> Option<Peer> {
        let fd = stream.as_raw_fd();
        let mut pid: crate::sys::Pid = 0;
        let mut len = std::mem::size_of::<crate::sys::Pid>() as libc::socklen_t;
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getsockopt writes at most `len` bytes into `pid`; getpeereid two ids.
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut crate::sys::Pid).cast(),
                &mut len,
            ) == 0
                && libc::getpeereid(fd, &mut uid, &mut gid) == 0
        };
        (ok && pid > 0).then_some(Peer {
            pid,
            uid,
            start: None,
        })
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod sys {
    use super::*;

    /// The registration failed because the process is gone (`ESRCH`).
    pub(super) fn gone(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::ESRCH)
    }
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// pidfds polled by the watcher's thread, which a pipe wakes when the set changes. Only
    /// that thread closes them (`gone`), so it never polls a number reused meanwhile.
    pub(super) struct Sys {
        fds: Mutex<Fds>,
        wake: (OwnedFd, OwnedFd),
    }

    #[derive(Default)]
    struct Fds {
        /// Each watched pid's pidfd, with the generation it was added with.
        live: HashMap<crate::sys::Pid, (u64, OwnedFd)>,
        gone: Vec<OwnedFd>,
    }

    impl Sys {
        /// An error too if this kernel can't open pidfds (before Linux 5.3, gVisor, or a
        /// seccomp profile that refuses `pidfd_open`): no watcher then, so `running()` is
        /// false and slots end with their wrapper, instead of every watch failing and its
        /// slot being released while the work it admitted still runs.
        pub(super) fn new() -> io::Result<Sys> {
            // SAFETY: pidfd_open(our own pid, 0) returns a new descriptor or -1.
            let probe = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) };
            if probe < 0 {
                let e = io::Error::last_os_error();
                return Err(io::Error::new(e.kind(), format!("pidfd_open: {e}")));
            }
            // SAFETY: the fresh descriptor the probe opened, closed here.
            drop(unsafe { OwnedFd::from_raw_fd(probe as libc::c_int) });
            let mut p = [0; 2];
            // SAFETY: pipe2 fills two descriptors we then own.
            if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fresh descriptors we own.
            let wake = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
            Ok(Sys {
                fds: Mutex::new(Fds::default()),
                wake,
            })
        }

        fn poke(&self) {
            // SAFETY: a one-byte write to our pipe; full means a wake is pending already.
            unsafe { libc::write(self.wake.1.as_raw_fd(), [0u8].as_ptr().cast(), 1) };
        }

        /// Watch `pid`, its exit reported with `generation`: `ESRCH` if gone; a kernel without pidfds
        /// can't watch (the caller runs it at once).
        pub(super) fn add(&self, pid: crate::sys::Pid, generation: u64) -> io::Result<()> {
            // SAFETY: pidfd_open(pid, 0) returns a new descriptor or -1.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a fresh descriptor we own.
            let fd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
            let mut g = self.fds.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, old)) = g.live.insert(pid, (generation, fd)) {
                g.gone.push(old);
            }
            drop(g);
            self.poke();
            Ok(())
        }

        pub(super) fn remove(&self, pid: crate::sys::Pid) {
            let mut g = self.fds.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((_, fd)) = g.live.remove(&pid) {
                g.gone.push(fd);
            }
            drop(g);
            self.poke();
        }

        /// Block until some watched process exits; the pids that did, each with the generation
        /// it was watched with.
        pub(super) fn wait(&self) -> Vec<(crate::sys::Pid, u64)> {
            loop {
                let (pids, mut fds): (Vec<(crate::sys::Pid, u64)>, Vec<libc::pollfd>) = {
                    let mut g = self.fds.lock().unwrap_or_else(|p| p.into_inner());
                    g.gone.clear();
                    g.live
                        .iter()
                        .map(|(&pid, (generation, fd))| {
                            (
                                (pid, *generation),
                                libc::pollfd {
                                    fd: fd.as_raw_fd(),
                                    events: libc::POLLIN,
                                    revents: 0,
                                },
                            )
                        })
                        .unzip()
                };
                fds.push(libc::pollfd {
                    fd: self.wake.0.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                // SAFETY: poll on descriptors that stay open until this thread closes them.
                let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                let err = (n < 0).then(io::Error::last_os_error);
                let mut buf = [0u8; 64];
                // SAFETY: draining our own non-blocking pipe.
                while unsafe {
                    libc::read(self.wake.0.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                } > 0
                {}
                if err.is_some_and(|e| e.kind() != io::ErrorKind::Interrupted) {
                    // No memory, or more descriptors than allowed: don't spin.
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                if n <= 0 {
                    continue;
                }
                let exited: Vec<(crate::sys::Pid, u64)> = pids
                    .iter()
                    .zip(&fds)
                    .filter(|(_, f)| f.revents & libc::POLLIN != 0)
                    .map(|(&p, _)| p)
                    .collect();
                if !exited.is_empty() {
                    return exited;
                }
            }
        }
    }

    pub(super) fn rss(pid: crate::sys::Pid) -> Option<(u64, u64)> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let kib = |key: &str| {
            let line = status.lines().find_map(|l| l.strip_prefix(key))?;
            line.split_whitespace().next()?.parse::<u64>().ok()
        };
        // A process that ended has neither, a kernel without swap no `VmSwap`.
        let (ram, swap) = (kib("VmRSS:")?, kib("VmSwap:").unwrap_or(0));
        Some(((ram + swap) * 1024, swap * 1024))
    }

    pub(super) fn start_time(pid: crate::sys::Pid) -> Option<u64> {
        parent_and_start(pid).map(|(_, start)| start)
    }

    pub(super) fn parent_and_start(pid: crate::sys::Pid) -> Option<(crate::sys::Pid, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Exited, not reaped: gone, as macOS says too.
        if crate::sys::exited_stat(&stat) {
            return None;
        }
        // Fields 4 (ppid) and 22 (starttime, clock ticks since boot), counted after the
        // `(comm)` field.
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let parent: crate::sys::Pid = fields.get(1)?.parse().ok()?;
        let ticks: u64 = fields.get(19)?.parse().ok()?;
        Some((parent, ticks))
    }

    /// Whether `pid` is stopped (state `T`, or `t` traced), and its own CPU time (utime +
    /// stime) in ns. `None` if gone or a zombie.
    pub(super) fn state_and_cpu(pid: crate::sys::Pid) -> Option<(bool, u64)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields 3 (state), 14 (utime) and 15 (stime), counted after the `(comm)` field.
        let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
        let state = *fields.first()?;
        if state == "Z" || state == "X" {
            return None;
        }
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
        let ns = (u128::from(utime + stime) * 1_000_000_000 / u128::from(hz)) as u64;
        Some((state == "T" || state == "t", ns))
    }

    /// `pid`'s children now, from each of its threads' `children` list (empty if none, gone, or
    /// the kernel has no such lists).
    pub(super) fn children(pid: crate::sys::Pid) -> Vec<crate::sys::Pid> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in tasks.flatten() {
            if let Ok(s) = std::fs::read_to_string(t.path().join("children")) {
                out.extend(
                    s.split_whitespace()
                        .filter_map(|p| p.parse::<crate::sys::Pid>().ok()),
                );
            }
            if out.len() >= super::TREE_MAX {
                break;
            }
        }
        out
    }

    /// `None`: a process's own list of children costs less than all processes.
    pub(super) fn parents() -> Option<Vec<(crate::sys::Pid, crate::sys::Pid)>> {
        None
    }

    pub(super) fn peer(stream: &UnixStream) -> Option<Peer> {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes into `cred`.
        let ok = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            ) == 0
        };
        (ok && cred.pid > 0).then_some(Peer {
            pid: cred.pid,
            uid: cred.uid,
            start: None,
        })
    }
}

/// Windows: each watched process's handle is waited for by the thread pool
/// (`RegisterWaitForSingleObject`, once), whose callback queues its pid for the watcher's thread.
#[cfg(windows)]
mod sys {
    use super::*;
    use crate::sys::windows::{Handle, open};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        INFINITE, PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWaitEx,
        WT_EXECUTEINWAITTHREAD, WT_EXECUTEONLYONCE,
    };

    /// The registration failed because no process has that id (`OpenProcess` refuses it).
    pub(super) fn gone(e: &io::Error) -> bool {
        e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
    }

    /// Pids whose process exited, each with the generation it was watched with, for
    /// [`Sys::wait`].
    #[derive(Default)]
    struct Exited {
        pids: Mutex<Vec<(crate::sys::Pid, u64)>>,
        cv: Condvar,
    }

    /// What a wait's callback is handed.
    struct Ctx {
        pid: crate::sys::Pid,
        generation: u64,
        exited: Arc<Exited>,
    }

    /// One registered wait: the process handle, the wait handle and its callback's context
    /// (freed once the wait is unregistered).
    struct Watch {
        _process: Handle,
        wait: usize,
        ctx: usize,
    }

    pub(super) struct Sys {
        exited: Arc<Exited>,
        live: Mutex<HashMap<crate::sys::Pid, Watch>>,
    }

    unsafe extern "system" fn fired(ctx: *mut core::ffi::c_void, _timed_out: bool) {
        // SAFETY: the context of a wait not yet unregistered (it is freed only after
        // `UnregisterWaitEx` has waited for this callback).
        let ctx = unsafe { &*(ctx as *const Ctx) };
        let mut g = ctx.exited.pids.lock().unwrap_or_else(|p| p.into_inner());
        g.push((ctx.pid, ctx.generation));
        ctx.exited.cv.notify_one();
    }

    /// Unregister `w`'s wait (waiting for a callback in progress) and free its context.
    fn unregister(w: Watch) {
        // SAFETY: a wait handle registered once; INVALID_HANDLE_VALUE waits for its callback.
        unsafe { UnregisterWaitEx(w.wait as HANDLE, INVALID_HANDLE_VALUE) };
        // SAFETY: the context `add` leaked for this wait, whose callback can no longer run.
        drop(unsafe { Box::from_raw(w.ctx as *mut Ctx) });
    }

    impl Sys {
        pub(super) fn new() -> io::Result<Sys> {
            Ok(Sys {
                exited: Arc::default(),
                live: Mutex::new(HashMap::new()),
            })
        }

        /// Watch `pid`, its exit reported with `generation`.
        pub(super) fn add(&self, pid: crate::sys::Pid, generation: u64) -> io::Result<()> {
            let process = open(pid, PROCESS_SYNCHRONIZE)?;
            let ctx = Box::into_raw(Box::new(Ctx {
                pid,
                generation,
                exited: self.exited.clone(),
            }));
            let mut wait: HANDLE = std::ptr::null_mut();
            // SAFETY: `ctx` lives until the wait is unregistered; the callback only queues.
            let ok = unsafe {
                RegisterWaitForSingleObject(
                    &mut wait,
                    process.0,
                    Some(fired),
                    ctx as *const core::ffi::c_void,
                    INFINITE,
                    WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                // SAFETY: never registered: no callback holds it.
                drop(unsafe { Box::from_raw(ctx) });
                return Err(e);
            }
            let w = Watch {
                _process: process,
                wait: wait as usize,
                ctx: ctx as usize,
            };
            let old = self
                .live
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(pid, w);
            if let Some(old) = old {
                unregister(old);
            }
            Ok(())
        }

        pub(super) fn remove(&self, pid: crate::sys::Pid) {
            let w = self
                .live
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&pid);
            if let Some(w) = w {
                unregister(w);
            }
        }

        /// Block until some watched process exits; the pids that did, each with the generation
        /// it was watched with.
        pub(super) fn wait(&self) -> Vec<(crate::sys::Pid, u64)> {
            let mut g = self.exited.pids.lock().unwrap_or_else(|p| p.into_inner());
            while g.is_empty() {
                g = self.exited.cv.wait(g).unwrap_or_else(|p| p.into_inner());
            }
            std::mem::take(&mut *g)
        }
    }

    pub(super) fn rss(pid: crate::sys::Pid) -> Option<(u64, u64)> {
        crate::sys::windows::rss(pid).map(|held| (held, 0))
    }

    pub(super) fn start_time(pid: crate::sys::Pid) -> Option<u64> {
        parent_and_start(pid).map(|(_, start)| start)
    }

    pub(super) fn parent_and_start(pid: crate::sys::Pid) -> Option<(crate::sys::Pid, u64)> {
        crate::sys::windows::parent_and_start(pid)
    }

    pub(super) fn state_and_cpu(pid: crate::sys::Pid) -> Option<(bool, u64)> {
        crate::sys::windows::state_and_cpu(pid)
    }

    pub(super) fn children(pid: crate::sys::Pid) -> Vec<crate::sys::Pid> {
        crate::sys::windows::children(pid)
    }

    /// Every process now, and its parent.
    pub(super) fn parents() -> Option<Vec<(crate::sys::Pid, crate::sys::Pid)>> {
        Some(crate::sys::windows::processes())
    }

    pub(super) fn peer(stream: &UnixStream) -> Option<Peer> {
        crate::sys::net::peer(stream).map(|(pid, uid)| Peer {
            pid,
            uid,
            start: None,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    fn sleeper(secs: &str) -> std::process::Child {
        std::process::Command::new("sleep")
            .arg(secs)
            .spawn()
            .unwrap()
    }

    #[test]
    fn on_exit_runs_when_the_process_exits() {
        let mut c = sleeper("0.3");
        let (tx, rx) = mpsc::channel();
        let pid = c.id() as crate::sys::Pid;
        let t2 = tx.clone();
        ProcWatch::global().on_exit(pid, Box::new(move || tx.send(1).unwrap()));
        // A second watch of the same pid runs too.
        ProcWatch::global().on_exit(pid, Box::new(move || t2.send(2).unwrap()));
        assert!(rx.try_recv().is_err(), "ran before the exit");
        let mut got = vec![
            rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            rx.recv_timeout(Duration::from_secs(60)).unwrap(),
        ];
        got.sort();
        assert_eq!(got, [1, 2]);
        c.wait().unwrap();
    }

    #[test]
    fn on_exit_of_a_gone_or_exited_process_runs_at_once() {
        let (tx, rx) = mpsc::channel();
        let mut c = sleeper("0");
        let pid = c.id() as crate::sys::Pid;
        c.wait().unwrap();
        let t = tx.clone();
        ProcWatch::global().on_exit(pid, Box::new(move || t.send(()).unwrap()));
        rx.try_recv().expect("ran at once for a reaped pid");
        // A zombie (exited, not reaped) fires too.
        let mut z = sleeper("0");
        let zpid = z.id() as crate::sys::Pid;
        std::thread::sleep(Duration::from_millis(300));
        ProcWatch::global().on_exit(zpid, Box::new(move || tx.send(()).unwrap()));
        rx.recv_timeout(Duration::from_secs(60))
            .expect("ran for a zombie");
        z.wait().unwrap();
    }

    /// A process the kernel would not watch (no descriptor left) is polled: its exit is told
    /// when it exits, not at once.
    #[test]
    fn an_exit_the_kernel_cannot_tell_is_polled() {
        let mut c = sleeper("600");
        let pid = c.id() as crate::sys::Pid;
        let (tx, rx) = mpsc::channel();
        poll_exit(pid, start_time(pid), Box::new(move || tx.send(()).unwrap()));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        c.kill().unwrap();
        c.wait().unwrap();
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
    }

    #[test]
    fn cancelled_watch_never_runs() {
        let mut c = sleeper("0.3");
        let pid = c.id() as crate::sys::Pid;
        let (tx, rx) = mpsc::channel::<u32>();
        let t = tx.clone();
        let id = ProcWatch::global().on_exit(pid, Box::new(move || t.send(1).unwrap()));
        ProcWatch::global().on_exit(pid, Box::new(move || tx.send(2).unwrap()));
        ProcWatch::global().cancel(id);
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), 2);
        c.wait().unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        ProcWatch::global().cancel(id); // ran or cancelled: a no-op
    }

    /// A pid reused by a new process while an earlier one's watch is still there: the earlier
    /// process's callbacks run at once, the new one's only when it exits, and an exit reported
    /// for the earlier watch's generation runs none of the new one's.
    #[test]
    fn reused_pid_never_fires_the_new_process_watches() {
        let w = ProcWatch::start(false);
        let mut c = sleeper("60");
        let pid = c.id() as crate::sys::Pid;
        let (tx, rx) = mpsc::channel::<&str>();
        let t = tx.clone();
        w.on_exit(pid, Box::new(move || t.send("earlier").unwrap()));
        // The watch stands for an earlier process of this pid: another start time.
        let old_generation = {
            let mut g = lock(&w.inner);
            let watched = g.by_pid.get_mut(&pid).unwrap();
            watched.start = watched.start.map(|s| s.wrapping_add(1));
            watched.generation
        };
        let t = tx.clone();
        w.on_exit(pid, Box::new(move || t.send("new").unwrap()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), "earlier");
        assert!(
            w.exited(pid, old_generation).is_empty(),
            "the earlier watch's exit is not the new process's"
        );
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), "new");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    /// A callback that panics is caught and the watcher lives on.
    /// If its thread dies anyway, the watcher falls back: `running` goes false (status says
    /// so), held-slot watches run at once, cargo watches are dropped, and later watches run at
    /// once.
    #[test]
    fn panicking_callback_caught_and_lost_thread_falls_back() {
        let w = ProcWatch::start(false);
        assert!(w.running());
        let (tx, rx) = mpsc::channel::<&str>();
        let mut a = sleeper("0.2");
        w.on_exit(
            a.id() as crate::sys::Pid,
            Box::new(|| panic!("callback panics (test)")),
        );
        let t = tx.clone();
        w.on_exit(
            a.id() as crate::sys::Pid,
            Box::new(move || t.send("after").unwrap()),
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), "after");
        a.wait().unwrap();
        assert!(
            w.running(),
            "a panicking callback leaves the thread running"
        );
        let mut b = sleeper("0.2");
        let t = tx.clone();
        w.on_exit(
            b.id() as crate::sys::Pid,
            Box::new(move || t.send("again").unwrap()),
        );
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), "again");
        b.wait().unwrap();
        // Now the thread dies outside any callback.
        let mut held = sleeper("60");
        let mut cargo = sleeper("60");
        let t = tx.clone();
        w.on_exit(
            held.id() as crate::sys::Pid,
            Box::new(move || t.send("held").unwrap()),
        );
        let t = tx.clone();
        let cargo_watch = w.on_exit_unless_lost(
            cargo.id() as crate::sys::Pid,
            Box::new(move || t.send("cargo").unwrap()),
        );
        assert!(cargo_watch.is_some());
        w.die.store(true, Ordering::SeqCst);
        let mut wake = sleeper("0");
        w.on_exit(wake.id() as crate::sys::Pid, Box::new(|| {}));
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), "held");
        wake.wait().unwrap();
        assert!(!w.running(), "lost");
        assert_eq!(w.watched(), 0);
        let t = tx.clone();
        w.on_exit(
            held.id() as crate::sys::Pid,
            Box::new(move || t.send("now").unwrap()),
        );
        assert_eq!(rx.try_recv().unwrap(), "now", "unwatched: runs at once");
        let t = tx.clone();
        assert!(
            w.on_exit_unless_lost(
                cargo.id() as crate::sys::Pid,
                Box::new(move || t.send("x").unwrap())
            )
            .is_none()
        );
        drop(tx);
        assert!(rx.recv().is_err(), "the cargo watch never ran");
        for c in [&mut held, &mut cargo] {
            c.kill().unwrap();
            c.wait().unwrap();
        }
    }

    #[test]
    fn watcher_runs_and_peer_is_the_connecting_process() {
        assert!(ProcWatch::global().running());
        let (a, _b) = UnixStream::pair().unwrap();
        let p = peer(&a).expect("credentials");
        assert_eq!(p.pid, std::process::id() as crate::sys::Pid);
        // SAFETY: geteuid has no preconditions.
        assert_eq!(p.uid, unsafe { libc::geteuid() });
        assert_eq!(p.start, start_time(p.pid), "pinned at accept");
    }

    /// A client's `Started` pid is believed only for itself or its child, with
    /// a start time, never the daemon; its `cargo_pid` only if it is its parent.
    #[test]
    fn started_and_cargo_pids_vetted_against_the_peer() {
        let me = std::process::id() as crate::sys::Pid;
        // SAFETY: geteuid and getppid have no preconditions.
        let (uid, parent) = (crate::sys::euid(), crate::sys::parent_pid());
        let peer = Peer {
            pid: me,
            uid,
            start: start_time(me),
        };
        let daemon = 1; // stands for another process: the daemon is not this test here
        let mut c = sleeper("30");
        let child = c.id() as crate::sys::Pid;
        assert_eq!(peer.rustc(child, daemon), start_time(child), "its child");
        assert!(peer.rustc(child, daemon).is_some());
        assert_eq!(
            peer.rustc(me, daemon),
            start_time(me),
            "itself (exec'd rustc)"
        );
        assert_eq!(peer.rustc(parent, daemon), None, "an unrelated process");
        assert_eq!(peer.rustc(me, me), None, "the daemon's own pid");
        assert_eq!(peer.rustc(child, child), None, "the daemon's own pid");
        for pid in [0, 1, -1] {
            assert_eq!(peer.rustc(pid, daemon), None, "pid {pid}");
        }
        let other = Peer {
            uid: uid + 1,
            ..peer
        };
        assert_eq!(other.rustc(child, daemon), None, "another user's word");
        assert_eq!(peer.cargo(parent as u32, None), parent as u32, "its parent");
        assert_eq!(peer.cargo(child as u32, None), 0, "not its parent");
        assert_eq!(peer.cargo(1, None), 0);
        assert_eq!(other.cargo(parent as u32, None), 0);
        // Through its parent (a trampoline that runs it as a child): the parent's parent.
        let grand = parent_and_start(parent).unwrap().0 as u32;
        assert_eq!(
            peer.cargo(grand, Some(parent as u32)),
            grand,
            "via its parent"
        );
        assert_eq!(
            peer.cargo(grand, Some(child as u32)),
            0,
            "via another process"
        );
        assert_eq!(
            peer.cargo(parent as u32, Some(parent as u32)),
            0,
            "not via's parent"
        );
        assert_eq!(other.cargo(grand, Some(parent as u32)), 0);
        // A peer whose number now names another process (it exited and the
        // pid was reused) vouches for nothing: not its children, itself, or its parent.
        let reused = Peer {
            start: start_time(me).map(|s| s + 1),
            ..peer
        };
        assert_eq!(reused.rustc(child, daemon), None, "a reused pid's child");
        assert_eq!(reused.rustc(me, daemon), None, "a reused pid");
        assert_eq!(
            reused.cargo(parent as u32, None),
            0,
            "a reused pid's parent"
        );
        let gone = Peer {
            start: None,
            ..peer
        };
        assert_eq!(gone.rustc(child, daemon), None, "gone at accept");
        assert_eq!(gone.cargo(parent as u32, None), 0, "gone at accept");
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(peer.rustc(child, daemon), None, "no start time: gone");
    }

    /// A spinning shell's CPU rises; stopped, it is seen stopped and its CPU is flat.
    /// A child's CPU counts for its parent (rustc's linker).
    #[test]
    fn sample_tree_sees_stop_and_cpu() {
        let mut c = std::process::Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
            .unwrap();
        let pid = c.id() as crate::sys::Pid;
        let before = std::time::Instant::now();
        let a = sample_tree(pid).expect("a live process");
        std::thread::sleep(Duration::from_millis(200));
        let b = sample_tree(pid).unwrap();
        let wall = before.elapsed();
        assert!(!a.stopped && !b.stopped, "{a:?} {b:?}");
        assert!(b.cpu_ns > a.cpu_ns, "{a:?} -> {b:?}");
        // One single-threaded process can't use more CPU than the wall time between the
        // samples (two clock ticks of slack where CPU time is counted in ticks): a wrong
        // timebase (Mach ticks read as ns, about 41x on Apple silicon) can't pass.
        let wall_ns = u64::try_from(wall.as_nanos()).unwrap_or(u64::MAX);
        assert!(
            b.cpu_ns - a.cpu_ns <= wall_ns + 20_000_000,
            "{} ns of CPU in {wall:?}",
            b.cpu_ns - a.cpu_ns
        );
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        std::thread::sleep(Duration::from_millis(100));
        let s1 = sample_tree(pid).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let s2 = sample_tree(pid).unwrap();
        assert!(s1.stopped && s2.stopped, "{s1:?} {s2:?}");
        // Flat: the kernel charges a stopped process a few µs at most.
        assert!(
            s2.cpu_ns.abs_diff(s1.cpu_ns) < CPU_MOVED,
            "flat while stopped: {s1:?} {s2:?}"
        );
        c.kill().unwrap();
        c.wait().unwrap();
        assert_eq!(sample_tree(pid), None, "gone");

        // A parent waiting on a spinning child: the child's CPU is the parent's.
        let mut p = std::process::Command::new("sh")
            .args(["-c", "sh -c 'while :; do :; done' & wait"])
            .spawn()
            .unwrap();
        let pid = p.id() as crate::sys::Pid;
        // However loaded this machine is, the child gets 20 ms of CPU within a minute, and
        // it is counted beyond what the waiting parent itself used.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let tree = sample_tree(pid).unwrap();
            let (_, own) = sys::state_and_cpu(pid).unwrap();
            if tree.cpu_ns >= own + 20_000_000 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the parent's own {own} ns vs the tree's {tree:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // The spinning child first (else it is reparented and spins on).
        let _ = std::process::Command::new("pkill")
            .args(["-9", "-P", &pid.to_string()])
            .status();
        p.kill().unwrap();
        p.wait().unwrap();
    }

    /// Many trees looked at together show the processes each shows alone; one gone shows none.
    #[test]
    fn many_trees_are_as_each_alone() {
        let trees = |pids: &[crate::sys::Pid]| -> Vec<Vec<u32>> {
            (trees_cpus(pids).iter())
                .map(|t| t.iter().map(|&(pid, _)| pid).collect())
                .collect()
        };
        // A child of its own, which has one too.
        let mut p = std::process::Command::new("sh")
            .args(["-c", "sh -c 'sleep 30 & echo; wait' & wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = p.id() as crate::sys::Pid;
        io::Read::read_exact(p.stdout.as_mut().unwrap(), &mut [0]).unwrap();
        let mut gone = sleeper("0");
        gone.wait().unwrap();
        let mut pids = vec![pid; FEW_TREES + 1];
        pids.push(gone.id() as crate::sys::Pid);
        let many = trees(&pids);
        let alone = trees(&[pid]).remove(0);
        assert_eq!(alone.len(), 3, "{alone:?}");
        assert_eq!(alone[0], p.id());
        assert!(many[..=FEW_TREES].iter().all(|t| *t == alone), "{many:?}");
        assert!(many[FEW_TREES + 1].is_empty());
        for &d in alone.iter().rev() {
            // SAFETY: our own processes, not waited for yet.
            unsafe { libc::kill(d as crate::sys::Pid, libc::SIGKILL) };
        }
        p.wait().unwrap();
    }

    /// A leader blocked with no CPU is reported `NoCpu` after `leader_stall`; one
    /// stopped for `stopped_for` is reported `Stopped`, and moving again once continued; a
    /// busy one never; exits and cancels end the watch.
    #[test]
    fn liveness_reports_stopped_and_no_cpu_leaders() {
        let lv = Liveness::new(
            Duration::from_millis(50),
            Duration::from_millis(300),
            Duration::from_millis(600),
        );
        let (tx, rx) = mpsc::channel::<(crate::sys::Pid, Option<StallCause>)>();
        let tx = Mutex::new(tx);
        lv.on_change(Box::new(move |pid, _, _, cause| {
            tx.lock().unwrap().send((pid, cause)).unwrap();
        }));
        let idle = sleeper("30");
        let mut busy = std::process::Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
            .unwrap();
        let mut idle = idle;
        let (ip, bp) = (idle.id() as crate::sys::Pid, busy.id() as crate::sys::Pid);
        let t0 = Instant::now();
        lv.watch(ip, Weak::new(), [1; 32]);
        let wb = lv.watch(bp, Weak::new(), [2; 32]);
        assert_eq!(lv.watched(), 2);
        let got = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(got, (ip, Some(StallCause::NoCpu)));
        assert!(
            t0.elapsed() >= Duration::from_millis(600),
            "{:?}",
            t0.elapsed()
        );
        // The busy one: nothing, until it is stopped.
        assert!(rx.recv_timeout(Duration::from_millis(700)).is_err());
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGSTOP) }, 0);
        let stopped = Instant::now();
        let got = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!(got, (bp, Some(StallCause::Stopped)));
        // Not before `stopped_for`; no upper bound tied to the sample period: a
        // descheduled liveness thread reports late, not wrongly.
        let took = stopped.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(30),
            "stopped_for, then a sample: {took:?}"
        );
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGCONT) }, 0);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            (bp, None)
        );
        // The idle one exits, and no `Exit` (cancel) follows: reported after `stopped_for`,
        // and its watch ends.
        idle.kill().unwrap();
        idle.wait().unwrap();
        let exited = Instant::now();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            (ip, Some(StallCause::NoExit))
        );
        assert!(exited.elapsed() >= Duration::from_millis(300));
        assert_eq!(lv.watched(), 1);
        lv.cancel(wb);
        assert_eq!(lv.watched(), 0);
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGSTOP) }, 0);
        assert!(
            rx.recv_timeout(Duration::from_millis(800)).is_err(),
            "cancelled: never reported"
        );
        busy.kill().unwrap();
        busy.wait().unwrap();
        // A pid that is gone already is not watched.
        lv.watch(ip, Weak::new(), [3; 32]);
        assert_eq!(lv.watched(), 0);
    }

    /// The stall line, fed by the sampling: a busy leader's flight shows its CPU
    /// time and no stall; stopped, the stall starts when it was first seen stopped and its
    /// demotion is due `stopped_for` later; continued, no stall again. An idle one's stall
    /// shows once its CPU hasn't moved for a quarter of `leader_stall` (at least two
    /// samples), its demotion due `leader_stall` after it last moved.
    #[test]
    fn liveness_feeds_leader_progress_to_its_flight() {
        use crate::daemon::flight::{Flights, Role};
        let (every, stopped_for, stall) = (
            Duration::from_millis(50),
            Duration::from_millis(2000),
            Duration::from_millis(1200),
        );
        let lv = Liveness::new(every, stopped_for, stall);
        let flights = Flights::new();
        let lease = |k: u8| match flights.join([k; 32], crate::key::Roots::default()) {
            Role::Leader(l) => l,
            Role::Follower(_) => panic!("expected a leader"),
        };
        let (busy_lease, idle_lease) = (lease(1), lease(2));
        let (busy_f, idle_f) = (busy_lease.flight().clone(), idle_lease.flight().clone());
        // Killed and reaped however the test ends: the busy loop never ends on its own.
        struct Reaped(std::process::Child);
        impl Drop for Reaped {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let busy = Reaped(
            std::process::Command::new("sh")
                .args(["-c", "while :; do :; done"])
                .spawn()
                .unwrap(),
        );
        let idle = Reaped(sleeper("30"));
        let (bp, ip) = (
            busy.0.id() as crate::sys::Pid,
            idle.0.id() as crate::sys::Pid,
        );
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < Duration::from_secs(30), "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let t0 = Instant::now();
        let wb = lv.watch(bp, Arc::downgrade(&busy_f), [1; 32]);
        let wi = lv.watch(ip, Arc::downgrade(&idle_f), [2; 32]);
        wait("the busy leader's CPU", &|| {
            busy_f.progress().cpu_ns >= 100_000_000
        });
        assert_eq!(busy_f.progress().stalled_since, None);
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGSTOP) }, 0);
        let stopped = Instant::now();
        wait("the stopped leader's stall", &|| {
            busy_f.progress().stalled_since.is_some()
        });
        let p = busy_f.progress();
        let since = p.stalled_since.unwrap();
        assert!(since >= stopped && since <= Instant::now(), "{p:?}");
        assert_eq!(p.demoted_at, Some(since + stopped_for));
        assert!(p.stopped, "{p:?}");
        let (secs, left) = p.stalled_at(since + Duration::from_millis(1500)).unwrap();
        assert_eq!((secs, left), (1, 0), "1.5 s in, 0.5 s left: whole seconds");
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGCONT) }, 0);
        wait("moving again", &|| {
            busy_f.progress().stalled_since.is_none()
        });
        // The idle one: said once its CPU hasn't moved for stall / 4 (300 ms).
        wait("the idle leader's stall", &|| {
            idle_f.progress().stalled_since.is_some()
        });
        let p = idle_f.progress();
        let since = p.stalled_since.unwrap();
        assert!(since >= t0, "{p:?}");
        assert!(Instant::now() >= since + stall / 4, "{p:?}");
        assert_eq!(p.demoted_at, Some(since + stall));
        assert!(!p.stopped, "unmoved CPU, not a stop: {p:?}");
        // Once its rustc exits, the stall no longer grows in notices.
        let mut idle = idle;
        idle.0.kill().unwrap();
        idle.0.wait().unwrap();
        wait("the exited leader's stall cleared", &|| {
            idle_f.progress().stalled_since.is_none()
        });
        assert_eq!(idle_f.progress().demoted_at, None);
        // Nor once its watch ends (its `Exit`) while it was seen stalled.
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(bp, libc::SIGSTOP) }, 0);
        wait("stopped again", &|| {
            busy_f.progress().stalled_since.is_some()
        });
        let cpu = busy_f.progress().cpu_ns;
        lv.cancel(wb);
        let p = busy_f.progress();
        assert_eq!(
            (p.stalled_since, p.demoted_at, p.stopped, p.cpu_ns),
            (None, None, false, cpu),
            "{p:?}"
        );
        lv.cancel(wi);
        drop((busy, idle, busy_lease, idle_lease));
    }

    /// A leader whose rustc exited is reported `NoExit` unless its
    /// `Exit` (the cancel) comes within `stopped_for`.
    #[test]
    fn liveness_reports_exit_without_exit_message() {
        // `stopped_for` far above the 100 ms the on-time `Exit` takes, so a descheduled test
        // thread does not make it late.
        let stopped_for = Duration::from_millis(1500);
        let lv = Liveness::new(
            Duration::from_millis(50),
            stopped_for,
            Duration::from_secs(600),
        );
        let (tx, rx) = mpsc::channel::<(crate::sys::Pid, Option<StallCause>)>();
        let tx = Mutex::new(tx);
        lv.on_change(Box::new(move |pid, _, _, cause| {
            tx.lock().unwrap().send((pid, cause)).unwrap();
        }));
        let mut late = sleeper("30");
        let mut on_time = sleeper("30");
        let (lp, op) = (
            late.id() as crate::sys::Pid,
            on_time.id() as crate::sys::Pid,
        );
        lv.watch(lp, Weak::new(), [1; 32]);
        let w = lv.watch(op, Weak::new(), [2; 32]);
        // Before the kill: the watch counts `stopped_for` from the process's own exit, which a
        // clock started after the reap would put late (a 1.4997 s "early" report under load).
        let exited = Instant::now();
        for c in [&mut late, &mut on_time] {
            c.kill().unwrap();
            c.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(100));
        // Its `Exit` came in time: never reported.
        lv.cancel(w);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(60)).unwrap(),
            (lp, Some(StallCause::NoExit))
        );
        // Not before `stopped_for`; no upper bound tied to the sample period.
        let took = exited.elapsed();
        assert!(
            took >= stopped_for && took < Duration::from_secs(30),
            "stopped_for, then a sample: {took:?}"
        );
        assert_eq!(lv.watched(), 0);
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
    }

    /// A slot's rustc is reported once stopped for `stopped_for`,
    /// and again when it runs; gone, its watch ends without a report.
    #[test]
    fn slot_watch_reports_stopped_and_running() {
        let lv = Liveness::new(
            Duration::from_millis(50),
            Duration::from_millis(300),
            Duration::from_millis(100),
        );
        // Leaders only: slot watches report to their own callback.
        lv.on_change(Box::new(|_, _, _, _| panic!("no leader is watched")));
        let (tx, rx) = mpsc::channel::<bool>();
        let tx = Mutex::new(tx);
        let mut c = sleeper("30");
        let pid = c.id() as crate::sys::Pid;
        let h = lv.handle();
        let start = start_time(pid).unwrap();
        assert!(h.watch_stopped(pid, start + 1, Box::new(|_| ())).is_none());
        h.watch_stopped(
            pid,
            start,
            Box::new(move |s| tx.lock().unwrap().send(s).unwrap()),
        )
        .unwrap();
        // Idle (no CPU) is not stopped.
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err());
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let t = Instant::now();
        assert!(rx.recv_timeout(Duration::from_secs(60)).unwrap());
        assert!(t.elapsed() >= Duration::from_millis(300));
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGCONT) }, 0);
        assert!(!rx.recv_timeout(Duration::from_secs(60)).unwrap());
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        assert!(rx.recv_timeout(Duration::from_secs(60)).unwrap());
        c.kill().unwrap();
        c.wait().unwrap();
        let gone = Instant::now();
        while lv.watched() > 0 {
            assert!(gone.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(lv);
        assert!(h.watch_stopped(pid, start, Box::new(|_| ())).is_none());
    }

    /// A sampling thread that fails to start is tried again by the next watch,
    /// not given up for the daemon's life, and meanwhile says it is unavailable.
    #[test]
    fn liveness_thread_start_is_retried() {
        let lv = Liveness::new(
            Duration::from_millis(50),
            Duration::from_millis(100),
            Duration::from_millis(100),
        );
        lv.fail_spawns(1);
        let (tx, rx) = mpsc::channel::<bool>();
        let tx = Mutex::new(tx);
        let mut c = sleeper("30");
        let pid = c.id() as crate::sys::Pid;
        let h = lv.handle();
        let start = start_time(pid).unwrap();
        assert!(!lv.unavailable(), "nothing tried yet");
        assert!(h.watch_stopped(pid, start, Box::new(|_| ())).is_none());
        assert!(lv.unavailable());
        h.watch_stopped(
            pid,
            start,
            Box::new(move |s| tx.lock().unwrap().send(s).unwrap()),
        )
        .expect("the next watch starts the thread");
        assert!(!lv.unavailable());
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        assert!(rx.recv_timeout(Duration::from_secs(60)).unwrap());
        c.kill().unwrap();
        c.wait().unwrap();
    }

    #[test]
    fn rss_and_start_time_of_live_and_gone_processes() {
        let me = std::process::id() as crate::sys::Pid;
        assert!(
            rss(me).unwrap() > 1 << 20,
            "this test process is over 1 MiB"
        );
        let t = start_time(me).unwrap();
        // macOS: µs since the epoch (Linux: raw ticks since boot).
        #[cfg(target_os = "macos")]
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros() as u64;
            assert!(
                t <= now && now - t < 7 * 24 * 3600 * 1_000_000,
                "{t} vs {now}"
            );
        }
        assert_eq!(start_time(me), Some(t), "stable");
        let mut c = sleeper("0");
        let pid = c.id() as crate::sys::Pid;
        c.wait().unwrap();
        assert_eq!(rss(pid), None);
        assert_eq!(start_time(pid), None);
    }
}
