//! A connection's write side with heartbeats ([`Out`]), and a wrapper connection ([`Conn`]).
//!
//! Heartbeats for every connection in the process come from one timer thread ([`Heartbeats`],
//! like a runtime's timer): a min-heap of the next heartbeat due per connection. It holds only
//! weak references and no daemon state, so daemons in one process share nothing through it.
//!
//! Heartbeats flow while the other end waits, whatever the handler's progress. The
//! timer's visit is also the watchdog: a handler that made no progress for `stall` (outside a
//! legitimate wait) gets its frame type's give-up frame ([`Beat::stalled`]) and its stream shut
//! down, so only that request falls back. Neither ever blocks the timer.
//!
//! The timer also sends a blocked request's notices: when one is due by
//! the request's [`Cadence`], the visit sends a [`Notice`] of what the request waits on (its
//! [`WaitFn`], which never blocks) in place of a heartbeat. No thread of its own and no poll:
//! the notice's due time is one more deadline in the same heap.

use crate::notice::{Cadence, Notice, WaitState};
use crate::protocol::{ClientMsg, GiveUpReason, ServerMsg, read_frame, write_frame};
use crate::sys::net::UnixStream;
use crate::sys::net::{POLLERR, POLLHUP, POLLNVAL, POLLOUT, RawSock};
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::fmt;
use std::io::{self, Write};
use std::marker::PhantomData;
#[cfg(all(test, unix))]
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, TryLockError, Weak};
use std::time::{Duration, Instant};

/// A wrapper that stops reading for this long is treated as gone.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Replayed output is sent in frames of about this many bytes (split at line ends).
const REPLAY_CHUNK: usize = 64 * 1024;

/// A frame type written through [`Out`]: it has a heartbeat frame.
pub(crate) trait Beat: serde::Serialize + Send + Sync + 'static {
    fn heartbeat() -> Self;

    /// Sent by the watchdog to a handler stalled for `stall`, before the stream is shut down.
    /// `None`: this frame type has none, and heartbeats just stop for a stalled handler (the
    /// other end's silence timeout acts).
    fn stalled() -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// The frame carrying notice `n`. `None`: this frame type has none.
    fn notice(n: Notice) -> Option<Self>
    where
        Self: Sized,
    {
        let _ = n;
        None
    }
}

impl Beat for ServerMsg {
    fn heartbeat() -> Self {
        ServerMsg::Heartbeat
    }

    fn stalled() -> Option<Self>
    where
        Self: Sized,
    {
        Some(ServerMsg::GiveUp(GiveUpReason::Stalled))
    }

    fn notice(n: Notice) -> Option<Self> {
        Some(ServerMsg::Notice(n))
    }
}

/// What a blocked request waits on now, asked by the heartbeat timer when a notice
/// is due. It must never block (`try_lock` only): `None` when it can't say right now (the last
/// state said is used) or the request is not waiting.
pub(crate) type WaitFn = Arc<dyn Fn() -> Option<WaitState> + Send + Sync>;

/// Run once per notice sent (the daemon's counter).
pub(crate) type SentHook = Arc<dyn Fn() + Send + Sync>;

/// A request's notices: on while the config says so.
struct Notices {
    krate: String,
    first: Duration,
    every: Duration,
    /// From the start of the request's wait: when its notices are due.
    cadence: Option<Cadence>,
    /// The state said last.
    last: Option<WaitState>,
    sent: SentHook,
    /// Its build, which speaks once for all of its units.
    build: Option<Build>,
}

/// The build a request's notices are for: at most one per kind of wait and `every`.
#[derive(Clone)]
struct Build {
    reg: Arc<Registry>,
    cargo_pid: u32,
    /// Its lines reach the user (cargo hides what a build script prints): a request that is
    /// not heard never keeps one that is from speaking.
    heard: bool,
}

/// A build's cargo, a kind of wait ([`WaitState::kind`]), and [`Build::heard`].
type SpokenKey = (u32, &'static str, bool);

/// A build's turn to speak ([`Registry::speak`]): given back when dropped unless `said`.
struct Turn {
    reg: Arc<Registry>,
    key: SpokenKey,
    said: bool,
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.said {
            lock(&self.reg.spoken).remove(&self.key);
        }
    }
}

/// What a due notice comes to.
enum Say {
    /// Nothing can be said yet.
    Unknown,
    /// Its build spoke of this kind of wait already: not before this.
    Later(Instant),
    /// This frame, about this state.
    Now(Vec<u8>, WaitState, Option<Turn>),
}

impl Notices {
    /// When the next notice is due (the request waits).
    fn due_at(&self) -> Option<Instant> {
        Some(self.cadence?.next_due())
    }

    /// When the wait they are about began (`None`: none is on).
    fn since(&self) -> Option<Instant> {
        Some(self.cadence?.since())
    }
}

/// Whose request a connection serves, for `status`'s builds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoardId {
    /// Its cargo (0: none known).
    pub cargo_pid: u32,
    /// Its checkout (else its target dir's parent).
    pub dir: PathBuf,
    pub target_dir: PathBuf,
    pub krate: String,
    /// The platform it compiles for (`None`: this machine's).
    pub target: Option<String>,
    /// The wrapper's pid (0: not known): the farm monitor's CPU share follows its tree.
    pub wrapper_pid: u32,
    /// When the request came (the farm's job list shows its elapsed time).
    pub since: Instant,
    /// Why its unit, waiting here, was not sent to a peer, as placement last said.
    pub kept: Option<Kept>,
}

/// Why a unit waiting here was not sent to a peer: a word or two (`top`'s state column) and
/// the cause with its figures (`status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Kept {
    pub word: &'static str,
    pub detail: String,
}

/// A request on the board: who, and what it waits on since when (`None`: it runs).
pub(crate) type BoardEntry = (BoardId, Option<(WaitFn, Instant)>);

/// A request on the board that ended: who, how (`None`: never said), and when.
#[derive(Clone, Debug)]
pub(crate) struct EndedEntry {
    pub id: BoardId,
    pub end: Option<crate::farm::JobEnd>,
    pub at: Instant,
}

/// Ended requests kept at most (the newest).
const ENDED_KEPT: usize = 512;

/// Run when a connection is found dead (a write failed), outside its locks.
pub(crate) type DeadHook = Arc<dyn Fn() + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The process's heartbeat timer: one thread, and a min-heap of (due, connection).
pub struct Heartbeats {
    queue: Mutex<Queue>,
    cv: Condvar,
    /// Its thread runs, or is being started ([`Heartbeats::ensure_thread`]).
    thread: AtomicBool,
}

#[derive(Default)]
struct Queue {
    heap: BinaryHeap<Reverse<Due>>,
    seq: u64,
    /// Times the timer's thread woke.
    #[cfg(test)]
    wakes: usize,
}

/// A heartbeat due at `at` (ties in arrival order).
struct Due {
    at: Instant,
    seq: u64,
    out: Weak<OutInner>,
}

impl PartialEq for Due {
    fn eq(&self, o: &Self) -> bool {
        (self.at, self.seq) == (o.at, o.seq)
    }
}

impl Eq for Due {}

impl PartialOrd for Due {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl Ord for Due {
    fn cmp(&self, o: &Self) -> Ordering {
        (self.at, self.seq).cmp(&(o.at, o.seq))
    }
}

impl fmt::Debug for Heartbeats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = lock(&self.queue).heap.len();
        f.debug_struct("Heartbeats").field("due", &n).finish()
    }
}

impl Heartbeats {
    fn new() -> Heartbeats {
        Heartbeats {
            queue: Mutex::new(Queue::default()),
            cv: Condvar::new(),
            thread: AtomicBool::new(false),
        }
    }

    /// The process's timer, its thread started on first use (and on any later use, if it
    /// could not be started before).
    pub fn global() -> &'static Heartbeats {
        static GLOBAL: OnceLock<Heartbeats> = OnceLock::new();
        let hb = GLOBAL.get_or_init(Heartbeats::new);
        hb.ensure_thread(|hb| {
            std::thread::Builder::new()
                .name("mmrc-heartbeat".into())
                .spawn(move || hb.run())
                .map(drop)
        });
        hb
    }

    /// Start the timer's thread with `spawn` unless it runs. A failed start (thread
    /// exhaustion) is tried again by the next use, not given up for the life of the process:
    /// meanwhile the other ends may time out and fall back, still correct.
    fn ensure_thread(&'static self, spawn: impl FnOnce(&'static Heartbeats) -> io::Result<()>) {
        if self.thread.load(AtomicOrdering::Acquire)
            || self.thread.swap(true, AtomicOrdering::AcqRel)
        {
            return;
        }
        if let Err(e) = spawn(self) {
            self.thread.store(false, AtomicOrdering::Release);
            crate::log::limited("heartbeat_thread", |n| {
                tracing::error!("heartbeat thread: {e}{}", crate::log::more(n))
            });
        }
    }

    fn push(&self, at: Instant, out: Weak<OutInner>) {
        let mut q = lock(&self.queue);
        q.seq += 1;
        let seq = q.seq;
        // The thread sleeps until the earliest entry: only an earlier one wakes it.
        let first = q.heap.peek().is_none_or(|Reverse(d)| at < d.at);
        q.heap.push(Reverse(Due { at, seq, out }));
        drop(q);
        if first {
            self.cv.notify_one();
        }
    }

    /// Take the entries due at `now`, earliest first: (connection, the entry's due time);
    /// dropped connections are skipped.
    fn due(&self, now: Instant) -> Vec<(Weak<OutInner>, Instant)> {
        let mut q = lock(&self.queue);
        let mut out = Vec::new();
        while q.heap.peek().is_some_and(|Reverse(d)| d.at <= now) {
            let Reverse(d) = q.heap.pop().expect("peeked");
            if d.out.strong_count() > 0 {
                out.push((d.out, d.at));
            }
        }
        out
    }

    /// One pass of the timer at `now`: a visit to every connection due.
    fn tick(&self, now: Instant) {
        for (out, at) in self.due(now) {
            if let Some(out) = out.upgrade() {
                out.visit(now, Some(at));
            }
        }
    }

    fn run(&self) {
        let mut q = lock(&self.queue);
        loop {
            let now = Instant::now();
            q = match q.heap.peek() {
                None => self.cv.wait(q).unwrap_or_else(|p| p.into_inner()),
                Some(Reverse(d)) if d.at > now => {
                    let left = d.at - now;
                    self.cv
                        .wait_timeout(q, left)
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
                Some(_) => {
                    drop(q);
                    self.tick(now);
                    lock(&self.queue)
                }
            };
            #[cfg(test)]
            {
                q.wakes += 1;
            }
        }
    }
}

/// Notice `n` as a frame of type `M`, encoded; `None` if `M` has no notice frame.
fn encode_notice<M: Beat>(n: Notice) -> Option<Vec<u8>> {
    let mut b = Vec::new();
    write_frame(&mut b, &M::notice(n)?).ok()?;
    Some(b)
}

/// Write side of a connection (frames of type `M`), with heartbeats from [`Heartbeats`].
pub(crate) struct Out<M: Beat> {
    inner: Arc<OutInner>,
    frames: PhantomData<fn(&M)>,
}

impl<M: Beat> fmt::Debug for Out<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Out").field("inner", &self.inner).finish()
    }
}

/// What the heartbeat timer holds (weakly) of an [`Out`].
#[derive(Debug)]
pub(crate) struct OutInner {
    /// Serializes writes. The timer only tries it: a write in progress is news enough.
    stream: Mutex<UnixStream>,
    state: Mutex<OutState>,
    interval: Duration,
    /// Without progress for this long (and not in a legitimate wait), heartbeats stop.
    stall: Duration,
    /// The heartbeat frame, encoded.
    beat: Vec<u8>,
    /// The watchdog's give-up frame, encoded ([`Beat::stalled`]).
    stalled: Option<Vec<u8>>,
    /// The stream's descriptor, for a shutdown that never waits for the stream lock.
    fd: RawSock,
    /// A notice as a frame of this connection's type ([`Beat::notice`]), encoded.
    notice_frame: fn(Notice) -> Option<Vec<u8>>,
    timer: &'static Heartbeats,
}

struct OutState {
    /// The other end is waiting for us: keep it alive with heartbeats.
    beating: bool,
    /// The handler is done: no more heartbeats.
    closed: bool,
    /// A write failed: the other end is gone.
    dead: bool,
    last_write: Instant,
    /// The handler is blocked on something that is itself making progress (a slot, a leader).
    waiting: bool,
    last_progress: Instant,
    /// The timer has an entry for this connection, due at `scheduled_at` (an earlier one may
    /// replace it: the later entry is then dropped when it comes up).
    scheduled: bool,
    scheduled_at: Instant,
    on_dead: Option<DeadHook>,
    /// The rest of a heartbeat the timer sent only part of: empty except after a partial
    /// send. Only the holder of the stream lock touches it; whoever writes next sends it first.
    pending: Vec<u8>,
    /// A restart may hand this request back (`GiveUp(Restarting)`): it is queued for a slot,
    /// or follows and has relayed nothing.
    drainable: bool,
    /// Its notices, if on.
    notices: Option<Notices>,
    /// What it waits on, and since when (notices and `status`).
    wait: Option<(WaitFn, Instant)>,
    /// Whose request it is, once known (`status`'s builds).
    board: Option<BoardId>,
    /// Why its unit was not sent to a peer, as placement last said.
    kept: Option<Kept>,
    /// How it ended, as the handler said last.
    end: Option<crate::farm::JobEnd>,
}

impl fmt::Debug for OutState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutState")
            .field("beating", &self.beating)
            .field("closed", &self.closed)
            .field("dead", &self.dead)
            .field("last_write", &self.last_write)
            .field("waiting", &self.waiting)
            .field("last_progress", &self.last_progress)
            .field("scheduled", &self.scheduled)
            .field("pending", &self.pending.len())
            .field("drainable", &self.drainable)
            .field("notices", &self.notices.as_ref().map(|n| &n.last))
            .finish_non_exhaustive()
    }
}

impl OutState {
    /// The handler is getting somewhere, or waits legitimately: else, after `stall`, the
    /// watchdog gives up on it (or, without a give-up frame, heartbeats stop).
    fn alive(&self, stall: Duration) -> bool {
        self.waiting || self.last_progress.elapsed() < stall
    }

    fn progress(&mut self) {
        self.last_progress = Instant::now();
    }

    /// A write failed: the hook to run once the lock is released.
    fn mark_dead(&mut self) -> Option<DeadHook> {
        self.dead = true;
        self.on_dead.clone()
    }
}

impl OutInner {
    fn state(&self) -> MutexGuard<'_, OutState> {
        lock(&self.state)
    }

    /// Make sure the timer comes back at `at` if heartbeats (or the watchdog) are to visit: a
    /// new entry unless one at least as early stands.
    fn schedule(self: &Arc<Self>, g: &mut OutState, at: Instant) {
        let wanted =
            g.beating && (self.stalled.is_some() || g.alive(self.stall)) && !g.closed && !g.dead;
        if wanted && (!g.scheduled || at < g.scheduled_at) {
            g.scheduled = true;
            g.scheduled_at = at;
            self.timer.push(at, Arc::downgrade(self));
        }
    }

    /// Schedule the next heartbeat: `interval` after the last write, or the watchdog's check or
    /// a notice when that comes first. (An entry already in the timer that is no later stays;
    /// a later one is replaced.)
    fn arm(self: &Arc<Self>, g: &mut OutState) {
        let mut at = g.last_write + self.interval;
        if self.stalled.is_some() && !g.waiting {
            at = at.min(g.last_progress + self.stall);
        }
        if let Some(due) = g.notices.as_ref().and_then(Notices::due_at) {
            at = at.min(due);
        }
        self.schedule(g, at);
    }

    /// The timer's visit at `now` ([`OutInner::visit`]), whatever entry brought it.
    #[cfg(test)]
    fn beat(self: &Arc<Self>, now: Instant) {
        self.visit(now, None);
    }

    /// The timer's visit at `now` for its entry due at `entry` (an entry an earlier one
    /// replaced is dropped): one heartbeat if the other end waits and has heard nothing for
    /// `interval`, or the request's notice when one is due. It never blocks: a
    /// frame is sent only if the socket has room for it right now, else it is skipped and the
    /// visit comes back an interval later. Bytes left pending by a partial send go out first,
    /// under the same check.
    fn visit(self: &Arc<Self>, now: Instant, entry: Option<Instant>) {
        let mut g = self.state();
        if entry.is_some_and(|at| g.scheduled && at != g.scheduled_at) {
            return;
        }
        g.scheduled = false;
        if !g.beating || g.closed || g.dead {
            // Re-armed by whatever makes heartbeats flow again.
            return;
        }
        if !g.alive(self.stall) {
            let Some(frame) = &self.stalled else {
                // No give-up frame: heartbeats stop until the handler gets somewhere.
                return;
            };
            drop(g);
            // The watchdog: only this request falls back.
            let stall = self.stall;
            let still = |g: &OutState| g.beating && !g.closed && !g.alive(stall);
            if !self.give_up(frame, false, still) && still(&self.state()) {
                // A frame is being written: look again an interval from now.
                self.schedule(&mut self.state(), now + self.interval);
            }
            return;
        }
        let due = g.notices.as_ref().and_then(|n| {
            let due = n.due_at().is_some_and(|at| now >= at);
            due.then(|| {
                let c = n.cadence.expect("due");
                (
                    g.wait.as_ref().map(|(w, _)| w.clone()),
                    n.krate.clone(),
                    c.waited_secs(now),
                    n.last.clone(),
                    n.build.clone(),
                    n.every,
                )
            })
        });
        // The wait it is about: the handler may end it (and begin another) meanwhile.
        let since = g.notices.as_ref().and_then(Notices::since);
        let beat_due = now >= g.last_write + self.interval;
        if due.is_none() && !beat_due {
            return self.arm(&mut g);
        }
        drop(g);
        // The notice, if one is due and its state can be told now (asked outside our locks).
        let say = due.map(|(wait, krate, waited_secs, last, build, every)| {
            let Some(state) = wait.and_then(|w| w()).or(last) else {
                return Say::Unknown;
            };
            let (mut turn, mut others) = (None, 0);
            if let Some(b) = build {
                match b.reg.speak(&b, state.kind(), now, every) {
                    Ok(t) => turn = Some(t),
                    Err(at) => return Say::Later(at),
                }
                others = b.reg.others(self, b.cargo_pid, &state);
            }
            let n = Notice {
                krate: crate::notice::with_others(&krate, others),
                waited_secs,
                state: state.clone(),
                closing: false,
            };
            match (self.notice_frame)(n.bounded()) {
                Some(f) => Say::Now(f, state, turn),
                None => Say::Unknown,
            }
        });
        let notice = match say {
            Some(Say::Now(f, state, turn)) => Some((f, state, turn)),
            Some(Say::Later(at)) => {
                let mut g = self.state();
                if let Some(c) = g.notices.as_mut().and_then(|n| n.cadence.as_mut()) {
                    c.defer(at);
                }
                if !beat_due {
                    return self.arm(&mut g);
                }
                None
            }
            Some(Say::Unknown) | None => None,
        };
        if notice.is_none() && !beat_due {
            // A notice was due but nothing can be said yet: look again with the next
            // heartbeat (no poll of its own).
            let mut g = self.state();
            let at = g.last_write + self.interval;
            return self.schedule(&mut g, at);
        }
        let stream = match self.stream.try_lock() {
            Ok(s) => s,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                // A frame is being written: look again an interval from now.
                return self.schedule(&mut self.state(), now + self.interval);
            }
        };
        let (pending, notice) = {
            let mut g = self.state();
            // Looked at again under the stream: a final frame written since the check above
            // (it takes the stream, and any pending bytes) ends the heartbeats and notices.
            if !g.beating || g.closed || g.dead {
                return;
            }
            // Nothing is said of a wait that is over.
            let on = g.notices.as_ref().and_then(Notices::since) == since;
            let notice = notice.filter(|_| on);
            if notice.is_none() && !beat_due {
                return self.arm(&mut g);
            }
            (std::mem::take(&mut g.pending), notice)
        };
        let completing = !pending.is_empty();
        let frame: &[u8] = match &notice {
            _ if completing => &pending,
            Some((f, ..)) => f,
            None => &self.beat,
        };
        let mut rest = Vec::new();
        let sent = if writable_now(&stream, frame.len()) {
            send_now(&stream, frame, &mut rest)
        } else {
            Ok(false)
        };
        let mut g = self.state();
        g.pending = match sent {
            // Nothing of it went out: still pending.
            Ok(false) if completing => pending,
            _ => rest,
        };
        let hook = match sent {
            Ok(true) => {
                g.last_write = Instant::now();
                if let (false, Some((_, state, turn)), Some(n)) =
                    (completing, notice, &mut g.notices)
                {
                    if let Some(mut t) = turn {
                        t.said = true;
                    }
                    if n.since() == since
                        && let Some(c) = &mut n.cadence
                    {
                        c.sent(now);
                        n.last = Some(state);
                    }
                    (n.sent)();
                }
                self.arm(&mut g);
                None
            }
            // Its buffer is full or nearly: it is not reading. Skip this beat (not a death) and
            // try again an interval from now.
            Ok(false) => {
                self.schedule(&mut g, now + self.interval);
                None
            }
            Err(_) => g.mark_dead(),
        };
        drop((g, stream));
        if let Some(h) = hook {
            h();
        }
    }
}

impl OutInner {
    /// Give up on this connection without ever blocking, if `still` holds for its state
    /// (checked under the same lock that marks it dead, so a handler leaving a drainable state
    /// or making progress either sees it given up or is not given up): `frame` (after any
    /// pending bytes) if the stream is free and has room for it right now, then shut the
    /// stream down, mark it dead and run its dead hook. With the stream busy (a write in
    /// progress): `force` shuts it down without the frame (the other end sees EOF); else
    /// nothing happens. True once given up (also if it already was).
    fn give_up(
        self: &Arc<Self>,
        frame: &[u8],
        force: bool,
        still: impl Fn(&OutState) -> bool,
    ) -> bool {
        let stream = match self.stream.try_lock() {
            Ok(s) => Some(s),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if stream.is_none() && !force {
            return false;
        }
        let mut g = self.state();
        if g.dead {
            return true;
        }
        if !still(&g) {
            return false;
        }
        if let Some(stream) = &stream {
            let mut bytes = std::mem::take(&mut g.pending);
            bytes.extend_from_slice(frame);
            if writable_now(stream, bytes.len()) {
                let _ = send_now(stream, &bytes, &mut Vec::new());
            }
        }
        // A socket this connection owns (open while `self` lives).
        crate::sys::net::shutdown(self.fd);
        let hook = g.mark_dead();
        drop((g, stream));
        if let Some(h) = hook {
            h();
        }
        true
    }
}

/// Every wrapper request connection of one daemon, for a drain: once draining,
/// queued requests and followers that have relayed nothing are given back
/// (`GiveUp(Restarting)`), and the daemon waits until no request connection remains.
#[derive(Debug, Default)]
pub(crate) struct Registry {
    inner: Mutex<RegistryInner>,
    gone: Condvar,
    draining: std::sync::atomic::AtomicBool,
    /// When each build last spoke of each kind of wait.
    spoken: Mutex<HashMap<SpokenKey, Instant>>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next: u64,
    conns: HashMap<u64, Weak<OutInner>>,
    /// Those of `conns` that serve another machine ([`Registry::hold_for_peer`]).
    peers: std::collections::HashSet<u64>,
    /// Requests that ended within [`crate::farm::book::JOB_SHOWN`], oldest first.
    ended: VecDeque<EndedEntry>,
}

impl RegistryInner {
    /// Whether a connection of this machine's own remains.
    fn own(&self) -> bool {
        self.conns.len() > self.peers.len()
    }
}

impl Registry {
    fn add(&self, out: &Arc<OutInner>) -> u64 {
        let mut g = lock(&self.inner);
        g.next += 1;
        let id = g.next;
        g.conns.insert(id, Arc::downgrade(out));
        id
    }

    /// Connection `id` is gone; `ended`: the request it served, and how it ended.
    fn remove(&self, id: u64, ended: Option<(BoardId, Option<crate::farm::JobEnd>)>) {
        let mut g = lock(&self.inner);
        g.conns.remove(&id);
        let last_peer = g.peers.remove(&id) && g.peers.is_empty();
        let last_own = !g.own();
        if let Some((id, end)) = ended {
            let at = Instant::now();
            Self::prune(&mut g.ended, at);
            if g.ended.len() >= ENDED_KEPT {
                g.ended.pop_front();
            }
            g.ended.push_back(EndedEntry { id, end, at });
        }
        if last_own || last_peer {
            self.gone.notify_all();
        }
    }

    fn prune(ended: &mut VecDeque<EndedEntry>, now: Instant) {
        while ended
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.at) >= crate::farm::book::JOB_SHOWN)
        {
            ended.pop_front();
        }
    }

    /// Take build `b`'s turn to speak of `kind` at `now`; or, if one of its requests spoke
    /// within `every`, when the next one is.
    fn speak(
        self: &Arc<Self>,
        b: &Build,
        kind: &'static str,
        now: Instant,
        every: Duration,
    ) -> Result<Turn, Instant> {
        let key = (b.cargo_pid, kind, b.heard);
        let mut g = lock(&self.spoken);
        g.retain(|_, at| now < *at + every);
        if let Some(at) = g.get(&key) {
            return Err(*at + every);
        }
        g.insert(key, now);
        Ok(Turn {
            reg: self.clone(),
            key,
            said: false,
        })
    }

    /// How many requests of cargo `cargo_pid` other than `me` wait as `state` says now. It
    /// never blocks on what one waits for: one that can't say is not counted.
    fn others(&self, me: &Arc<OutInner>, cargo_pid: u32, state: &WaitState) -> usize {
        let outs: Vec<Arc<OutInner>> = lock(&self.inner)
            .conns
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        outs.iter()
            .filter(|o| !Arc::ptr_eq(o, me))
            .filter_map(|o| {
                let g = o.state();
                let ours = g.board.as_ref().is_some_and(|b| b.cargo_pid == cargo_pid);
                (ours && !g.closed && !g.dead).then(|| g.wait.as_ref().map(|(w, _)| w.clone()))?
            })
            .filter(|w| w().is_some_and(|s| state.same_wait(&s)))
            .count()
    }

    /// The requests whose owner is known, and what each waits on (`status`'s builds).
    pub(crate) fn board(&self) -> Vec<BoardEntry> {
        self.board_and_ended().0
    }

    /// [`Self::board`], and the requests that ended within [`crate::farm::book::JOB_SHOWN`]
    /// (oldest first), as of one moment: a request that ends meanwhile is in one of them,
    /// never both.
    pub(crate) fn board_and_ended(&self) -> (Vec<BoardEntry>, Vec<EndedEntry>) {
        let (outs, ended): (Vec<Arc<OutInner>>, Vec<EndedEntry>) = {
            let mut g = lock(&self.inner);
            Self::prune(&mut g.ended, Instant::now());
            let outs = g.conns.values().filter_map(Weak::upgrade).collect();
            (outs, g.ended.iter().cloned().collect())
        };
        let board = outs
            .iter()
            .filter_map(|o| {
                let g = o.state();
                if g.closed || g.dead {
                    return None;
                }
                let mut id = g.board.clone()?;
                id.kept = g.kept.clone();
                Some((id, g.wait.clone()))
            })
            .collect();
        (board, ended)
    }

    /// Count a connection that is not (yet) a request in the drain's wait (a hello not yet
    /// followed by its first frame, a control query), until the guard is dropped. A drain
    /// never gives it back.
    pub(crate) fn hold(self: &Arc<Self>) -> Held {
        let mut g = lock(&self.inner);
        g.next += 1;
        let id = g.next;
        g.conns.insert(id, Weak::new());
        Held(self.clone(), id)
    }

    /// [`Registry::hold`] for what this daemon does for another machine (a job, a pull, a whole
    /// build). After a handover it may take longer than a drain waits
    /// ([`Registry::wait_peers`]): nothing here waits for it.
    pub(crate) fn hold_for_peer(self: &Arc<Self>) -> Held {
        let held = self.hold();
        lock(&self.inner).peers.insert(held.1);
        held
    }

    /// Wait until nothing is done for another machine any more, or `limit` passes. True if
    /// nothing is.
    pub(crate) fn wait_peers(&self, limit: Duration) -> bool {
        let g = lock(&self.inner);
        let (g, _) = self
            .gone
            .wait_timeout_while(g, limit, |g| !g.peers.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        g.peers.is_empty()
    }

    /// Wait until no request of this machine's own remains, or `limit` passes. True if none
    /// does.
    pub(crate) fn wait_own(&self, limit: Duration) -> bool {
        let g = lock(&self.inner);
        let (g, _) = self
            .gone
            .wait_timeout_while(g, limit, |g| g.own())
            .unwrap_or_else(|p| p.into_inner());
        !g.own()
    }

    /// The daemon is draining: no request is admitted or followed any more.
    pub(crate) fn draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Start draining: give every drainable connection `GiveUp(Restarting)` and shut it down.
    /// Never blocks on a connection. Returns how many were given back.
    pub(crate) fn drain(&self) -> usize {
        self.draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let conns: Vec<Arc<OutInner>> = lock(&self.inner)
            .conns
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let frame = restarting_frame();
        conns
            .iter()
            .filter(|c| c.give_up(&frame, true, |g| g.drainable))
            .count()
    }

    /// Request connections open now.
    pub(crate) fn len(&self) -> usize {
        lock(&self.inner).conns.len()
    }

    /// Wait until no request connection remains, or `limit` passes. True if none remains.
    pub(crate) fn wait_empty(&self, limit: Duration) -> bool {
        let g = lock(&self.inner);
        let (g, _) = self
            .gone
            .wait_timeout_while(g, limit, |g| !g.conns.is_empty())
            .unwrap_or_else(|p| p.into_inner());
        g.conns.is_empty()
    }
}

/// A connection [`Registry::hold`] counts.
#[derive(Debug)]
pub(crate) struct Held(Arc<Registry>, u64);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.remove(self.1, None);
    }
}

/// `GiveUp(Restarting)`, encoded.
fn restarting_frame() -> Vec<u8> {
    let mut b = Vec::new();
    let _ = write_frame(&mut b, &ServerMsg::GiveUp(GiveUpReason::Restarting));
    b
}

/// True if `len` bytes can be sent on `stream` right now without blocking: `poll(POLLOUT, 0)`
/// says writable and, on macOS, `SO_SNDBUF − SO_NWRITE` ≥ `len`. A hung-up or failed socket
/// counts as writable, so the send reports the error.
///
/// Measured on Darwin 27.2 (AF_UNIX stream): `send(MSG_DONTWAIT)` of 5 bytes with 2 bytes
/// free blocks until `SO_SNDTIMEO`, so `MSG_DONTWAIT` alone is no guard. `SO_SNDBUF` stays 8192
/// and `SO_NWRITE` 0 however full the peer's buffer is (an AF_UNIX send lands in the receiver's
/// buffer), so the guard there is poll: writable only with at least `SO_SNDLOWAT` (2048) bytes
/// free, more than any frame the timer sends (a heartbeat, or a notice, whose fields are bounded:
/// [`crate::notice::MAX_FIELD`]).
fn writable_now(stream: &UnixStream, len: usize) -> bool {
    let fd = crate::sys::net::raw(stream);
    let mut p = [crate::sys::net::entry(fd, POLLOUT)];
    if !matches!(crate::sys::net::poll(&mut p, 0), Ok(n) if n > 0) {
        return false;
    }
    let p = p[0];
    if p.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
        return true;
    }
    if p.revents & POLLOUT == 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let opt = |name: libc::c_int| -> Option<usize> {
            let mut v: libc::c_int = 0;
            let mut l = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: getsockopt writes one int into `v` on a socket we hold.
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    name,
                    (&mut v as *mut libc::c_int).cast(),
                    &mut l,
                )
            };
            (rc == 0).then_some(v.max(0) as usize)
        };
        match (opt(libc::SO_SNDBUF), opt(libc::SO_NWRITE)) {
            (Some(buf), Some(queued)) => buf.saturating_sub(queued) >= len,
            _ => false,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = len;
        true
    }
}

/// Send `frame` without blocking: false (nothing sent) when there is no room. A partial send
/// moves the rest of `frame` into `pending`, for the next writer to send first.
fn send_now(stream: &UnixStream, frame: &[u8], pending: &mut Vec<u8>) -> io::Result<bool> {
    loop {
        let n = raw_send(stream, frame);
        if n == 0 && !frame.is_empty() {
            return Ok(false);
        }
        if n >= 0 {
            pending.extend_from_slice(&frame[n as usize..]);
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(e),
        }
    }
}

/// One [`crate::sys::net::send_nowait`] of `buf`: bytes sent, or -1 with the OS error set.
fn raw_send(stream: &UnixStream, buf: &[u8]) -> isize {
    #[cfg(all(test, unix))]
    let buf = &buf[..tests::SEND_CAP
        .with(|c| c.get())
        .map_or(buf.len(), |n| n.min(buf.len()))];
    crate::sys::net::send_nowait(stream, buf)
}

impl<M: Beat> Out<M> {
    /// Take over the write side of `stream` (with a write timeout) and register it with the
    /// process's [`Heartbeats`]: one heartbeat whenever the other end has heard nothing for
    /// `interval` while it waits, until `stall` passes without progress.
    pub(crate) fn start(
        stream: UnixStream,
        interval: Duration,
        stall: Duration,
    ) -> io::Result<Arc<Self>> {
        let out = Self::unarmed(stream, interval, stall, Heartbeats::global())?;
        out.inner.arm(&mut out.inner.state());
        Ok(out)
    }

    /// An `Out` the timer does not know of yet.
    fn unarmed(
        stream: UnixStream,
        interval: Duration,
        stall: Duration,
        timer: &'static Heartbeats,
    ) -> io::Result<Arc<Self>> {
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let mut beat = Vec::new();
        write_frame(&mut beat, &M::heartbeat())?;
        let stalled = match M::stalled() {
            Some(m) => {
                let mut b = Vec::new();
                write_frame(&mut b, &m)?;
                Some(b)
            }
            None => None,
        };
        let fd = crate::sys::net::raw(&stream);
        Ok(Arc::new(Out {
            inner: Arc::new(OutInner {
                stream: Mutex::new(stream),
                state: Mutex::new(OutState {
                    beating: true,
                    closed: false,
                    dead: false,
                    last_write: Instant::now(),
                    waiting: false,
                    last_progress: Instant::now(),
                    scheduled: false,
                    scheduled_at: Instant::now(),
                    on_dead: None,
                    pending: Vec::new(),
                    drainable: false,
                    notices: None,
                    wait: None,
                    board: None,
                    kept: None,
                    end: None,
                }),
                interval,
                stall,
                beat,
                stalled,
                fd,
                notice_frame: encode_notice::<M>,
                timer,
            }),
            frames: PhantomData,
        }))
    }

    /// Update the state with `f`, then schedule the next heartbeat if they are to flow.
    fn update(&self, f: impl FnOnce(&mut OutState)) {
        let mut g = self.inner.state();
        f(&mut g);
        self.inner.arm(&mut g);
    }

    /// Write one frame (blocking, up to [`WRITE_TIMEOUT`]), after the rest of a heartbeat the
    /// timer left pending; afterwards heartbeats flow only if `beating` (the other end keeps
    /// waiting rather than going off to work).
    pub(crate) fn write(&self, m: &M, beating: bool) -> io::Result<()> {
        self.write_setting(m, Some(beating))
    }

    /// [`Out::write`], heartbeats then flowing or not as they did: the flag is read and kept
    /// under the one lock that ends the write, so a `set_beating` made meanwhile stands.
    ///
    pub(crate) fn send(&self, m: &M) -> io::Result<()> {
        self.write_setting(m, None)
    }

    /// Write `m`; then set the beating flag to `beating`, or keep it (`None`).
    fn write_setting(&self, m: &M, beating: Option<bool>) -> io::Result<()> {
        let mut stream = lock(&self.inner.stream);
        let pending = {
            let mut g = self.inner.state();
            if g.dead {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            std::mem::take(&mut g.pending)
        };
        let res = stream
            .write_all(&pending)
            .and_then(|()| write_frame(&mut *stream, m));
        let mut g = self.inner.state();
        let hook = match &res {
            Ok(()) => {
                g.last_write = Instant::now();
                g.progress();
                None
            }
            Err(_) => g.mark_dead(),
        };
        if let Some(b) = beating {
            g.beating = b;
        }
        self.inner.arm(&mut g);
        drop((g, stream));
        if let Some(h) = hook {
            h();
        }
        res
    }

    pub(crate) fn set_beating(&self, on: bool) {
        self.update(|g| {
            g.beating = on;
            g.progress();
        });
    }

    /// Enter (true) or leave (false) a legitimate wait: on a slot, or on a leader's events.
    pub(crate) fn waiting(&self, on: bool) {
        self.update(|g| {
            g.waiting = on;
            g.progress();
        });
    }

    /// The handler got somewhere (heartbeats keep vouching for it).
    pub(crate) fn progress(&self) {
        self.update(OutState::progress);
    }

    /// From now on a write waits as long as the other end takes to read on, not
    /// [`WRITE_TIMEOUT`]. One that is gone closes its end, and the write fails.
    pub(crate) fn patient(&self) -> io::Result<()> {
        let stream = lock(&self.inner.stream);
        crate::remote::transport::timeout_set(stream.set_write_timeout(None))
    }

    /// A write failed: the other end is gone.
    pub(crate) fn dead(&self) -> bool {
        self.inner.state().dead
    }

    /// Run `hook` once the other end is found gone (at once if it already is); `None` clears
    /// it. It runs on whichever thread's write failed: it must only wake the handler.
    pub(crate) fn on_dead(&self, hook: Option<DeadHook>) {
        let mut g = self.inner.state();
        g.on_dead = hook;
        let now = g.dead.then(|| g.on_dead.clone()).flatten();
        drop(g);
        if let Some(h) = now {
            h();
        }
    }

    /// The handler is done: no more heartbeats (the timer lets go of the stream).
    pub(crate) fn close(&self) {
        self.inner.state().closed = true;
    }

    /// Turn this request's notices on: about crate `krate`, the first once it has
    /// waited `first`, then at most one per `every`, and no more than that for its whole
    /// `build`; `sent` runs for each.
    fn notices(
        &self,
        krate: &str,
        first: Duration,
        every: Duration,
        sent: SentHook,
        build: Option<Build>,
    ) {
        self.inner.state().notices = Some(Notices {
            krate: krate.to_string(),
            first,
            every,
            cadence: None,
            last: None,
            sent,
            build,
        });
    }

    /// The request waits on what `wait` says (`None`: it waits no more, and a later wait
    /// counts afresh). Its notices count from the start of the wait.
    pub(crate) fn wait_on(&self, wait: Option<WaitFn>) {
        self.update(|g| {
            let now = Instant::now();
            if let Some(n) = &mut g.notices {
                if wait.is_none() {
                    n.cadence = None;
                    n.last = None;
                } else if n.cadence.is_none() {
                    n.cadence = Some(Cadence::with(now, n.first, n.every));
                }
            }
            g.wait = match (wait, g.wait.take()) {
                (None, _) => None,
                // The same wait goes on, as another state (queued, then held back by memory).
                (Some(w), Some((_, since))) => Some((w, since)),
                (Some(w), None) => Some((w, now)),
            };
        });
    }

    /// Mark whether a drain may hand this request back (queued, or following with nothing
    /// relayed yet). False if it can't go on: given up already (or, entering, while `reg` is
    /// draining: then it is given back here).
    fn drainable(&self, on: bool, reg: Option<&Registry>) -> bool {
        {
            let mut g = self.inner.state();
            if g.dead {
                return false;
            }
            g.drainable = on;
        }
        // Checked after the flag is set; `Registry::drain` sets its flag before it looks at
        // ours: one of the two sees the other.
        if on && reg.is_some_and(Registry::draining) {
            self.inner.give_up(&restarting_frame(), true, |_| true);
            return false;
        }
        !self.dead()
    }
}

/// A wrapper connection: blocking reads on one handle, serialized writes plus heartbeats on
/// the other.
pub(crate) struct Conn {
    reader: UnixStream,
    out: Arc<Out<ServerMsg>>,
    /// The daemon's registry, and this connection's entry in it.
    reg: Option<(Arc<Registry>, u64)>,
}

impl Conn {
    pub(crate) fn new(
        stream: UnixStream,
        reader: UnixStream,
        interval: Duration,
        stall: Duration,
    ) -> io::Result<Conn> {
        let out = Out::start(stream, interval, stall)?;
        Ok(Conn {
            reader,
            out,
            reg: None,
        })
    }

    /// [`Conn::new`], in `reg` until dropped (a drain sees it).
    pub(crate) fn registered(
        stream: UnixStream,
        reader: UnixStream,
        interval: Duration,
        stall: Duration,
        reg: &Arc<Registry>,
    ) -> io::Result<Conn> {
        let mut c = Conn::new(stream, reader, interval, stall)?;
        let id = reg.add(&c.out.inner);
        c.reg = Some((reg.clone(), id));
        Ok(c)
    }

    /// Enter (true) or leave (false) the states a drain hands back: queued for a slot, or
    /// following with nothing relayed. False if the request can't go on: the daemon is
    /// draining (it was told `GiveUp(Restarting)`), or it was given up already.
    pub(crate) fn drainable(&self, on: bool) -> bool {
        self.out
            .drainable(on, self.reg.as_ref().map(|(r, _)| r.as_ref()))
    }

    /// The daemon is draining: no new admission or follow.
    pub(crate) fn draining(&self) -> bool {
        self.reg.as_ref().is_some_and(|(r, _)| r.draining())
    }

    /// Give this request back to its wrapper (`GiveUp(Restarting)`): it resubmits.
    pub(crate) fn give_back(&self) {
        self.out.inner.give_up(&restarting_frame(), true, |_| true);
    }

    pub(crate) fn write(&self, msg: &ServerMsg, beating: bool) -> io::Result<()> {
        self.out.write(msg, beating)
    }

    /// Send a frame; the wrapper keeps waiting for more (heartbeats continue).
    pub(crate) fn send(&self, msg: &ServerMsg) -> io::Result<()> {
        self.write(msg, true)
    }

    /// Send a frame after which the wrapper is busy running rustc and not reading.
    pub(crate) fn send_final(&self, msg: &ServerMsg) -> io::Result<()> {
        self.write(msg, false)
    }

    pub(crate) fn set_beating(&self, on: bool) {
        self.out.set_beating(on);
    }

    /// Turn this request's notices on, as a part of cargo `cargo_pid`'s build (0: none known)
    /// that the user hears or not ([`Build::heard`]): see [`Out::notices`].
    pub(crate) fn notices(
        &self,
        krate: &str,
        (first, every): (Duration, Duration),
        (cargo_pid, heard): (u32, bool),
        sent: SentHook,
    ) {
        let build = self.reg.as_ref().filter(|_| cargo_pid != 0);
        let build = build.map(|(reg, _)| Build {
            reg: reg.clone(),
            cargo_pid,
            heard,
        });
        self.out.notices(krate, first, every, sent, build);
    }

    /// The request waits on what `wait` says, or (`None`) no more: see [`Out::wait_on`].
    pub(crate) fn wait_on(&self, wait: Option<WaitFn>) {
        self.out.wait_on(wait);
    }

    /// The wait is over, its last state `last` with its final figures: if a notice was sent
    /// for it, a closing notice says so with them (the wrapper's own closing line would repeat
    /// the last notice's figures), counted as sent. Then no more notices, as
    /// `wait_on(None)`.
    pub(crate) fn close_wait(&self, last: WaitState) {
        // A notice the timer is writing right now counts as sent once it has the stream no more.
        drop(lock(&self.out.inner.stream));
        let closing = {
            let g = self.out.inner.state();
            g.notices.as_ref().and_then(|n| {
                let now = Instant::now();
                let c = n.cadence.filter(|c| c.closing(now))?;
                let notice = Notice {
                    krate: n.krate.clone(),
                    waited_secs: c.waited_secs(now),
                    state: last,
                    closing: true,
                };
                Some((notice, n.sent.clone()))
            })
        };
        self.wait_on(None);
        if let Some((n, sent)) = closing
            && self.send(&ServerMsg::Notice(n.bounded())).is_ok()
        {
            sent();
        }
    }

    /// Whose request this is (`status`'s builds).
    pub(crate) fn board(&self, id: BoardId) {
        self.out.inner.state().board = Some(id);
    }

    /// Why its unit was not sent to a peer (`None`: no reason stands now).
    pub(crate) fn kept(&self, kept: Option<Kept>) {
        self.out.inner.state().kept = kept;
    }

    /// How the request ended so far (the farm's jobs show it a few seconds): see
    /// [`crate::farm::JobEnd::then`].
    pub(crate) fn ended(&self, end: crate::farm::JobEnd) {
        let mut g = self.out.inner.state();
        g.end = Some(match g.end.take() {
            Some(e) => e.then(end),
            None => end,
        });
    }

    /// Send a one-off notice now (not a wait: no closing line follows), if notices are on;
    /// `waited_secs` into the request.
    pub(crate) fn tell(&self, state: WaitState, waited_secs: u32) {
        let (krate, sent) = match &self.out.inner.state().notices {
            Some(n) => (n.krate.clone(), n.sent.clone()),
            None => return,
        };
        let n = Notice {
            krate,
            waited_secs,
            state,
            closing: false,
        };
        if self.send(&ServerMsg::Notice(n.bounded())).is_ok() {
            sent();
        }
    }

    /// Enter (true) or leave (false) a legitimate wait: on a slot, or on a leader's events.
    pub(crate) fn waiting(&self, on: bool) {
        self.out.waiting(on);
    }

    /// The handler got somewhere (heartbeats keep vouching for it).
    pub(crate) fn progress(&self) {
        self.out.progress();
    }

    /// Writes wait for a slow reader: see [`Out::patient`].
    pub(crate) fn patient(&self) -> io::Result<()> {
        self.out.patient()
    }

    pub(crate) fn dead(&self) -> bool {
        self.out.dead()
    }

    /// Run `hook` once the wrapper is found gone: see [`Out::on_dead`].
    pub(crate) fn on_dead(&self, hook: Option<DeadHook>) {
        self.out.on_dead(hook);
    }

    pub(crate) fn read(&mut self) -> io::Result<ClientMsg> {
        read_frame(&mut self.reader)
    }

    /// Another handle to read the client's frames from, on another thread, until
    /// [`Conn::shutdown_read`].
    pub(crate) fn reader(&self) -> io::Result<UnixStream> {
        self.reader.try_clone()
    }

    /// No more is read from the client: a read under way returns.
    pub(crate) fn shutdown_read(&self) {
        let _ = self.reader.shutdown(std::net::Shutdown::Read);
    }

    /// Send `bytes` as frames of whole lines (about [`REPLAY_CHUNK`] each).
    pub(crate) fn send_text(&self, bytes: &[u8], wrap: fn(Vec<u8>) -> ServerMsg) -> io::Result<()> {
        let mut chunk = Vec::new();
        for line in bytes.split_inclusive(|&c| c == b'\n') {
            chunk.extend_from_slice(line);
            if chunk.len() >= REPLAY_CHUNK {
                self.send(&wrap(std::mem::take(&mut chunk)))?;
            }
        }
        if !chunk.is_empty() {
            self.send(&wrap(chunk))?;
        }
        Ok(())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.out.close();
        if let Some((reg, id)) = self.reg.take() {
            let ended = {
                let g = self.out.inner.state();
                g.board.clone().map(|b| (b, g.end.clone()))
            };
            reg.remove(id, ended);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Read;

    thread_local! {
        /// The send shim: at most this many bytes per send on this thread.
        pub(super) static SEND_CAP: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// A private timer.
    fn private_timer() -> &'static Heartbeats {
        Box::leak(Box::new(Heartbeats::new()))
    }

    /// `ServerMsg::Heartbeat`, encoded (5 bytes).
    fn beat_frame() -> Vec<u8> {
        let mut b = Vec::new();
        write_frame(&mut b, &ServerMsg::Heartbeat).unwrap();
        assert_eq!(b.len(), 5);
        b
    }

    /// A socket pair whose daemon end has `SO_SNDBUF` = 8192 and holds heartbeat
    /// frames that the reader never reads; returns how many. On macOS exactly 1638 (8190 of
    /// 8192 bytes; a 1639th would block). Elsewhere the fill stops at
    /// the first `EAGAIN` (Linux doubles `SO_SNDBUF` and charges each write far more than its
    /// 5 bytes, so far fewer fit). The writes are non-blocking, under a write timeout too, so
    /// the setup ends on any platform.
    fn nearly_full_pair() -> (UnixStream, UnixStream, usize) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let size: libc::c_int = 8192;
        // SAFETY: setsockopt reads the int we pass, on a socket we own.
        let rc = unsafe {
            libc::setsockopt(
                ours.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&size as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        ours.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        ours.set_nonblocking(true).unwrap();
        let beat = beat_frame();
        let mut frames = 0;
        let mut full = false;
        while frames < 1638 {
            match (&ours).write(&beat) {
                Ok(n) if n == beat.len() => frames += 1,
                Ok(n) => panic!("a partial write of {n} bytes while filling"),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    full = true;
                    break;
                }
                Err(e) => panic!("filling: {e}"),
            }
        }
        ours.set_nonblocking(false).unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(frames, 1638, "8190 of 8192 bytes");
        } else {
            assert!(full && frames > 0, "{frames} frames and still room");
        }
        (ours, theirs, frames)
    }

    /// Everything readable on `s` right now.
    fn drain(s: &mut UnixStream) -> Vec<u8> {
        s.set_nonblocking(true).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        s.set_nonblocking(false).unwrap();
        got
    }

    /// The timer's visit to a connection whose buffer is nearly full (8190 of 8192 bytes)
    /// returns at once, skips the beat, keeps the connection and comes back an interval later;
    /// nothing it sent leaves a partial frame.
    #[test]
    fn beat_skips_nearly_full_buffer() {
        let timer = private_timer();
        let (ours, mut theirs, frames) = nearly_full_pair();
        let interval = Duration::from_millis(10);
        let out =
            Out::<ServerMsg>::unarmed(ours, interval, Duration::from_secs(60), timer).unwrap();
        let now = Instant::now() + Duration::from_millis(20);
        let started = Instant::now();
        out.inner.beat(now);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(10), "the visit took {took:?}");
        assert!(!out.dead());
        {
            let q = lock(&timer.queue);
            assert_eq!(q.heap.len(), 1);
            let Reverse(d) = q.heap.peek().unwrap();
            assert_eq!(d.at, now + interval, "rescheduled an interval later");
            assert_eq!(d.out.as_ptr(), Arc::as_ptr(&out.inner));
        }
        let got = drain(&mut theirs);
        assert_eq!(got.len(), frames * 5, "8190 on macOS");
        let mut r = &got[..];
        for _ in 0..frames {
            assert_eq!(
                read_frame::<_, ServerMsg>(&mut r).unwrap(),
                ServerMsg::Heartbeat
            );
        }
        assert!(r.is_empty(), "a partial frame");
    }

    /// A partial send leaves the rest of the heartbeat pending (the timer does not block on
    /// it); the next writer sends it before its own frame.
    #[test]
    fn partial_send_completed_by_next_writer() {
        let timer = private_timer();
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let out = Out::<ServerMsg>::unarmed(
            ours,
            Duration::from_millis(10),
            Duration::from_secs(60),
            timer,
        )
        .unwrap();
        SEND_CAP.with(|c| c.set(Some(2)));
        out.inner.beat(Instant::now() + Duration::from_millis(20));
        SEND_CAP.with(|c| c.set(None));
        assert!(!out.dead());
        let first = drain(&mut theirs);
        assert_eq!(first, beat_frame()[..2], "only the 2 bytes the shim took");
        out.write(&ServerMsg::Queued, true).unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut r = io::Cursor::new(first).chain(&mut theirs);
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut r).unwrap(),
            ServerMsg::Heartbeat
        );
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut r).unwrap(),
            ServerMsg::Queued
        );
    }

    /// A connection whose reader stopped does not hold up the heartbeat of the next one
    /// due in the same pass of the timer.
    #[test]
    fn one_full_reader_does_not_delay_others() {
        let timer = private_timer();
        let interval = Duration::from_millis(10);
        let (a_ours, _a_theirs, _) = nearly_full_pair();
        let (b_ours, mut b_theirs) = UnixStream::pair().unwrap();
        let a =
            Out::<ServerMsg>::unarmed(a_ours, interval, Duration::from_secs(60), timer).unwrap();
        let b =
            Out::<ServerMsg>::unarmed(b_ours, interval, Duration::from_secs(60), timer).unwrap();
        // A first: it is visited first.
        a.inner.arm(&mut a.inner.state());
        b.inner.arm(&mut b.inner.state());
        let t = b.inner.state().last_write + interval;
        let started = Instant::now();
        timer.tick(t.max(started));
        b_theirs.set_nonblocking(true).unwrap();
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut b_theirs).expect("B's heartbeat"),
            ServerMsg::Heartbeat
        );
        let took = started.elapsed();
        assert!(took < Duration::from_secs(10), "B's beat took {took:?}");
        assert!(!a.dead() && !b.dead());
    }

    /// Heartbeats flow while the wrapper waits, whatever the handler's progress;
    /// a handler with no progress for `stall` (outside a legitimate wait) gets
    /// `GiveUp(Stalled)` from the watchdog, then EOF. A legitimate wait never does.
    #[test]
    fn watchdog_gives_up_on_a_stalled_handler() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let stall = Duration::from_millis(300);
        let started = Instant::now();
        let conn = Conn::new(ours, reader, Duration::from_millis(20), stall).unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut beats = 0;
        let end = loop {
            match read_frame::<_, ServerMsg>(&mut theirs).unwrap() {
                ServerMsg::Heartbeat => beats += 1,
                other => break other,
            }
        };
        assert_eq!(end, ServerMsg::GiveUp(GiveUpReason::Stalled));
        assert!(started.elapsed() >= stall, "{:?}", started.elapsed());
        // (No lower bound on the count: a loaded machine may skip some ticks.)
        assert!(beats >= 1, "{beats} heartbeats before the give-up");
        let e = read_frame::<_, ServerMsg>(&mut theirs).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{e}");
        assert!(conn.dead());

        // A legitimate wait keeps the wrapper alive however long it takes.
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let conn = Conn::new(ours, reader, Duration::from_millis(20), stall).unwrap();
        conn.waiting(true);
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let waiting_since = Instant::now();
        while waiting_since.elapsed() < stall * 3 {
            assert_eq!(
                read_frame::<_, ServerMsg>(&mut theirs).expect("heartbeats while waiting"),
                ServerMsg::Heartbeat
            );
        }
        assert!(!conn.dead());
    }

    /// The timer's thread wakes for an entry due before all others, not for each one.
    #[test]
    fn the_timer_wakes_only_for_an_earlier_entry() {
        let timer = private_timer();
        std::thread::spawn(move || timer.run());
        let now = Instant::now();
        let far = Duration::from_secs(600);
        timer.push(now + far, Weak::new());
        std::thread::sleep(Duration::from_millis(200));
        let before = lock(&timer.queue).wakes;
        for i in 1..=100 {
            timer.push(now + far + Duration::from_secs(i), Weak::new());
            std::thread::sleep(Duration::from_millis(2));
        }
        let woke = lock(&timer.queue).wakes - before;
        assert!(woke <= 5, "{woke} wakes for 100 later entries");
        timer.push(now, Weak::new());
        let deadline = Instant::now() + Duration::from_secs(60);
        while lock(&timer.queue).heap.len() > 101 {
            assert!(Instant::now() < deadline, "the earlier entry was not seen");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A request on the board leaves it when its connection goes and is kept, with how it
    /// ended, for the farm's few seconds: a compile here after a fallback stays a fallback, a
    /// request never on the board is not kept, and none says how: `None`.
    #[test]
    fn ended_requests_are_kept_with_their_outcome() {
        use crate::farm::JobEnd;
        let reg = Arc::new(Registry::default());
        let conn = |krate: &str| {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let reader = ours.try_clone().unwrap();
            let c = Conn::registered(
                ours,
                reader,
                Duration::from_secs(60),
                Duration::from_secs(60),
                &reg,
            )
            .unwrap();
            if !krate.is_empty() {
                c.board(BoardId {
                    cargo_pid: 0,
                    dir: PathBuf::from("/w/core"),
                    target_dir: PathBuf::from("/w/core/target"),
                    krate: krate.into(),
                    target: None,
                    wrapper_pid: 0,
                    since: Instant::now(),
                    kept: None,
                });
            }
            (c, theirs)
        };
        let (hit, _h) = conn("syn");
        let (back, _b) = conn("ring");
        let (quiet, _q) = conn("libc");
        let (off, _o) = conn("");
        hit.ended(JobEnd::Hit);
        back.ended(JobEnd::FellBack);
        back.ended(JobEnd::Done);
        assert_eq!(reg.board().len(), 3);
        drop((hit, back, quiet, off));
        assert!(reg.board().is_empty());
        let ended: Vec<(String, Option<JobEnd>)> = reg
            .board_and_ended()
            .1
            .into_iter()
            .map(|e| (e.id.krate, e.end))
            .collect();
        assert_eq!(
            ended,
            [
                ("syn".to_string(), Some(JobEnd::Hit)),
                ("ring".to_string(), Some(JobEnd::FellBack)),
                ("libc".to_string(), None),
            ]
        );
        for e in &mut lock(&reg.inner).ended {
            e.at = Instant::now()
                .checked_sub(crate::farm::book::JOB_SHOWN)
                .unwrap_or(e.at);
        }
        assert!(reg.board_and_ended().1.is_empty(), "past the span: gone");
    }

    /// A drain gives back the drainable connections only (queued, or following with nothing
    /// relayed), never blocking; a connection made drainable once draining is given back at
    /// once. The registry empties as connections drop.
    #[test]
    fn drain_gives_back_drainable_connections() {
        let reg = Arc::new(Registry::default());
        let pair = || {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let reader = ours.try_clone().unwrap();
            let c = Conn::registered(
                ours,
                reader,
                Duration::from_secs(60),
                Duration::from_secs(60),
                &reg,
            )
            .unwrap();
            theirs
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            (c, theirs)
        };
        let (queued, mut q) = pair();
        let (leader, _l) = pair();
        assert!(queued.drainable(true));
        assert_eq!(reg.len(), 2);
        assert_eq!(reg.drain(), 1);
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut q).unwrap(),
            ServerMsg::GiveUp(GiveUpReason::Restarting)
        );
        assert!(read_frame::<_, ServerMsg>(&mut q).is_err(), "then EOF");
        assert!(queued.dead() && !leader.dead());
        assert!(!queued.drainable(false), "given up: it cannot go on");
        // Arriving at a queue while draining: given back at once.
        let (late, mut l) = pair();
        assert!(late.draining());
        assert!(!late.drainable(true));
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut l).unwrap(),
            ServerMsg::GiveUp(GiveUpReason::Restarting)
        );
        assert!(!reg.wait_empty(Duration::from_millis(10)));
        drop((queued, late));
        assert_eq!(reg.len(), 1);
        drop(leader);
        assert!(reg.wait_empty(Duration::from_secs(60)));
    }

    /// What is done for another machine is waited for past the drain of the requests here, and
    /// only that.
    #[test]
    fn what_other_machines_run_here_is_waited_for_by_itself() {
        let reg = Arc::new(Registry::default());
        let (own, job) = (reg.hold(), reg.hold_for_peer());
        assert_eq!(reg.drain(), 0);
        let short = Duration::from_millis(10);
        assert!(!reg.wait_empty(short) && !reg.wait_peers(short));
        std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                drop(job);
            });
            assert!(reg.wait_peers(Duration::from_secs(60)));
        });
        assert!(!reg.wait_empty(short), "a request of this machine's own");
        let job = reg.hold_for_peer();
        assert!(!reg.wait_own(short));
        std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                drop(own);
            });
            assert!(reg.wait_own(Duration::from_secs(60)));
        });
        assert!(!reg.wait_empty(short), "the other machine's job");
        drop(job);
        assert!(reg.wait_empty(short));
    }

    /// A heartbeat thread that could not be started is tried again by the next
    /// use; once it runs, never started twice.
    #[test]
    fn heartbeat_thread_retried_after_failed_spawn() {
        let timer = private_timer();
        let tries = Cell::new(0);
        let attempt = |ok: bool| {
            timer.ensure_thread(|_| {
                tries.set(tries.get() + 1);
                if ok {
                    Ok(())
                } else {
                    Err(io::Error::other("no threads"))
                }
            })
        };
        attempt(false);
        attempt(true);
        attempt(true);
        assert_eq!(tries.get(), 2, "retried after the failure, then running");
    }

    /// The timer hands out connections in deadline order, whatever order they were scheduled
    /// in, and skips dropped ones.
    #[test]
    fn heartbeats_due_in_order() {
        let timer: &'static Heartbeats = Box::leak(Box::new(Heartbeats::new()));
        let out = |ms| {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let o = Out::<ServerMsg>::unarmed(
                ours,
                Duration::from_millis(ms),
                Duration::from_secs(60),
                timer,
            )
            .unwrap();
            (o, theirs)
        };
        let t0 = Instant::now();
        let (fast, _f) = out(10);
        let (slow, _s) = out(20);
        let (gone, _g) = out(15);
        for o in [&slow, &gone, &fast] {
            o.inner.arm(&mut o.inner.state());
        }
        drop(gone);
        assert!(timer.due(t0 + Duration::from_millis(5)).is_empty());
        let due: Vec<_> = timer
            .due(Instant::now() + Duration::from_secs(1))
            .iter()
            .map(|(w, _)| w.as_ptr())
            .collect();
        assert_eq!(due, [Arc::as_ptr(&fast.inner), Arc::as_ptr(&slow.inner)]);
        assert!(
            timer
                .due(Instant::now() + Duration::from_secs(1))
                .is_empty()
        );
    }

    /// A write gives a slow reader up after a while, unless it was told to be patient.
    #[cfg(unix)]
    #[test]
    fn a_patient_write_has_no_time_limit() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let hour = Duration::from_secs(3600);
        let out = Out::<ServerMsg>::unarmed(ours, hour, hour, private_timer()).unwrap();
        let limit = || lock(&out.inner.stream).write_timeout().unwrap();
        assert_eq!(limit(), Some(WRITE_TIMEOUT));
        out.patient().unwrap();
        assert_eq!(limit(), None);
    }

    /// A failed write marks the connection dead and runs its dead hook; a hook set after that
    /// runs at once.
    #[test]
    fn dead_hook_runs_when_a_write_fails() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let out = Out::<ServerMsg>::start(ours, Duration::from_millis(10), Duration::from_secs(60))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        out.on_dead(Some(Arc::new(move || tx.lock().unwrap().send(()).unwrap())));
        drop(theirs);
        // The heartbeat timer's write fails.
        rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(out.dead());
        assert!(out.write(&ServerMsg::Heartbeat, true).is_err());
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        out.on_dead(Some(Arc::new(move || tx.lock().unwrap().send(()).unwrap())));
        rx.try_recv().expect("ran at once");
    }

    /// A final frame (heartbeats stop) that lands between the timer's state check and its
    /// taking the stream, here while it asks for a due notice's state outside its locks: the
    /// timer sends nothing after it, neither the notice nor a heartbeat.
    #[test]
    fn final_frame_racing_a_due_notice_ends_the_stream() {
        use crate::notice::WaitState;
        let timer = private_timer();
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let hour = Duration::from_secs(3600);
        let out = Out::<ServerMsg>::unarmed(ours, hour, hour, timer).unwrap();
        out.notices("core_lib", Duration::ZERO, hour, Arc::new(|| {}), None);
        let handler = Arc::downgrade(&out);
        let final_frame = ServerMsg::RunLocal {
            cache: true,
            jobserver: None,
        };
        let sent_final = final_frame.clone();
        out.wait_on(Some(Arc::new(move || {
            if let Some(o) = handler.upgrade() {
                o.write(&sent_final, false).unwrap();
            }
            Some(WaitState::TargetDir { busy: 1 })
        })));
        // Past the notice's due time and the heartbeat interval: either would be sent.
        out.inner.beat(Instant::now() + 2 * hour);
        let got = drain(&mut theirs);
        let mut r = &got[..];
        assert_eq!(read_frame::<_, ServerMsg>(&mut r).unwrap(), final_frame);
        assert!(
            r.is_empty(),
            "sent after the final frame: {:?}",
            read_frame::<_, ServerMsg>(&mut r)
        );
    }

    /// A wait that ends while the timer asks for its state: nothing is said of it any more, and
    /// the next wait doesn't repeat its state.
    #[test]
    fn a_wait_that_ends_as_its_notice_is_due_is_not_spoken_of() {
        use crate::notice::WaitState;
        let timer = private_timer();
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let hour = Duration::from_secs(3600);
        let out = Out::<ServerMsg>::unarmed(ours, hour, hour, timer).unwrap();
        out.notices("core_lib", Duration::ZERO, hour, Arc::new(|| {}), None);
        let handler = Arc::downgrade(&out);
        out.wait_on(Some(Arc::new(move || {
            if let Some(o) = handler.upgrade() {
                o.wait_on(None);
            }
            Some(WaitState::TargetDir { busy: 1 })
        })));
        out.inner.beat(Instant::now());
        assert!(drain(&mut theirs).is_empty(), "spoke of a wait that ended");
        // Another wait begins meanwhile, whose own state can't be had yet.
        let handler = Arc::downgrade(&out);
        out.wait_on(Some(Arc::new(move || {
            if let Some(o) = handler.upgrade() {
                o.wait_on(None);
                o.wait_on(Some(Arc::new(|| None)));
            }
            Some(WaitState::TargetDir { busy: 1 })
        })));
        out.inner.beat(Instant::now());
        out.inner.beat(Instant::now());
        assert!(drain(&mut theirs).is_empty(), "spoke of a wait that ended");
    }

    /// A due notice whose state can't be had yet is looked at again with the next heartbeat,
    /// not on a poll of its own.
    #[test]
    fn notice_without_state_waits_for_the_next_heartbeat() {
        let timer = private_timer();
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let interval = Duration::from_secs(10);
        let out =
            Out::<ServerMsg>::unarmed(ours, interval, Duration::from_secs(60), timer).unwrap();
        out.notices("core_lib", Duration::ZERO, interval, Arc::new(|| {}), None);
        out.wait_on(Some(Arc::new(|| None)));
        let last_write = out.inner.state().last_write;
        out.inner.beat(Instant::now());
        let g = out.inner.state();
        assert!(g.scheduled);
        assert_eq!(
            g.scheduled_at,
            last_write + interval,
            "looked at again before the heartbeat"
        );
    }

    /// A wait whose notices went out ends with a closing notice carrying its final figures
    /// (the wrapper's own closing line would repeat the last notice's); a wait that said
    /// nothing closes silently.
    #[test]
    fn closing_notice_carries_the_final_figures() {
        use crate::notice::WaitState;
        use std::sync::atomic::{AtomicU32, Ordering};
        let remote = |bytes_received| WaitState::Remote {
            peer: "build-box".into(),
            bytes_received,
        };
        let hour = Duration::from_secs(3600);
        let sent = Arc::new(AtomicU32::new(0));
        let pair = |first| {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let reader = ours.try_clone().unwrap();
            let conn = Conn::new(ours, reader, hour, hour).unwrap();
            let counted = sent.clone();
            conn.notices(
                "core_lib",
                (first, hour),
                (0, true),
                Arc::new(move || {
                    counted.fetch_add(1, Ordering::SeqCst);
                }),
            );
            conn.wait_on(Some(Arc::new(move || Some(remote(0)))));
            (conn, theirs)
        };
        // Nothing said (the first notice an hour off): no closing notice.
        let (conn, mut theirs) = pair(hour);
        conn.close_wait(remote(1 << 20));
        assert!(drain(&mut theirs).is_empty());
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        let (conn, mut theirs) = pair(Duration::ZERO);
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let ServerMsg::Notice(open) = read_frame::<_, ServerMsg>(&mut theirs).unwrap() else {
            panic!("not a notice")
        };
        assert_eq!((open.state.clone(), open.closing), (remote(0), false));
        conn.close_wait(remote(3 << 20));
        let ServerMsg::Notice(closing) = read_frame::<_, ServerMsg>(&mut theirs).unwrap() else {
            panic!("not a notice")
        };
        assert_eq!((closing.state, closing.closing), (remote(3 << 20), true));
        assert_eq!(closing.krate, "core_lib");
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        // Over: nothing more.
        assert!(drain(&mut theirs).is_empty());
    }

    /// However many units of one build wait on the same, one speaks for them all, with their
    /// number, once per period; another build, and a build script nobody hears, speak for
    /// themselves.
    #[test]
    fn a_build_speaks_once_for_all_its_waiting_units() {
        let hour = Duration::from_secs(3600);
        let every = Duration::from_secs(30);
        let reg = Arc::new(Registry::default());
        let unit = |krate: &str, cargo_pid: u32, heard: bool| {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let reader = ours.try_clone().unwrap();
            let conn = Conn::registered(ours, reader, hour, hour, &reg).unwrap();
            conn.board(BoardId {
                cargo_pid,
                dir: PathBuf::new(),
                target_dir: PathBuf::new(),
                krate: krate.to_string(),
                target: None,
                wrapper_pid: 0,
                since: Instant::now(),
                kept: None,
            });
            // First due in an hour: only the visits below, at times of their own, send any.
            conn.notices(krate, (hour, every), (cargo_pid, heard), Arc::new(|| {}));
            conn.wait_on(Some(Arc::new(|| {
                Some(WaitState::Queued {
                    position: 1,
                    of: 4,
                    eta_secs: None,
                    busy: 1,
                    total: 1,
                    builds: 2,
                })
            })));
            (conn, theirs)
        };
        let mut units = vec![
            unit("serde", 7, true),
            unit("syn", 7, true),
            unit("quote", 7, true),
            unit("build_script_x", 7, false),
            unit("other", 8, true),
        ];
        let mut said = |at: Instant| -> Vec<String> {
            for (c, _) in &units {
                c.out.inner.beat(at);
            }
            let mut krates = Vec::new();
            for (_, theirs) in &mut units {
                let got = drain(theirs);
                let mut r = &got[..];
                while !r.is_empty() {
                    if let ServerMsg::Notice(n) = read_frame::<_, ServerMsg>(&mut r).unwrap() {
                        krates.push(n.krate);
                    }
                }
            }
            krates
        };
        let each = ["serde and 3 more", "build_script_x and 3 more", "other"];
        let due = Instant::now() + hour;
        assert_eq!(said(due), each);
        assert_eq!(said(due + every / 2), [""; 0]);
        assert_eq!(said(due + every), each);
    }

    /// A waiting request's notices come from the timer on the cadence (the first
    /// once it has waited `first`, then one per `every`), heartbeats in between; a state that
    /// can't be had yet holds the notice back until it can; none once the wait is over. The
    /// timer never keeps more than one live entry for the connection.
    #[test]
    fn notices_follow_the_cadence() {
        use crate::notice::WaitState;
        use std::sync::atomic::{AtomicU32, Ordering};
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let conn = Conn::new(
            ours,
            reader,
            Duration::from_millis(40),
            Duration::from_secs(60),
        )
        .unwrap();
        let sent = Arc::new(AtomicU32::new(0));
        let counted = sent.clone();
        let (first, every) = (Duration::from_millis(300), Duration::from_millis(600));
        conn.notices(
            "core_lib",
            (first, every),
            (0, true),
            Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        );
        // Not ready until 100 ms after the first notice falls due (as a busy lock would say):
        // the due notice waits for a later visit.
        let started = Instant::now();
        let ready = started + first + Duration::from_millis(100);
        let position = Arc::new(AtomicU32::new(3));
        let p = position.clone();
        conn.wait_on(Some(Arc::new(move || {
            (Instant::now() >= ready).then(|| WaitState::Queued {
                position: p.load(Ordering::SeqCst),
                of: 3,
                eta_secs: None,
                busy: 1,
                total: 1,
                builds: 1,
            })
        })));
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut notices = Vec::new();
        while notices.len() < 2 {
            match read_frame::<_, ServerMsg>(&mut theirs).unwrap() {
                ServerMsg::Heartbeat => {}
                ServerMsg::Notice(n) => {
                    notices.push((started.elapsed(), n));
                    position.store(1, Ordering::SeqCst);
                }
                other => panic!("{other:?}"),
            }
        }
        let (t1, n1) = &notices[0];
        let (t2, n2) = &notices[1];
        assert!(
            started + *t1 >= ready,
            "first notice after {t1:?}, before its state"
        );
        assert!(
            // From when it was due at the earliest: this side may read the first one late.
            started + *t2 >= ready + every - Duration::from_millis(5),
            "{t1:?} then {t2:?}"
        );
        assert_eq!(n1.krate, "core_lib");
        assert!(!n1.closing);
        assert!(
            matches!(n1.state, WaitState::Queued { position: 3, .. }),
            "{n1:?}"
        );
        assert!(
            matches!(n2.state, WaitState::Queued { position: 1, .. }),
            "{n2:?}"
        );
        // Counted once written: this thread may have read it first.
        let until = Instant::now() + Duration::from_secs(60);
        while sent.load(Ordering::SeqCst) < 2 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        // The wait is over: heartbeats only, for well past the next notice's time.
        conn.wait_on(None);
        let quiet = Instant::now();
        while quiet.elapsed() < every * 2 {
            assert_eq!(
                read_frame::<_, ServerMsg>(&mut theirs).unwrap(),
                ServerMsg::Heartbeat
            );
        }
        assert_eq!(sent.load(Ordering::SeqCst), 2);
        // One chain of timer entries per connection, whatever replaced what.
        let ptr = Arc::as_ptr(&conn.out.inner);
        let entries = lock(&Heartbeats::global().queue)
            .heap
            .iter()
            .filter(|Reverse(d)| d.out.as_ptr() == ptr)
            .count();
        assert!(entries <= 2, "{entries} entries");
    }

    /// A frame type of another protocol (as a peer connection's would be).
    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    enum PeerFrame {
        Data(u32),
        Beat,
    }

    impl Beat for PeerFrame {
        fn heartbeat() -> Self {
            PeerFrame::Beat
        }
    }

    /// `Out` writes any frame type with its own heartbeat; `close` ends the heartbeat thread
    /// (which then lets go of the stream).
    #[test]
    fn out_beats_with_its_frame_type_until_closed() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let out = Out::<PeerFrame>::start(ours, Duration::from_millis(20), Duration::from_secs(60))
            .unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        out.write(&PeerFrame::Data(9), true).unwrap();
        assert_eq!(
            read_frame::<_, PeerFrame>(&mut theirs).unwrap(),
            PeerFrame::Data(9)
        );
        assert_eq!(
            read_frame::<_, PeerFrame>(&mut theirs).unwrap(),
            PeerFrame::Beat
        );
        assert!(!out.dead());
        out.close();
        drop(out);
        // With the thread gone and our handle dropped, the stream closes: any heartbeats
        // already sent, then end of file.
        loop {
            match read_frame::<_, PeerFrame>(&mut theirs) {
                Ok(PeerFrame::Beat) => continue,
                Ok(other) => panic!("unexpected {other:?}"),
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof, "{e}");
                    break;
                }
            }
        }
    }
}
