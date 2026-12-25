//! Single-flight table: one leader compiles; followers replay its output from the start.
//!
//! A flight leaves the table at the moment its outcome is published: a request that
//! finds no flight either finds the stored entry or leads a new one, and none follows a
//! finished flight. One that looked in the store just before the entry was there leads, and is
//! told to look again ([`FlightLease::after_result`]).
//!
//! A leader whose rustc stopped or made no CPU progress is demoted ([`Flights::demote`]): its
//! flight is retired as `Stalled`, and its followers elect a new leader among themselves by
//! joining again.

use crate::Digest;
use crate::daemon::ingest::{FileStamp, Stamp};
use crate::daemon::procwatch::StallCause;
use crate::daemon::slots::Booster;
use crate::depinfo::DepInfo;
use crate::key::Roots;
use crate::remote::proto::NodeId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Success {
        entry_key: Digest,
    },
    /// rustc succeeded but nothing was stored (racy edit, store error): the outputs exist only
    /// in the leader's target dir. `edited`: a source changed since the request came, so the
    /// unit as it is now is another one.
    Unstored {
        edited: bool,
    },
    Failed {
        code: i32,
    },
    Abandoned,
    /// The leader's rustc crashed (exit `code`: neither success nor a compile error, e.g. an
    /// ICE's 101 or a signal's 128 + n) while its wrapper and cargo were still there: nothing
    /// to share. Its followers join again once; one that saw a second crashed flight reruns
    /// rustc itself, so a unit that crashes every time is not compiled one follower at a time.
    ///
    Crashed {
        code: i32,
    },
    /// The leader was demoted: its rustc stopped, or made no CPU progress, for too long
    /// ([`Flights::demote`]). Its followers elect a new leader; its rustc is left alone, and
    /// what it stores if it ever finishes is stored as usual.
    Stalled(StallCause),
    /// Succeeded and stored on peer `node`, not here (a stand-in lease the owner held for a
    /// requester that led the unit, released with `stored: true`).
    Held {
        node: NodeId,
    },
}

/// Run once with a flight's outcome ([`Flight::on_finish`]).
pub type FinishFn = Box<dyn FnOnce(&Outcome) + Send>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Rmeta(PathBuf),
    /// The leader published its view as soon as its rustc wrote the `.d`
    /// ([`Flight::publish_view`]): followers verify against it at once.
    Viewed,
    /// The leader's wrapper reported rustc's exit (code): from here on a leader that makes no
    /// progress for `stall` is stuck.
    LeaderExited(i32),
    Finished(Outcome),
}

/// What a follower waiting on its cursor gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Event(Event),
    /// The leader's rustc exited (code) and its handler has made no progress for `stall`
    /// since (stuck, e.g. on a hung volume).
    Stuck(i32),
    /// A wake found `give_up()` true.
    GaveUp,
}

/// What a follower verifies itself against: the leader's manifest (absolute, target dir
/// normalized), the full key the leader computed from it with its own view, the root of the
/// store its entry goes to, and a floor for the leader's compile start (taken just before it
/// was told to run rustc): inputs changed at or after it may not be what rustc read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaderView {
    pub manifest: DepInfo,
    pub key: Digest,
    pub store_root: PathBuf,
    pub started: Stamp,
}

#[derive(Default)]
struct Inner {
    events: Vec<Event>,
    rmeta: Option<PathBuf>,
    /// The std sources of the toolchain that wrote it.
    srcs: Option<crate::key::Srcs>,
    outcome: Option<Outcome>,
    view: Option<LeaderView>,
    /// The leader's rustc exited (code) and when its handler last made progress since.
    exited: Option<(i32, Instant)>,
    /// Stamps of the leader's outputs taken when rustc exited.
    outputs: Option<Vec<(PathBuf, FileStamp)>>,
    /// The leader's compile on this machine's terms, ms ([`Flight::set_leader_compile`]).
    compile_ms: u64,
    /// Run once with the outcome, right after it is published.
    on_finish: Vec<FinishFn>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("events", &self.events.len())
            .field("outcome", &self.outcome)
            .field("on_finish", &self.on_finish.len())
            .finish()
    }
}

#[derive(Debug)]
pub struct Flight {
    inner: Mutex<Inner>,
    cv: Condvar,
    followers: AtomicUsize,
    /// Raises the leader's queued ticket once a follower waits on it.
    booster: Mutex<Option<Booster>>,
    /// A follower is of the folder that goes first ([`Flight::prefer`]).
    preferred: AtomicBool,
    /// The leader's target dir and checkout.
    leader_roots: Roots,
    /// Its leader was re-elected from the followers of a demoted or abandoned flight: its
    /// ticket is raised at once, follower or not.
    reelected: AtomicBool,
    /// The digest of this flight's rmeta, recorded when a follower first restored it.
    committed_rmeta: Mutex<Option<Digest>>,
    /// What leader liveness last saw of the leader's rustc: followers' notices
    /// read it.
    progress: Mutex<LeaderProgress>,
    /// The peer the leader's compile runs on, while it does: followers' notices name
    /// it.
    leader_peer: Mutex<Option<String>>,
    /// It stands in for a peer's compile ([`Flight::set_stand_in`]).
    stand_in: AtomicBool,
    /// How long its leaders have been queued for a slot: what its followers' `queue_timeout`
    /// budget is charged.
    queued: Mutex<QueueClock>,
    /// Its key, and the table's re-elections of keys: whether a no-CPU stall of its leader
    /// would be demoted ([`Flight::no_cpu_stall_kept`]).
    key: Digest,
    reelections: Arc<Reelections>,
}

impl Flight {
    fn new(leader_roots: Roots, key: Digest, reelections: Arc<Reelections>) -> Flight {
        Flight {
            inner: Mutex::new(Inner::default()),
            cv: Condvar::new(),
            followers: AtomicUsize::new(0),
            booster: Mutex::new(None),
            preferred: AtomicBool::new(false),
            leader_roots,
            reelected: AtomicBool::new(false),
            committed_rmeta: Mutex::new(None),
            progress: Mutex::new(LeaderProgress::default()),
            leader_peer: Mutex::new(None),
            stand_in: AtomicBool::new(false),
            queued: Mutex::new(QueueClock::default()),
            key,
            reelections,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, e: Event) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.events.push(e);
            drop(g);
            self.cv.notify_all();
        }
    }

    pub fn push_stdout(&self, b: Vec<u8>) {
        self.push(Event::Stdout(b));
    }

    pub fn push_stderr(&self, line: Vec<u8>) {
        self.push(Event::Stderr(line));
    }

    /// The leader's rmeta is at `path`, written by a toolchain with `srcs`.
    pub fn set_rmeta(&self, path: PathBuf, srcs: crate::key::Srcs) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.srcs = Some(srcs);
            g.rmeta = Some(path.clone());
            g.events.push(Event::Rmeta(path));
            drop(g);
            self.cv.notify_all();
        }
    }

    /// Record the final outcome. Only the first call has effect: it returns the callbacks
    /// to run with it ([`Published::run`], once the table's lock is released). Called by the
    /// lease or [`Flights::demote`], which retire the flight at the same time.
    fn finish(&self, o: Outcome) -> Option<Published> {
        let mut g = self.lock();
        if g.outcome.is_some() {
            return None;
        }
        g.outcome = Some(o.clone());
        g.events.push(Event::Finished(o.clone()));
        let callbacks = std::mem::take(&mut g.on_finish);
        drop(g);
        self.cv.notify_all();
        Some(Published {
            outcome: o,
            callbacks,
        })
    }

    /// Run `f` once with the outcome, right after it is published (outside the table's lock),
    /// or at once if the flight has finished already. It runs on the thread that
    /// finishes the flight: it must not block.
    pub fn on_finish(&self, f: FinishFn) {
        let mut g = self.lock();
        match g.outcome.clone() {
            Some(o) => {
                drop(g);
                f(&o);
            }
            None => g.on_finish.push(f),
        }
    }

    /// Cursor that replays every event from the beginning.
    pub fn subscribe(self: &Arc<Self>) -> FlightCursor {
        FlightCursor {
            flight: self.clone(),
            pos: 0,
        }
    }

    /// Publish the leader's view. Set before `set_rmeta`/`finish` so followers see it with the
    /// event. Ignored once the flight has finished.
    pub fn set_leader_view(&self, v: LeaderView) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.view = Some(v);
        }
    }

    /// Publish the leader's view once its rustc wrote the `.d`, before the rmeta, and tell the
    /// followers ([`Event::Viewed`]). Ignored once the flight has finished.
    pub fn publish_view(&self, v: LeaderView) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.view = Some(v);
            g.events.push(Event::Viewed);
            drop(g);
            self.cv.notify_all();
        }
    }

    /// Whether the leader's view is published.
    pub fn has_leader_view(&self) -> bool {
        self.lock().view.is_some()
    }

    /// The leader's wrapper reported rustc's exit: from here on only the daemon (stamping the
    /// outputs, ingest, store) stands between followers and the outcome. Marked before any
    /// filesystem work, so a leader hung in it is seen as stuck by [`FlightCursor::wait`].
    pub fn leader_exited(&self, code: i32) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.exited = Some((code, Instant::now()));
            g.events.push(Event::LeaderExited(code));
            drop(g);
            self.cv.notify_all();
        }
    }

    /// Record the stamps of the leader's outputs taken right after rustc exited: a follower
    /// copying them later must find them unchanged. Until then there is nothing to copy.
    /// Counts as progress.
    pub fn set_leader_outputs(&self, outputs: Vec<(PathBuf, FileStamp)>) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.outputs = Some(outputs);
            if let Some((_, t)) = g.exited.as_mut() {
                *t = Instant::now();
            }
        }
    }

    /// The leader's wrapper reported rustc's exit ([`Flight::leader_exited`]): its rustc is no
    /// longer watched, and a stall sampled before says nothing now.
    pub fn leader_has_exited(&self) -> bool {
        self.lock().exited.is_some()
    }

    /// Record the leader's compile, on this machine's terms (a compile on a peer at its time
    /// here): what a follower given its outputs saved.
    pub fn set_leader_compile(&self, compile: Duration) {
        let mut g = self.lock();
        if g.outcome.is_none() {
            g.compile_ms = u64::try_from(compile.as_millis()).unwrap_or(u64::MAX);
        }
    }

    /// The leader's compile recorded by [`Flight::set_leader_compile`], ms (0: none).
    pub fn leader_compile_ms(&self) -> u64 {
        self.lock().compile_ms
    }

    /// The leader's output stamps recorded by [`Flight::set_leader_outputs`].
    pub fn leader_outputs(&self) -> Option<Vec<(PathBuf, FileStamp)>> {
        self.lock().outputs.clone()
    }

    /// The leader's handler is still getting somewhere after rustc exited.
    pub fn leader_progress(&self) {
        let mut g = self.lock();
        if let Some((_, t)) = g.exited.as_mut() {
            *t = Instant::now();
        }
    }

    /// The leader's ticket (queued for a slot) is raised by this; if a follower already waits,
    /// or the leader was re-elected, at once.
    pub fn set_booster(&self, b: Booster) {
        let mut g = self.booster.lock().unwrap_or_else(|e| e.into_inner());
        if self.followers.load(Ordering::SeqCst) > 0 || self.reelected.load(Ordering::SeqCst) {
            b.boost();
        }
        if self.preferred.load(Ordering::SeqCst) {
            b.prefer();
        }
        *g = Some(b);
    }

    /// A follower whose build goes first waits for this one: so does its leader's ticket, now
    /// or once it queues.
    pub fn prefer(&self) {
        let g = self.booster.lock().unwrap_or_else(|e| e.into_inner());
        self.preferred.store(true, Ordering::SeqCst);
        if let Some(b) = &*g {
            b.prefer();
        }
    }

    /// This flight's leader is a follower re-elected after its leader was demoted or went
    /// away: it waited already, so its ticket is raised before it waits again.
    pub fn reelected(&self) {
        self.reelected.store(true, Ordering::SeqCst);
        self.boost();
    }

    /// Whether its leader was re-elected ([`Flight::reelected`]).
    pub fn is_reelected(&self) -> bool {
        self.reelected.load(Ordering::SeqCst)
    }

    /// The digest of the rmeta a follower already restored from this flight (recorded by
    /// [`Flight::commit_rmeta`]). Followers use what `commit_rmeta`
    /// returns, so only tests read it.
    pub fn committed_rmeta(&self) -> Option<Digest> {
        *self
            .committed_rmeta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// The digest of this flight's rmeta at `path` (its [`Event::Rmeta`]), hashed by the first
    /// follower that commits to it and recorded for the rest. `None` if it can't be read.
    pub fn commit_rmeta(&self, path: &Path) -> Option<Digest> {
        let mut g = self
            .committed_rmeta
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            *g = std::fs::read(path)
                .ok()
                .map(|b| crate::hashcache::hash_bytes(&b));
        }
        *g
    }

    /// A follower joined: raise the leader's queued ticket, if any.
    pub fn boost(&self) {
        let g = self.booster.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = &*g {
            b.boost();
        }
    }

    /// Wake every cursor waiting on this flight to re-check its `give_up`.
    pub fn wake(&self) {
        // Under the lock: a cursor checks `give_up` and starts waiting atomically.
        let _g = self.lock();
        self.cv.notify_all();
    }

    pub fn leader_view(&self) -> Option<LeaderView> {
        self.lock().view.clone()
    }

    /// The std sources of the toolchain that wrote the leader's rmeta.
    pub fn srcs(&self) -> Option<crate::key::Srcs> {
        self.lock().srcs
    }

    pub fn rmeta(&self) -> Option<PathBuf> {
        self.lock().rmeta.clone()
    }

    pub fn outcome(&self) -> Option<Outcome> {
        self.lock().outcome.clone()
    }

    pub fn leader_roots(&self) -> &Roots {
        &self.leader_roots
    }

    /// The leader's compile runs on peer `host` (`Some`), or here again (`None`).
    pub fn set_leader_peer(&self, host: Option<&str>) {
        let host = host.map(str::to_string);
        let old = std::mem::replace(
            &mut *self.leader_peer.lock().unwrap_or_else(|e| e.into_inner()),
            host,
        );
        drop(old);
    }

    /// This flight stands in for a peer's compile of a unit this machine owns: its
    /// leader runs on that peer, `host` if its name is known here yet. Followers' notices then
    /// never say the compile runs on this machine.
    pub fn set_stand_in(&self, host: Option<&str>) {
        self.stand_in.store(true, Ordering::SeqCst);
        self.set_leader_peer(host);
    }

    /// Whether it stands in for a peer's compile ([`Flight::set_stand_in`]).
    pub fn is_stand_in(&self) -> bool {
        self.stand_in.load(Ordering::SeqCst)
    }

    /// The peer the leader's compile runs on, if it does. Its lock is only ever held to move
    /// a value in or clone it out (`set_leader_peer` builds the value first), so the timer
    /// thread waits at most that long, and never reads `None` for a peer that is set.
    pub fn leader_peer(&self) -> Option<String> {
        self.leader_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Its leader is queued for a slot (`true`), or no longer. Its followers'
    /// cursors are woken to look again (a borrowed one doesn't wait behind a queued leader).
    pub fn leader_queued(&self, queued: bool) {
        let mut c = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        match (queued, c.since) {
            (true, None) => c.since = Some(Instant::now()),
            (false, Some(t)) => {
                c.total += t.elapsed();
                c.since = None;
            }
            _ => return,
        }
        drop(c);
        self.wake();
    }

    /// Whether its leader waits for a slot now.
    pub fn leader_is_queued(&self) -> bool {
        self.queued
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since
            .is_some()
    }

    /// How long its leaders have been queued for a slot so far.
    pub fn leader_queued_for(&self) -> Duration {
        let c = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        c.total + c.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Leader liveness sampled the leader's rustc.
    pub fn set_progress(&self, p: LeaderProgress) {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = p;
    }

    /// What liveness last saw of the leader's rustc (the lock is only ever held for a copy).
    /// A remote leader's rustc isn't sampled here: its CPU stays 0.
    pub fn progress(&self) -> LeaderProgress {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a no-CPU stall of its leader would leave it leading, not demoted: its key was
    /// re-elected [`REELECT_MAX`] times after one within [`REELECT_WINDOW`], as
    /// [`Flights::demote`] decides. Followers' notices then promise no take-over.
    pub fn no_cpu_stall_kept(&self) -> bool {
        self.reelections.capped(&self.key)
    }
}

/// A published outcome and the callbacks that wait for it ([`Flight::on_finish`]).
#[must_use]
struct Published {
    outcome: Outcome,
    callbacks: Vec<FinishFn>,
}

impl Published {
    /// Run the callbacks (each once; one that panics is logged, the rest still run).
    fn run(self) {
        for f in self.callbacks {
            let o = &self.outcome;
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(o))).is_err() {
                tracing::error!("a flight's on_finish callback panicked");
            }
        }
    }
}

/// A flight's time queued for a slot ([`Flight::leader_queued_for`]).
#[derive(Clone, Copy, Debug, Default)]
struct QueueClock {
    /// Ended stretches.
    total: Duration,
    /// The stretch going on, since then.
    since: Option<Instant>,
}

/// A flight leader's rustc as leader liveness last sampled it: what followers'
/// notices say about the leader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaderProgress {
    /// The CPU time of its rustc and that rustc's children (the linker) so far, in ns.
    pub cpu_ns: u64,
    /// Since when it has made no progress, once that is worth saying: seen stopped, or its
    /// CPU time unmoved for a quarter of `leader_stall` (see [`crate::daemon::procwatch`]).
    /// `None` while it moves.
    pub stalled_since: Option<Instant>,
    /// When it is demoted unless it moves (or runs again) first; with `stalled_since`.
    pub demoted_at: Option<Instant>,
    /// The stall is a stop (always demoted), not unmoved CPU (which may not be: see
    /// [`Flight::no_cpu_stall_kept`]).
    pub stopped: bool,
}

impl LeaderProgress {
    /// Its CPU seconds so far.
    pub fn cpu_secs(&self) -> u32 {
        u32::try_from(self.cpu_ns / 1_000_000_000).unwrap_or(u32::MAX)
    }

    /// At `now`: for how long it has made no progress, and in how long it is demoted (both
    /// whole seconds), once its stall is worth saying.
    pub fn stalled_at(&self, now: Instant) -> Option<(u32, u32)> {
        let secs = |d: Duration| u32::try_from(d.as_secs()).unwrap_or(u32::MAX);
        let since = self.stalled_since?;
        let left = self
            .demoted_at
            .map_or(Duration::ZERO, |t| t.saturating_duration_since(now));
        Some((secs(now.saturating_duration_since(since)), secs(left)))
    }
}

#[derive(Debug)]
pub struct FlightCursor {
    flight: Arc<Flight>,
    pos: usize,
}

/// The event at `*pos`, moving past it (but staying on `Finished`).
fn take(pos: &mut usize, g: &Inner) -> Option<Event> {
    let e = g.events.get(*pos)?.clone();
    if !matches!(e, Event::Finished(_)) {
        *pos += 1;
    }
    Some(e)
}

impl FlightCursor {
    /// Block until the next event, the leader is stuck after its rustc exited (no progress
    /// for `stall`), or a [`Flight::wake`] finds `give_up()` true. No poll interval: before
    /// rustc exits it waits for events alone, after that until the stall deadline. Like
    /// [`FlightCursor::next`], keeps returning `Finished` once reached.
    pub fn wait(&mut self, stall: Duration, give_up: &dyn Fn() -> bool) -> Next {
        let mut g = self.flight.lock();
        loop {
            if let Some(e) = take(&mut self.pos, &g) {
                return Next::Event(e);
            }
            if give_up() {
                return Next::GaveUp;
            }
            g = match g.exited {
                Some((code, t)) => {
                    let left = (t + stall).saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Next::Stuck(code);
                    }
                    let cv = &self.flight.cv;
                    cv.wait_timeout(g, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.flight.cv.wait(g).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }

    /// Block until the next event is available. After `Finished`, keeps returning it.
    #[allow(clippy::should_implement_trait)] // blocking and never-ending: not an Iterator
    pub fn next(&mut self) -> Event {
        let mut g = self.flight.lock();
        loop {
            if let Some(e) = take(&mut self.pos, &g) {
                return e;
            }
            g = self.flight.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

type Map = Mutex<HashMap<Digest, Arc<Flight>>>;

/// The keys whose flight ended with a stored result, and when, for [`RESULT_RECENT`].
type Stored = Mutex<HashMap<Digest, Instant>>;

/// A leader whose key's last flight stored its result within this looks in the store again
/// ([`FlightLease::after_result`]): longer than a request takes from its look to its join.
const RESULT_RECENT: Duration = Duration::from_secs(30);

/// Re-elections of one key after a no-CPU demotion within [`REELECT_WINDOW`] after which a
/// leader making no CPU progress is no longer demoted: a unit whose
/// every compile hangs the same way (as with plain cargo) isn't compiled over and over; its
/// followers keep following the current leader. Killed, stopped and `NoExit` leaders are
/// faults of one process: they always lead to a re-election, and don't count.
pub const REELECT_MAX: usize = 2;
pub const REELECT_WINDOW: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub struct Flights {
    map: Arc<Map>,
    stored: Arc<Stored>,
    /// Shared with every flight (it says whether its no-CPU stall would be demoted).
    reelected: Arc<Reelections>,
}

impl Default for Flights {
    fn default() -> Self {
        Flights {
            map: Arc::default(),
            stored: Arc::default(),
            reelected: Arc::new(Reelections::new(REELECT_WINDOW)),
        }
    }
}

/// When each key's recent re-elections after a no-CPU demotion were (within `window`).
#[derive(Debug)]
struct Reelections {
    at: Mutex<HashMap<Digest, Vec<Instant>>>,
    window: Duration,
}

impl Reelections {
    fn new(window: Duration) -> Reelections {
        Reelections {
            at: Mutex::default(),
            window,
        }
    }

    /// `key` was re-elected after a no-CPU demotion now.
    fn record(&self, key: &Digest) {
        let mut r = self.at.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let window = self.window;
        r.retain(|_, ts| {
            ts.retain(|t| now.duration_since(*t) < window);
            !ts.is_empty()
        });
        r.entry(*key).or_default().push(now);
    }

    /// Whether `key` was re-elected [`REELECT_MAX`] times within the window: a no-CPU stall
    /// of its leader is no longer demoted.
    fn capped(&self, key: &Digest) -> bool {
        let r = self.at.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let recent = r.get(key).map_or(0, |ts| {
            ts.iter()
                .filter(|t| now.duration_since(**t) < self.window)
                .count()
        });
        recent >= REELECT_MAX
    }
}

/// What [`Flights::demote`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Demotion {
    /// Retired, with `Stalled` published: its followers join again.
    Demoted,
    /// The flight had finished already.
    Finished,
    /// Left running (a no-CPU stall only): its key was re-elected [`REELECT_MAX`] times after a
    /// no-CPU demotion within [`REELECT_WINDOW`].
    Capped,
}

/// Held by the leader. [`FlightLease::finish`] retires the flight and publishes its outcome
/// atomically; dropped unfinished, it does the same with `Abandoned`.
#[derive(Debug)]
pub struct FlightLease {
    map: Arc<Map>,
    stored: Arc<Stored>,
    key: Digest,
    flight: Arc<Flight>,
    retired: bool,
    after_result: bool,
}

#[derive(Debug)]
pub enum Role {
    Leader(FlightLease),
    Follower(Arc<Flight>),
}

impl Flights {
    pub fn new() -> Self {
        Self::default()
    }

    /// Flights whose re-elections count within `window` (tests).
    #[cfg(test)]
    fn with_window(window: Duration) -> Self {
        Flights {
            map: Arc::default(),
            stored: Arc::default(),
            reelected: Arc::new(Reelections::new(window)),
        }
    }

    /// A follower of `key` was elected its new leader `after` its flight was
    /// abandoned (`None`) or demoted: counted toward [`REELECT_MAX`] only after a no-CPU
    /// demotion.
    pub fn reelected(&self, key: &Digest, after: Option<StallCause>) {
        if after == Some(StallCause::NoCpu) {
            self.reelected.record(key);
        }
    }

    pub fn join(&self, key: Digest, leader_roots: Roots) -> Role {
        self.join_but(key, leader_roots, None)
    }

    /// [`Flights::join`], never following `left`, a flight that compiles other sources (of
    /// before an edit): a new flight takes its place in the table. Its leader and its other followers are
    /// left alone.
    pub fn join_but(&self, key: Digest, leader_roots: Roots, left: Option<&Arc<Flight>>) -> Role {
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let is_left = |f: &Arc<Flight>| left.is_some_and(|l| Arc::ptr_eq(l, f));
        if let Some(f) = m.get(&key).filter(|f| !is_left(f)) {
            f.followers.fetch_add(1, Ordering::SeqCst);
            let f = f.clone();
            drop(m);
            f.boost();
            return Role::Follower(f);
        }
        let f = Arc::new(Flight::new(leader_roots, key, self.reelected.clone()));
        m.insert(key, f.clone());
        let after_result = (self.stored.lock().unwrap_or_else(|e| e.into_inner()))
            .get(&key)
            .is_some_and(|at| at.elapsed() < RESULT_RECENT);
        Role::Leader(FlightLease {
            map: self.map.clone(),
            stored: self.stored.clone(),
            key,
            flight: f,
            retired: false,
            after_result,
        })
    }

    /// Demote `flight`, the flight of `key`, whose leader stalled: retire it if it is still
    /// the one in the table, and publish `Stalled(why)`, under the table's lock as
    /// [`FlightLease::finish`] does. Its leader is left alone: its later `finish` publishes
    /// nothing, while its ingest still stores the entry. A no-CPU stall is not demoted once
    /// `key` was re-elected [`REELECT_MAX`] times after one within [`REELECT_WINDOW`]; other
    /// stalls always are.
    pub fn demote(&self, key: &Digest, flight: &Arc<Flight>, why: StallCause) -> Demotion {
        if why == StallCause::NoCpu && self.reelected.capped(key) {
            return if flight.outcome().is_some() {
                Demotion::Finished
            } else {
                Demotion::Capped
            };
        }
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(key).is_some_and(|f| Arc::ptr_eq(f, flight)) {
            m.remove(key);
        }
        let published = flight.finish(Outcome::Stalled(why));
        drop(m);
        match published {
            Some(p) => {
                p.run();
                Demotion::Demoted
            }
            None => Demotion::Finished,
        }
    }

    /// In-flight keys with their follower counts.
    pub fn list(&self) -> Vec<(Digest, usize)> {
        let m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        m.iter()
            .map(|(k, f)| (*k, f.followers.load(Ordering::SeqCst)))
            .collect()
    }
}

impl FlightLease {
    /// Retire the flight and publish `o`: under the table's lock, so a request either
    /// finds the flight unfinished or does not find it.
    pub fn finish(mut self, o: Outcome) {
        self.retire(o);
    }

    pub fn flight(&self) -> &Arc<Flight> {
        &self.flight
    }

    /// The key's last flight stored a result a moment ago: this request may have looked in the
    /// store just before.
    pub fn after_result(&self) -> bool {
        self.after_result
    }

    /// The key this flight is in the table under.
    pub fn key(&self) -> &Digest {
        &self.key
    }

    fn retire(&mut self, o: Outcome) {
        if std::mem::replace(&mut self.retired, true) {
            return;
        }
        let mut m = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(&self.key)
            .is_some_and(|f| Arc::ptr_eq(f, &self.flight))
        {
            m.remove(&self.key);
            if matches!(o, Outcome::Success { .. }) {
                let mut s = self.stored.lock().unwrap_or_else(|e| e.into_inner());
                if s.len() >= 1024 {
                    s.retain(|_, at| at.elapsed() < RESULT_RECENT);
                }
                s.insert(self.key, Instant::now());
            }
        }
        let published = self.flight.finish(o);
        drop(m);
        if let Some(p) = published {
            p.run();
        }
    }
}

impl Drop for FlightLease {
    fn drop(&mut self) {
        self.retire(Outcome::Abandoned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::slots::{Admission, Kind};

    fn key(b: u8) -> Digest {
        [b; 32]
    }

    fn lead(flights: &Flights, k: Digest) -> FlightLease {
        match flights.join(k, Roots::default()) {
            Role::Leader(l) => l,
            Role::Follower(_) => panic!("expected leader"),
        }
    }

    /// The remote leader's peer is read even while another thread holds its lock (the setter's
    /// moment): a follower's notice never names this machine for a leader on a peer.
    #[test]
    fn leader_peer_read_waits_out_the_setter() {
        let flights = Flights::new();
        let lease = lead(&flights, key(9));
        let flight = lease.flight().clone();
        flight.set_leader_peer(Some("build-box.local"));
        let (held, rx) = std::sync::mpsc::channel();
        let holder = {
            let f = flight.clone();
            std::thread::spawn(move || {
                let g = f.leader_peer.lock().unwrap();
                held.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(100));
                drop(g);
            })
        };
        rx.recv().unwrap();
        assert_eq!(flight.leader_peer().as_deref(), Some("build-box.local"));
        holder.join().unwrap();
    }

    #[test]
    fn follower_replays_from_start_and_sees_finish() {
        let flights = Flights::new();
        let lease = lead(&flights, key(1));
        let flight = lease.flight().clone();
        flight.push_stdout(b"out1".to_vec());
        flight.push_stderr(b"err1\n".to_vec());
        let Role::Follower(f2) = flights.join(key(1), Roots::default()) else {
            panic!("expected follower")
        };
        assert_eq!(flights.list(), vec![(key(1), 1)]);
        let mut cur = f2.subscribe();
        flight.set_rmeta(PathBuf::from("/x/a.rmeta"), [false; 2]);
        let t = std::thread::spawn(move || {
            let mut evs = vec![];
            loop {
                let e = cur.next();
                let done = matches!(e, Event::Finished(_));
                evs.push(e);
                if done {
                    return evs;
                }
            }
        });
        flight.leader_exited(0);
        lease.finish(Outcome::Success { entry_key: key(9) });
        let evs = t.join().unwrap();
        assert_eq!(
            evs,
            vec![
                Event::Stdout(b"out1".to_vec()),
                Event::Stderr(b"err1\n".to_vec()),
                Event::Rmeta(PathBuf::from("/x/a.rmeta")),
                Event::LeaderExited(0),
                Event::Finished(Outcome::Success { entry_key: key(9) }),
            ]
        );
        assert!(flights.list().is_empty());
        // late subscriber still replays everything
        let mut late = f2.subscribe();
        assert_eq!(late.next(), Event::Stdout(b"out1".to_vec()));
    }

    /// Finishing retires the flight in the same step: the next request leads.
    #[test]
    fn finish_retires_and_publishes_together() {
        let flights = Flights::new();
        let lease = lead(&flights, key(4));
        let flight = lease.flight().clone();
        lease.finish(Outcome::Unstored { edited: false });
        assert!(flights.list().is_empty());
        assert_eq!(flight.outcome(), Some(Outcome::Unstored { edited: false }));
        let next = lead(&flights, key(4));
        // The old flight's (already finished) state is not the new one's.
        assert_eq!(next.flight().outcome(), None);
    }

    /// No poll interval: a cursor waits for events, then (once rustc exited) for the stall
    /// deadline, which progress pushes back; a wake makes it check `give_up`.
    #[test]
    fn cursor_waits_for_events_stall_or_give_up() {
        let flights = Flights::new();
        let lease = lead(&flights, key(3));
        let flight = lease.flight().clone();
        let mut cur = flight.subscribe();
        let stall = Duration::from_millis(30);
        let quit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (f2, q2) = (flight.clone(), quit.clone());
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            q2.store(true, Ordering::SeqCst);
            f2.wake();
        });
        // Running rustc: no stall clock, only the wake ends the wait.
        assert_eq!(
            cur.wait(stall, &|| quit.load(Ordering::SeqCst)),
            Next::GaveUp
        );
        waker.join().unwrap();
        // Marked exited before its outputs are stamped (stamping may hang on a sick volume):
        // a leader stuck there is already seen as stuck, and offers nothing to copy.
        let exited = Instant::now();
        flight.leader_exited(0);
        assert_eq!(flight.leader_outputs(), None);
        assert_eq!(
            cur.wait(stall, &|| false),
            Next::Event(Event::LeaderExited(0))
        );
        assert_eq!(cur.wait(stall, &|| false), Next::Stuck(0));
        assert!(exited.elapsed() >= stall, "{:?}", exited.elapsed());
        // Recording the stamps is progress.
        flight.set_leader_outputs(Vec::new());
        assert_eq!(flight.leader_outputs(), Some(Vec::new()));
        flight.leader_progress();
        lease.finish(Outcome::Abandoned);
        assert_eq!(
            cur.wait(stall, &|| true),
            Next::Event(Event::Finished(Outcome::Abandoned)),
            "a finished flight is finished, not stuck"
        );
    }

    #[test]
    fn dropped_lease_abandons_flight() {
        let flights = Flights::new();
        let lease = lead(&flights, key(2));
        let mut cur = lease.flight().subscribe();
        drop(lease);
        assert_eq!(cur.next(), Event::Finished(Outcome::Abandoned));
        assert!(flights.list().is_empty());
        assert!(matches!(
            flights.join(key(2), Roots::default()),
            Role::Leader(..)
        ));
    }

    /// After `REELECT_MAX` re-elections
    /// of a key that followed no-CPU demotions within the window, a no-CPU leader is no longer
    /// demoted and its followers keep following it. Re-elections after a disconnect, a stop or
    /// a missing `Exit` don't count, and a stopped or `NoExit` leader is always demoted.
    #[test]
    fn reelections_capped_per_key() {
        let flights = Flights::with_window(Duration::from_millis(300));
        // Re-elected after every other cause: never capped.
        for after in [None, Some(StallCause::Stopped), Some(StallCause::NoExit)] {
            flights.reelected(&key(1), after);
        }
        for _ in 0..REELECT_MAX {
            let l = lead(&flights, key(1));
            let f = l.flight().clone();
            assert!(!f.no_cpu_stall_kept(), "not capped yet");
            assert_eq!(
                flights.demote(&key(1), &f, StallCause::NoCpu),
                Demotion::Demoted
            );
            flights.reelected(&key(1), Some(StallCause::NoCpu));
        }
        let l = lead(&flights, key(1));
        let f = l.flight().clone();
        // Its followers' notices know before the stall is reported.
        assert!(f.no_cpu_stall_kept());
        assert_eq!(
            flights.demote(&key(1), &f, StallCause::NoCpu),
            Demotion::Capped
        );
        assert_eq!(f.outcome(), None);
        let Role::Follower(same) = flights.join(key(1), Roots::default()) else {
            panic!("the capped leader's flight stays")
        };
        assert!(Arc::ptr_eq(&same, &f));
        let other = lead(&flights, key(2));
        assert!(!other.flight().no_cpu_stall_kept(), "per key");
        assert_eq!(
            flights.demote(&key(2), other.flight(), StallCause::NoCpu),
            Demotion::Demoted
        );
        // Stopped, or exited without its `Exit`: demoted whatever the count.
        assert_eq!(
            flights.demote(&key(1), &f, StallCause::Stopped),
            Demotion::Demoted
        );
        drop(l);
        let l = lead(&flights, key(1));
        assert_eq!(
            flights.demote(&key(1), l.flight(), StallCause::NoExit),
            Demotion::Demoted
        );
        drop(l);
        let l = lead(&flights, key(1));
        let f = l.flight().clone();
        assert_eq!(
            flights.demote(&key(1), &f, StallCause::NoCpu),
            Demotion::Capped
        );
        std::thread::sleep(Duration::from_millis(350));
        assert!(!f.no_cpu_stall_kept(), "the window passed");
        assert_eq!(
            flights.demote(&key(1), &f, StallCause::NoCpu),
            Demotion::Demoted
        );
        drop(l);
    }

    /// A demoted flight is retired and publishes `Stalled` at once; the next join
    /// leads anew, and the old leader's later finish publishes nothing.
    #[test]
    fn demote_retires_and_publishes_stalled() {
        let flights = Flights::new();
        let old = lead(&flights, key(7));
        let flight = old.flight().clone();
        let mut cur = flight.subscribe();
        let Role::Follower(_) = flights.join(key(7), Roots::default()) else {
            panic!("expected follower")
        };
        assert_eq!(
            flights.demote(&key(7), &flight, StallCause::Stopped),
            Demotion::Demoted
        );
        assert_eq!(
            cur.next(),
            Event::Finished(Outcome::Stalled(StallCause::Stopped))
        );
        assert!(flights.list().is_empty());
        assert_eq!(
            flights.demote(&key(7), &flight, StallCause::NoCpu),
            Demotion::Finished,
            "once only"
        );
        let new = lead(&flights, key(7));
        // The stalled leader finishes after all: its flight stays stalled, the new one stays.
        old.finish(Outcome::Success { entry_key: key(8) });
        assert_eq!(
            flight.outcome(),
            Some(Outcome::Stalled(StallCause::Stopped))
        );
        assert_eq!(flights.list(), vec![(key(7), 0)]);
        assert_eq!(new.flight().outcome(), None);
        // A flight no longer in the table is not demoted out of it.
        let other = lead(&flights, key(9)).flight().clone();
        assert_eq!(
            flights.demote(&key(7), &other, StallCause::NoCpu),
            Demotion::Finished
        );
        assert_eq!(flights.list(), vec![(key(7), 0)]);
    }

    /// A callback registered before `finish` runs once, with the outcome, after the
    /// flight left the table (a request it makes finds no flight); one registered after
    /// `finish` runs at once.
    #[test]
    fn on_finish_runs_once_after_publish() {
        let flights = Arc::new(Flights::new());
        let lease = lead(&flights, key(20));
        let flight = lease.flight().clone();
        let seen: Arc<Mutex<Vec<(Outcome, bool)>>> = Arc::default();
        let (s, fl) = (seen.clone(), flights.clone());
        flight.on_finish(Box::new(move |o| {
            // Published and retired already: a join now leads a new flight.
            let left = matches!(fl.join(key(20), Roots::default()), Role::Leader(_));
            s.lock().unwrap().push((o.clone(), left));
        }));
        assert!(seen.lock().unwrap().is_empty(), "not before the outcome");
        let ok = Outcome::Success { entry_key: key(21) };
        lease.finish(ok.clone());
        assert_eq!(*seen.lock().unwrap(), vec![(ok.clone(), true)]);
        // Registered after the outcome: at once, with it.
        let late: Arc<Mutex<Vec<Outcome>>> = Arc::default();
        let l = late.clone();
        flight.on_finish(Box::new(move |o| l.lock().unwrap().push(o.clone())));
        assert_eq!(*late.lock().unwrap(), vec![ok]);
        assert_eq!(seen.lock().unwrap().len(), 1, "once");
        // A demoted flight runs its callbacks with `Stalled`.
        let lease = lead(&flights, key(22));
        let f = lease.flight().clone();
        let stalled: Arc<Mutex<Vec<Outcome>>> = Arc::default();
        let s = stalled.clone();
        f.on_finish(Box::new(move |o| s.lock().unwrap().push(o.clone())));
        flights.demote(&key(22), &f, StallCause::Stopped);
        lease.finish(Outcome::Unstored { edited: false });
        assert_eq!(
            *stalled.lock().unwrap(),
            vec![Outcome::Stalled(StallCause::Stopped)]
        );
    }

    /// A lease dropped without `finish` publishes `Abandoned`, which its callbacks
    /// get.
    #[test]
    fn dropped_lease_runs_on_finish_with_abandoned() {
        let flights = Flights::new();
        let lease = lead(&flights, key(23));
        let seen: Arc<Mutex<Vec<Outcome>>> = Arc::default();
        let s = seen.clone();
        lease
            .flight()
            .on_finish(Box::new(move |o| s.lock().unwrap().push(o.clone())));
        drop(lease);
        assert_eq!(*seen.lock().unwrap(), vec![Outcome::Abandoned]);
    }

    /// The rmeta digest is recorded once, by the first follower that restores it.
    #[test]
    fn committed_rmeta_recorded_once() {
        let td = tempfile::tempdir().unwrap();
        let p = td.path().join("a.rmeta");
        std::fs::write(&p, b"one").unwrap();
        let flights = Flights::new();
        let lease = lead(&flights, key(10));
        let f = lease.flight();
        assert_eq!(f.committed_rmeta(), None);
        let d = f.commit_rmeta(&p);
        assert_eq!(d, Some(crate::hashcache::hash_bytes(b"one")));
        std::fs::write(&p, b"two").unwrap();
        assert_eq!(f.commit_rmeta(&p), d, "recorded");
        assert_eq!(f.committed_rmeta(), d);
        let other = lead(&flights, key(11));
        assert_eq!(other.flight().commit_rmeta(&td.path().join("gone")), None);
    }

    /// A re-elected leader's ticket is raised before it waits, with no follower yet.
    #[test]
    fn reelected_leader_boosted_without_followers() {
        let adm = Admission::new(1, 1, None);
        let held = adm.acquire(Kind::Local);
        let flights = Flights::new();
        let first = adm.ticket(Kind::Local);
        let lease = lead(&flights, key(12));
        lease.flight().reelected();
        let second = adm.ticket(Kind::Local);
        lease.flight().set_booster(second.booster());
        drop(held);
        let admitted = second.wait(&|| false).expect("boosted: ahead of first");
        first.waker().wake();
        assert!(first.wait(&|| true).is_none(), "first not admitted");
        drop(admitted);
    }

    /// A follower's join raises the leader's queued ticket, whether the leader queued before
    /// or after it joined.
    #[test]
    fn follower_join_boosts_the_leaders_ticket() {
        let adm = Admission::new(1, 1, None);
        let held = adm.acquire(Kind::Local);
        let flights = Flights::new();
        let (first, second) = (adm.ticket(Kind::Local), adm.ticket(Kind::Local));
        let lease = lead(&flights, key(5));
        lease.flight().set_booster(second.booster());
        let _f = flights.join(key(5), Roots::default());
        // Queued after its follower joined.
        let late = lead(&flights, key(6));
        let _f = flights.join(key(6), Roots::default());
        let third = adm.ticket(Kind::Local);
        late.flight().set_booster(third.booster());
        drop(held);
        drop(second.wait(&|| false).expect("boosted: ahead of first"));
        // `third` (boosted) went next, ahead of `first`.
        first.waker().wake();
        assert!(first.wait(&|| true).is_none(), "first not admitted");
        assert!(third.wait(&|| false).is_some());
    }
}
