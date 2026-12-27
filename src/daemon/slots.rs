//! Admission: one pool of `cores` tokens for every compile this machine
//! runs, gated by memory, shared fairly between builds.
//!
//! With the machine-wide jobserver the pool is its FIFO: admitting a compile takes one token
//! out of it as that rustc's implicit token, rustc's codegen threads take further tokens from
//! the same FIFO, so together they never exceed `cores` threads. Without a jobserver the pool
//! is a count. Remote compiles take tokens from the same pool, at most `remote_cap` at once.
//!
//! Memory: the head ticket is admitted only while the kernel's pressure is below warn and
//! `available − outstanding − predicted(head) ≥ reserve(physical)`, `outstanding` being what
//! admitted compiles are predicted to need beyond what they hold already. With nothing
//! admitted the head goes in regardless, and unless pressure is critical up to max(2, cores ÷
//! 8) compiles go in whatever the memory, and as many pieces of admitted work (build-script
//! runs, tests, rustdoc), each counted apart: other programs, a hung compile or long-running
//! work can slow builds, never stop them. While the head waits on memory with its own floor
//! full, the first ticket of the other use goes in on its floor, and tickets small enough for
//! the memory there is pass the head, as long as it would not fit without them. What needs at
//! most [`TRIFLE`] waits on no memory unless pressure is critical. Borrowed slots (work on a
//! grant) take no token but pass the same gate, and count as admitted for both rules.
//!
//! Drives: while the drive a compile writes to runs low ([`LowDrive`]), only so many of them run
//! at once, fewer the less is free, and always one: work goes on, and the clean-up keeps up with
//! it. A compile held back so lets those for other drives pass. Only compiles count and wait:
//! a build script or a test may itself wait for compiles, and holding it back, or counting it,
//! could stop them all. Compiles on a grant count and wait like any; those sent to a peer write
//! their results here, and are held back by [`Admission::may_send`].
//!
//! Fairness: waiting compiles queue as [`Ticket`]s per build (cargo pid, target dir).
//! Every fourth admission goes to the oldest ticket queued for [`AGED`] (120 s) or more, if
//! any (none starves, and overload never turns this into FIFO); if there is no memory for it
//! then, or no room on its drive, it stays the head until it goes in, and what comes free is
//! saved for it. Of the
//! others, those of the folder the user puts first ([`Ticket::prefer`], `mmrc priority`) go
//! next, the one with the most work after it first: three of four admissions, so that other
//! builds keep every fourth. Any other admission goes to the boosted ticket queued first; else the oldest ticket of a build
//! with exactly one request outstanding (an edit-compile-test loop's critical path); else the
//! front ticket of the build admitted least recently (builds never admitted first). Every
//! ticket has its own parker: a returned token wakes only the ticket it is handed to, a
//! [`Waker`] only its own ticket. When the FIFO is empty (codegen threads hold every token) a
//! pump thread waits on it, only while a ticket could be admitted, and hands each token it gets
//! to the head ticket; while the head waits on memory the pump samples it every `mem_resample`
//! instead, admission's only timer.
//!
//! Loans: a compile's codegen threads, and a build script's jobs, draw on a token store of
//! their own ([`Loan`]) instead of the FIFO. Each token in it is a slot of the pool, so
//! admission counts codegen threads with the compiles. A lender thread looks at every loan
//! each [`LEND_TICK`]: while a ticket waits for a token it takes the idle tokens back out of
//! the loans, so queued compiles start before running ones get more threads; otherwise it
//! lends the pool's idle tokens to the loans whose tokens are all in use, the largest rank
//! first (the time left on the unit's longest chain, which shrinks as its compile runs:
//! [`Rank`]), half of what is idle at a time. While the queue waits on memory, no queued compile
//! can use the idle tokens: compiles' codegen threads get them, all but one, which is there for
//! the next ticket the memory lets in. Tokens
//! that sit unused in a loan are taken back, and that loan waits a while before it is lent
//! to again.
//!
//! Slots follow the rustc: a slot bound to its rustc ([`SlotGuard::bind_rustc`]) can be
//! held until that pid exits ([`SlotGuard::hold_until_exit`]), whatever happens to the
//! wrapper. A test program holds its slots for its first minute ([`LONG_TEST`]); from then on,
//! while compiles or build scripts wait for one, it runs beside the slots, up to half as many
//! programs as there are cores: a few that run for an hour, most of it waiting themselves,
//! would keep every build behind them. A cargo that dies takes its queued tickets with it, and its running rustc get
//! SIGTERM, then SIGKILL after `kill_grace` ([`Admission::cargo`]).

use crate::daemon::jobserver::Waitable;
use crate::daemon::jobserver::{Jobserver, Loan, Session};
use crate::daemon::memory::{self, MemSample, MemSampler, Pressure};
use crate::daemon::procwatch::{self, LivenessHandle, ProcWatch, WatchId};
use crate::sys::net::UnixStream;
use crate::sys::net::{RawSock, raw};
#[cfg(test)]
use std::cell::Cell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
#[cfg(all(test, unix))]
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

/// Who a compile runs for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A wrapper on this machine.
    Local,
    /// A peer (at most `remote_cap` at once).
    Remote,
}

/// What a slot is held for: under memory pressure compiles and admitted work each have a
/// progress floor of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    /// A compile.
    Compile,
    /// Admitted work: a build script, a test or bench binary, rustdoc.
    Work,
    /// Admitted work that no build waits for: a test or bench binary.
    Test,
}

impl Use {
    /// Admitted work, not a compile.
    fn is_work(self) -> bool {
        self != Use::Compile
    }
}

/// How long a test program holds its slots while others wait for one
/// ([`Admission::pass_long_tests`]).
pub const LONG_TEST: Duration = Duration::from_secs(60);

/// A build: one cargo invocation (its pid) in one target dir.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BuildId {
    pub cargo_pid: u32,
    pub target_dir: PathBuf,
}

impl BuildId {
    /// The build of [`Admission::ticket`]'s tickets of `kind` (tests, and peers' jobs: all of
    /// a machine's remote work is one build).
    fn default_for(kind: Kind) -> BuildId {
        BuildId {
            cargo_pid: 0,
            target_dir: PathBuf::from(match kind {
                Kind::Local => "",
                Kind::Remote => "<remote>",
            }),
        }
    }
}

/// A memory wait as a notice says it: MB needed and free.
pub fn memory_state(need: u64, headroom: u64) -> crate::notice::WaitState {
    let mb = |b: u64| u32::try_from(b >> 20).unwrap_or(u32::MAX);
    crate::notice::WaitState::Memory {
        need_mb: mb(need),
        headroom_mb: mb(headroom),
    }
}

/// A wait for room on a drive as a notice says it: MB free there, compiles running.
pub fn drive_state(free: u64, running: u32) -> crate::notice::WaitState {
    crate::notice::WaitState::DriveFull {
        free_mb: u32::try_from(free >> 20).unwrap_or(u32::MAX),
        running,
    }
}

/// What the admitted compiles are predicted to take beyond what they hold in RAM
/// ([`Inner::outstanding`]), in bytes: all of it, and what counts for one that is small.
#[derive(Clone, Copy, Debug)]
struct Outstanding {
    whole: u64,
    soon: u64,
}

/// What a queued ticket waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOn {
    /// A token (its turn).
    Tokens,
    /// Memory: it is the head, and admitting it would leave less than the reserve. `need` is
    /// its prediction, `headroom` what is free beyond the reserve and what admitted compiles
    /// are predicted to take yet.
    /// `small`: the same for one that is small ([`LARGE`]).
    Memory {
        need: u64,
        headroom: u64,
        small: u64,
    },
    /// Room on the drive it writes to, which has `free` bytes: `running` compiles run there,
    /// all that may at once ([`LowDrive`]).
    Drive { free: u64, running: u32 },
}

/// A drive that runs low, and how many compiles that write to it may run at once, however many
/// slots there are ([`crate::daemon::budget::compiles_on`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LowDrive {
    /// Its device number.
    pub dev: u64,
    pub free: u64,
    /// At least 1.
    pub compiles: u32,
}

/// The pool at a glance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionSummary {
    /// The configured cores.
    pub cores: u32,
    /// The pool now: the cores less [`AdmissionSummary::external`], at least 1.
    pub total: u32,
    /// Slots taken by compiles that run outside mmrc, and by those of a daemon that drains.
    pub external: u32,
    /// Those of them outside mmrc.
    pub outside: u32,
    pub local_in_use: u32,
    pub remote_in_use: u32,
    pub remote_cap: u32,
    /// Slots whose rustc has been stopped for `stopped_for`: in neither `in_use`.
    pub stopped: u32,
    /// Builds with compiles queued or admitted.
    pub builds: u32,
}

/// One queued ticket as `status` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedTicket {
    /// What it compiles ([`Ticket::set_label`]); empty if unnamed.
    pub label: String,
    pub waiting_on: WaitOn,
    /// Its place in the admission order (1 = next), if within the first 10,000.
    pub position: Option<u32>,
}

/// Target dirs whose drive is remembered while one runs low.
const DIRS_KEPT: usize = 4096;

/// Samples this machine's memory (default [`memory::sample`]).
pub type MemProbe = Arc<dyn Fn() -> io::Result<MemSample> + Send + Sync>;

/// How often the pump samples memory while the head waits on it.
pub const MEM_RESAMPLE: Duration = Duration::from_secs(1);
/// SIGTERM to SIGKILL for the rustc of a cargo that died.
pub const KILL_GRACE: Duration = Duration::from_secs(2);
/// A ticket queued this long is aged: every [`AGED_SHARE`]-th admission goes to the oldest
/// aged ticket, so no order rule can starve it.
pub const AGED: Duration = Duration::from_secs(120);
/// Aged tickets get one admission in this many; the others follow the order rules, so under
/// overload (every ticket aged) admission never falls back to global FIFO.
pub const AGED_SHARE: u64 = 4;
/// No request waits in the queue much longer than this: past it, it runs through the fallback
/// cap (`GiveUp(QueueTimeout)`; the safety net against any wait cycle), unless the queue moves:
/// then nothing is stuck, and every fourth admission goes to the oldest. Requests past it leave
/// one per `mem_resample`, the smallest prediction first, and may still be admitted while they
/// wait for their turn.
pub const QUEUE_SAFETY: Duration = Duration::from_secs(600);
/// The queue is stuck once nothing was admitted from it for this long.
pub const STUCK_AFTER: Duration = Duration::from_secs(120);
/// A request that waits on memory is stuck only after this many times as long without any slot
/// taken or given back: the running ones will free the memory, and one run outside admission
/// would take what there isn't, so that they, and all behind them, take longer yet.
const SHORT_OF_MEMORY: u32 = 15;
/// [`Ticket::position`] simulates at most this many admissions.
const POSITION_STEPS: u32 = 10_000;
/// What a build script that ends within a second is taken to need: so little, for so short,
/// that what the reserve keeps free has room for it. Held back with a large compile it would
/// hold back its whole build, whose other units may have a peer to go to.
pub const TRIFLE: u64 = 32 << 20;
/// A rustc that has run this long counts for no more than it may soon take
/// ([`Inner::outstanding`]), whatever it is predicted to need in the end.
pub const SETTLED: Duration = Duration::from_secs(60);
/// The least such a rustc counts for beyond what it holds, up to its prediction.
const SETTLED_LEAST: u64 = 1 << 30;
/// A compile that needs this much runs for many minutes itself: what the running ones are yet to
/// take ([`Inner::outstanding`]) counts for it in full.
const LARGE: u64 = 2 << 30;
/// How many queued tickets are looked at for one small enough to pass a head that waits on
/// memory.
const PASS_LOOKS: usize = 4096;
/// Compile times kept for the ETA, and how many it needs.
const ETA_WINDOW: usize = 100;
const ETA_MIN: usize = 5;
/// The local compiles that ended this long ago at most give the rate the queue moves at
/// ([`Admission::queue_wait`]), once there are [`RATE_MIN`] of them.
const RATE_WINDOW: Duration = Duration::from_secs(60);
const RATE_MIN: usize = 5;

/// How often the lender looks at the loans ([`Lends`]).
pub const LEND_TICK: Duration = Duration::from_millis(50);
/// About how long a token lent to a codegen thread takes to come back once a ticket waits.
const LENT_BACK: Duration = Duration::from_millis(250);
/// Once a ticket has waited this long, the tokens lent to threads are not counted on: their
/// threads would have ended.
const LENT_LATE: Duration = Duration::from_secs(2);
/// Ticks in a row a loan's tokens may sit idle before they are taken back.
const UNUSED_TICKS: u32 = 2;
/// Most ticks a loan whose tokens went unused waits before it is lent to again.
const HOLD_OFF_MAX: u32 = 8;

/// The loans ([`Loan`]) admission looks after: by the slot they belong to.
#[derive(Default)]
struct Lends {
    loans: HashMap<u64, Lent>,
    /// The lender thread runs.
    running: bool,
}

/// One loan and the slots of the tokens lent to it.
struct Lent {
    loan: Loan,
    /// One slot per token lent.
    extra: Vec<SlotGuard>,
    /// How many of `extra` came with the admitted work's grant: those stay with it while they
    /// sit unused, and go back only while a ticket waits.
    granted: usize,
    /// Which loan is lent to first: the larger [`Rank::left`] now first.
    rank: Rank,
    /// When it was made: how far its work has gone.
    since: Instant,
    /// A compile's codegen threads draw on it ([`Admission::lend_token`]).
    codegen: bool,
    /// Ticks in a row it held idle tokens.
    unused: u32,
    /// Ticks left before it may be lent to again, and the next such wait.
    hold_off: u32,
    backoff: u32,
}

/// A loan's rank: the time left on its work's longest chain, ms, as its work runs. Its own
/// work (`own`) counts down as it runs, to nothing; what comes after it (`after`) stays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rank {
    pub own: u64,
    pub after: u64,
}

impl Rank {
    /// A rank that stays `ms`.
    pub fn fixed(ms: u64) -> Rank {
        Rank { own: 0, after: ms }
    }

    /// A compile's: `tail` the time from its start to the end of the longest chain built from
    /// it, `own` the time it compiles; with no `own` the whole tail stays.
    pub fn chain(tail: Option<Duration>, own: Option<Duration>) -> Rank {
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        match (tail.map(ms), own.map(ms)) {
            (Some(t), Some(o)) => Rank {
                own: o.min(t),
                after: t.saturating_sub(o),
            },
            (Some(t), None) => Rank::fixed(t),
            (None, Some(o)) => Rank { own: o, after: 0 },
            (None, None) => Rank::default(),
        }
    }

    /// The time left, ms, `ran` into its work.
    pub fn left(&self, ran: Duration) -> u64 {
        let ran = u64::try_from(ran.as_millis()).unwrap_or(u64::MAX);
        self.after.saturating_add(self.own.saturating_sub(ran))
    }
}

/// One pool of `cores` tokens; `Remote` holders capped at `remote_cap`.
pub struct Admission {
    me: Weak<Admission>,
    inner: Mutex<Inner>,
    /// Set at most once: at the start, or adopted later ([`Admission::adopt_jobserver`]).
    js: OnceLock<Arc<Jobserver>>,
    /// Wakes the pump out of its wait: (the pump's end, everyone else's).
    nudge: Option<(UnixStream, UnixStream)>,
    /// Tickets that waited on memory.
    memory_waits: AtomicU64,
    /// Jobserver rotations because a rustc died ([`Admission::recount`]).
    rotations_on_death: AtomicU64,
    /// Cargos that died with requests here.
    cargo_deaths: AtomicU64,
    /// This machine's memory, with the swap-out rate (the default probe's).
    sampler: Arc<MemSampler>,
    /// Watches slots' rustc for being stopped ([`Admission::set_liveness`]).
    live: OnceLock<LivenessHandle>,
    /// Loans and their lender. Lock order: this, then the admission lock.
    lends: Mutex<Lends>,
    /// Loans in `lends`, read without its lock.
    lent: AtomicUsize,
    /// With the admission lock: [`Inner::changes`] moved, which waiting borrows look for.
    changed: Condvar,
    /// Wakes the lender before its tick (a ticket waits for a token).
    lend_wake: (Mutex<bool>, Condvar),
    /// Compiles' codegen threads draw on loans of their own ([`SlotGuard::codegen_jobserver`]).
    codegen_loans: AtomicBool,
    /// It only drains, and another daemon runs beside it ([`Admission::give_way`]).
    giving_way: AtomicBool,
    /// A drive runs low ([`Inner::low`]), read without the lock.
    any_low: AtomicBool,
}

/// What admission reads the time from ([`Instant::now`]; tests inject one).
type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

impl std::fmt::Debug for Admission {
    /// Without its state: formatting must never wait for the admission lock.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Admission")
    }
}

struct Inner {
    /// The pool: `cores` less `external`, at least 1.
    total: u32,
    /// The configured cores.
    cores: u32,
    /// Slots taken by compiles that run outside mmrc ([`Admission::set_external`]).
    external: u32,
    /// Slots the previous daemon's compiles hold while it drains
    /// ([`Admission::set_predecessor`]).
    predecessor: u32,
    /// Peers' compiles at most: the configured cap, under the power cap when there is one.
    remote_cap: u32,
    remote_cfg: u32,
    power_cap: Option<u32>,
    local: u32,
    remote: u32,
    /// Queued tickets, and admitted ones their owner has not picked up yet.
    waiters: HashMap<u64, Waiter>,
    /// Parked tickets ([`Admission::parked_ticket`]): in `waiters`, never queued; and
    /// whether a slot released here wakes it.
    parked: HashMap<u64, bool>,
    q: Queues,
    /// Admitted compiles (slots held), by ticket id.
    held: HashMap<u64, Held>,
    next: u64,
    /// A pump thread is running.
    pumping: bool,
    /// Parker wakeups so far (tests check that a release wakes one ticket).
    wakeups: u64,
    /// The head ticket, waiting on memory.
    mem_wait: Option<(u64, WaitOn)>,
    /// A ticket could be admitted but for a token in the FIFO.
    token_wait: bool,
    probe: MemProbe,
    /// What a process holds, and how much of it is in swap.
    held_by: fn(crate::sys::Pid) -> Option<(u64, u64)>,
    /// Told what the compiles hold ([`Inner::outstanding`]).
    sampler: Arc<MemSampler>,
    /// The memory reserve in bytes (config `memory_reserve_mb`); `None`: [`memory::reserve`]
    /// of the RAM.
    reserve: Option<u64>,
    mem_resample: Duration,
    kill_grace: Duration,
    /// Wall times of recent local compiles (s), for the ETA.
    compile_secs: VecDeque<f64>,
    /// When local compiles ended, over the last [`RATE_WINDOW`].
    done_at: VecDeque<Instant>,
    /// Slots released, rustcs exited and builds cancelled so far.
    changes: u64,
    /// Cargos with requests here.
    cargos: HashMap<u32, Cargo>,
    clock: Clock,
    order_cache: Option<OrderCache>,
    /// Requests past their queue deadline, waiting for their turn to leave for the fallback
    /// cap: (predicted, id), the smallest first.
    overdue: BTreeSet<(u64, u64)>,
    /// Overdue requests whose turn came while another one looked: they leave at their next
    /// wake.
    released: HashSet<u64>,
    /// When the last overdue request left.
    last_release: Option<Instant>,
    /// When a queued ticket was last admitted, and how long after that the queue is stuck.
    last_admit: Option<Instant>,
    stuck_after: Duration,
    /// When a slot was last taken or given back.
    last_move: Option<Instant>,
    /// The drives that run low ([`Admission::set_low_drives`]).
    low: Vec<LowDrive>,
    /// While there are any: the drive of each target dir compiled into, and of what peers'
    /// compiles write here.
    dirs: HashMap<PathBuf, u64>,
    peers_dir: Option<u64>,
    /// Compiles of this machine on peers now, by target dir ([`Admission::sending`]).
    sent: HashMap<PathBuf, u32>,
}

struct Waiter {
    kind: Kind,
    parker: Arc<Condvar>,
    /// Admitted: its slot is in `held`.
    admitted: bool,
    /// A [`Waker`] asked it to check whether to give up.
    woken: bool,
    /// Its cargo died: it left the queue ([`Admission::cancel_build`]).
    cancelled: bool,
    predicted: u64,
    label: String,
    /// Counted in `memory_waits` already.
    waited_on_memory: bool,
    /// What its slot is for (the memory gate's floor it counts toward).
    used: Use,
    /// Its rank among its build's tickets ([`Admission::ticket_ranked`]).
    rank: u64,
}

/// An admitted compile.
struct Held {
    kind: Kind,
    /// Its build in [`Queues`].
    build: u64,
    predicted: u64,
    /// Its rustc ([`SlotGuard::bind_rustc`]) and that rustc's start time.
    pid: Option<crate::sys::Pid>,
    start: Option<u64>,
    /// When it had its slot, or was bound to its rustc.
    since: Instant,
    /// Its rustc exited ([`SlotGuard::rustc_exited`]).
    exited: bool,
    /// Its rustc leads a flight and is stalled ([`Admission::rustc_stalled`]): it
    /// doesn't count toward the progress floor, until its slot goes or its rustc
    /// moves again while still watched.
    stalled: bool,
    /// What it runs has been stopped for `stopped_for` ([`Admission::slot_stopped`]): it counts
    /// neither in `in_use` (the core-token budget; its token is back in the pool) nor toward
    /// the progress floor, only in the memory gate. Set from the three below, an extra
    /// token's from its owner's.
    stopped: bool,
    /// A test program that runs beside the slots now ([`Admission::pass_long_tests`]): it counts
    /// as a stopped one does, until it ends.
    beside: bool,
    /// It runs a test program, since then.
    test_since: Option<Instant>,
    /// Its rustc is stopped, or gone though no `Exit` came.
    rustc_stopped: bool,
    rustc_gone: bool,
    /// The wrapper that runs its rustc ([`SlotGuard::watch_client`]).
    client: Option<Client>,
    /// The watch of its rustc for being stopped.
    watch: Option<WatchId>,
    /// The session its token came from (`None` without a jobserver).
    session: Option<Session>,
    /// Admitted on an ancestor's grant ([`Admission::borrow`]): no core token, not counted in
    /// use.
    borrowed: bool,
    /// Admitted work (`Admit`) whose grant compiles under it may borrow
    /// ([`SlotGuard::mark_grant`]).
    grant: bool,
    /// Held by admitted work (a build script, a test, rustdoc), not a compile ([`Use::Work`]):
    /// it counts toward no `local_compiles` cap ([`Admission::try_acquire_capped`]).
    work: bool,
    /// An extra token of this other slot ([`Admission::try_acquire_extra`], a loan's): a
    /// thread of work counted already, not a piece of work of its own.
    extra: Option<u64>,
    /// Borrows on its grant waiting for a slot ([`Admission::borrow`]): while any wait, it
    /// waits on them and counts toward no progress floor.
    borrows_waiting: u32,
    /// The daemon signalled its process ([`Admission::cargo_died`]): its exit is a death.
    killed: bool,
    /// The most memory its rustc was seen to hold, at the memory gate's looks.
    rss_seen: AtomicU64,
    /// Admitted past a head that waited on memory ([`Inner::passing`]).
    passed: bool,
}

/// The wrapper of a held slot, watched for being stopped: until its `Started`, and once its
/// rustc is gone until its `Exit`, only it can move the slot on.
struct Client {
    pid: crate::sys::Pid,
    watch: Option<WatchId>,
    stopped: bool,
}

impl Held {
    /// Whether what it waits for is stopped: its rustc while that runs, else its wrapper. Not
    /// once the wrapper sent `Exit`: the rest is the daemon's.
    fn waits_on_stopped(&self) -> bool {
        if self.beside {
            true
        } else if self.exited {
            false
        } else if self.pid.is_some() && !self.rustc_gone {
            self.rustc_stopped
        } else {
            self.client.as_ref().is_some_and(|c| c.stopped)
        }
    }
}

/// A cargo with requests here: watched for its exit while any handler of it runs.
struct Cargo {
    refs: usize,
    /// When it started: another process may get its pid while handlers of it last.
    start: Option<u64>,
    watch: Option<WatchId>,
    dead: bool,
}

/// Why [`Ticket::wait_or_cancel`] left the queue unadmitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gone {
    /// `give_up()` said so.
    GaveUp,
    /// Its cargo died ([`Admission::cancel_build`]).
    Cancelled,
    /// Queued past its deadline ([`Ticket::wait_until`]).
    TimedOut,
}

/// What [`Admission::adopt_jobserver`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Adopt {
    /// Tokens come from the new jobserver from now on.
    Adopted,
    /// Not tried: it has one, can't use one ([`Admission::could_adopt`]), or slots are held.
    NotNow,
    /// The jobserver could not be made: why.
    Failed(String),
}

/// Where the pump stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    /// Nothing can be admitted (no ticket, or no token by count).
    Idle,
    /// The head waits on memory.
    Memory,
    /// The head waits for a token in the FIFO.
    Tokens,
}

/// What a token admits now ([`Inner::next`]).
#[derive(Default)]
struct Next {
    /// The ticket it admits.
    admit: Option<u64>,
    /// That one passes the head ([`Inner::passing`]).
    passes: bool,
    /// The head, waiting on memory.
    held: Option<(u64, WaitOn)>,
}

/// The queues: per build, with indexes so head, unqueue and boost take O(log n) amortized steps
/// (the ordered sets), not a scan of the queue.
#[derive(Clone, Default)]
struct Queues {
    /// Queued tickets: (build, kind).
    live: HashMap<u64, (u64, Kind)>,
    builds: HashMap<u64, Build>,
    by_id: HashMap<BuildId, u64>,
    next_build: u64,
    /// Boosted queued tickets, by sequence number.
    boosted: BTreeSet<u64>,
    /// Queued tickets put first ([`Queues::prefer`]): the most work after them first, then the
    /// order they came; and the first part of each one's key there.
    preferred: BTreeSet<(std::cmp::Reverse<u64>, u64)>,
    preferred_rank: HashMap<u64, u64>,
    /// Queued tickets of admitted work ([`Use::Work`]), by sequence number.
    work: BTreeSet<u64>,
    /// The ticket of each build whose only outstanding request it is.
    singles: BTreeSet<u64>,
    /// Builds with tickets queued, in round-robin order: (admitted before, last admission or
    /// else oldest ticket, build).
    rr: BTreeSet<(bool, u64, u64)>,
    /// Admissions so far (orders `last_admit`).
    admits: u64,
    /// The aged ticket the memory or the room on its drive that comes free is saved for
    /// ([`Queues::save_for`]).
    saved: Option<u64>,
    /// Queued tickets with when they were queued, oldest first, local and remote apart (so the
    /// oldest admissible one is a front); entries no longer queued are skipped lazily.
    fifo_local: VecDeque<(u64, Instant)>,
    fifo_remote: VecDeque<(u64, Instant)>,
    /// Bumped by every change of what [`Queues::order`] would say (all go through `refresh`
    /// or `boost`): [`OrderCache`] keys on it.
    generation: u64,
    /// Queue operation steps (`queue_ops_linear`).
    #[cfg(test)]
    steps: Cell<u64>,
    /// Simulations of the order (`notices_simulate_once_per_queue_change`).
    #[cfg(test)]
    orders: Cell<u64>,
}

#[derive(Clone)]
struct Build {
    id: BuildId,
    remote: bool,
    /// Its queued tickets in order: the most work after them first (their rank), then the
    /// order they came; entries no longer queued are skipped lazily.
    queue: BTreeSet<(std::cmp::Reverse<u64>, u64)>,
    queued: u32,
    admitted: u32,
    last_admit: Option<u64>,
    /// Its keys in `singles` and `rr`.
    single: Option<u64>,
    rr_key: Option<(bool, u64, u64)>,
}

impl Queues {
    /// One unit of queue work: a head candidate looked at, a deque entry pushed or popped.
    fn step(&self) {
        #[cfg(test)]
        self.steps.set(self.steps.get() + 1);
    }

    fn build_index(&mut self, id: &BuildId, remote: bool) -> u64 {
        if let Some(&b) = self.by_id.get(id) {
            return b;
        }
        let b = self.next_build;
        self.next_build += 1;
        self.by_id.insert(id.clone(), b);
        self.builds.insert(
            b,
            Build {
                id: id.clone(),
                remote,
                queue: BTreeSet::new(),
                queued: 0,
                admitted: 0,
                last_admit: None,
                single: None,
                rr_key: None,
            },
        );
        b
    }

    fn push(&mut self, t: u64, b: u64, kind: Kind, at: Instant, used: Use, rank: u64) {
        self.step();
        self.live.insert(t, (b, kind));
        if used.is_work() {
            self.work.insert(t);
        }
        match kind {
            Kind::Local => self.fifo_local.push_back((t, at)),
            Kind::Remote => self.fifo_remote.push_back((t, at)),
        }
        let build = self.builds.get_mut(&b).expect("build");
        build.queue.insert((std::cmp::Reverse(rank), t));
        build.queued += 1;
        self.refresh(b);
    }

    /// Take queued ticket `t` out of the queues; its build.
    fn remove(&mut self, t: u64) -> Option<u64> {
        self.unqueue(t, false)
    }

    /// Take queued ticket `t` out of the queues as admitted; its build.
    fn take(&mut self, t: u64) -> Option<u64> {
        self.unqueue(t, true)
    }

    fn unqueue(&mut self, t: u64, admit: bool) -> Option<u64> {
        let (b, kind) = self.live.remove(&t)?;
        self.boosted.remove(&t);
        self.unprefer(t);
        self.saved = self.saved.filter(|s| *s != t);
        self.work.remove(&t);
        let fifo = match kind {
            Kind::Local => &mut self.fifo_local,
            Kind::Remote => &mut self.fifo_remote,
        };
        let mut popped = 0;
        while let Some(&(f, _)) = fifo.front() {
            if self.live.contains_key(&f) {
                break;
            }
            popped += 1;
            fifo.pop_front();
        }
        let n = self.admits;
        let build = self.builds.get_mut(&b).expect("build");
        build.queued -= 1;
        while let Some(&(_, f)) = build.queue.first() {
            if self.live.contains_key(&f) {
                break;
            }
            popped += 1;
            build.queue.pop_first();
        }
        if admit {
            build.admitted += 1;
            build.last_admit = Some(n);
            self.admits += 1;
        }
        self.refresh(b);
        for _ in 0..popped {
            self.step();
        }
        Some(b)
    }

    /// A compile of build `b` admitted without queueing.
    fn admitted(&mut self, b: u64) {
        let n = self.admits;
        self.admits += 1;
        let build = self.builds.get_mut(&b).expect("build");
        build.admitted += 1;
        build.last_admit = Some(n);
        self.refresh(b);
    }

    fn released(&mut self, b: u64) {
        if let Some(build) = self.builds.get_mut(&b) {
            build.admitted = build.admitted.saturating_sub(1);
            self.refresh(b);
        }
    }

    fn boost(&mut self, t: u64) {
        if self.live.contains_key(&t) && self.boosted.insert(t) {
            self.generation += 1;
        }
    }

    /// Put queued ticket `t` first, with `rank` ms of work after it.
    fn prefer(&mut self, t: u64, rank: u64) {
        if self.live.contains_key(&t) && !self.preferred_rank.contains_key(&t) {
            self.preferred_rank.insert(t, rank);
            self.preferred.insert((std::cmp::Reverse(rank), t));
            self.generation += 1;
        }
    }

    /// End [`Queues::prefer`] for ticket `t`.
    fn unprefer(&mut self, t: u64) {
        if let Some(rank) = self.preferred_rank.remove(&t) {
            self.preferred.remove(&(std::cmp::Reverse(rank), t));
            self.generation += 1;
        }
    }

    /// Re-index build `b` after a change (and forget it once nothing of it is left).
    fn refresh(&mut self, b: u64) {
        self.generation += 1;
        let build = self.builds.get_mut(&b).expect("build");
        if let Some(t) = build.single.take() {
            self.singles.remove(&t);
        }
        if let Some(k) = build.rr_key.take() {
            self.rr.remove(&k);
        }
        if build.queued > 0 {
            let front = build.queue.first().expect("a queued ticket").1;
            let key = match build.last_admit {
                None => (false, front, b),
                Some(n) => (true, n, b),
            };
            self.rr.insert(key);
            build.rr_key = Some(key);
            if build.queued == 1 && build.admitted == 0 {
                self.singles.insert(front);
                build.single = Some(front);
            }
        } else if build.admitted == 0 {
            let id = build.id.clone();
            self.builds.remove(&b);
            self.by_id.remove(&id);
        }
    }

    /// The ticket to admit next at `now` (see the module doc); a `Remote` one only if
    /// `remote_ok`.
    fn head(&self, remote_ok: bool, now: Instant) -> Option<u64> {
        let ok = |t: &u64| {
            self.step();
            remote_ok || self.live[t].1 == Kind::Local
        };
        if let Some(t) = self.saved.filter(|t| ok(t)) {
            return Some(t);
        }
        if self.admits % AGED_SHARE == AGED_SHARE - 1 {
            if let Some(t) = self.aged_turn(remote_ok, now) {
                return Some(t);
            }
        } else if let Some(&(_, t)) = self.preferred.iter().find(|(_, t)| ok(t)) {
            return Some(t);
        }
        if let Some(&t) = self.boosted.iter().find(|t| ok(t)) {
            return Some(t);
        }
        if let Some(&t) = self.singles.iter().find(|t| ok(t)) {
            return Some(t);
        }
        self.rr.iter().find_map(|&(_, _, b)| {
            self.step();
            let build = &self.builds[&b];
            (remote_ok || !build.remote)
                .then(|| build.queue.first().map(|&(_, t)| t))
                .flatten()
        })
    }

    /// The oldest aged ticket, if it is its turn: every [`AGED_SHARE`]-th admission (each fifo's
    /// front is queued: see `unqueue`).
    fn aged_turn(&self, remote_ok: bool, now: Instant) -> Option<u64> {
        if self.admits % AGED_SHARE != AGED_SHARE - 1 {
            return None;
        }
        let aged = |f: &VecDeque<(u64, Instant)>| {
            f.front()
                .filter(|(_, at)| now.saturating_duration_since(*at) >= AGED)
                .copied()
        };
        let remote = aged(&self.fifo_remote).filter(|_| remote_ok);
        match (aged(&self.fifo_local), remote) {
            (Some((l, la)), Some((r, ra))) => Some(if ra < la { r } else { l }),
            (l, r) => l.or(r).map(|(t, _)| t),
        }
    }

    /// Queued ticket `t` had its turn as the oldest and there was no memory for it, or no room on
    /// its drive: it stays the head until it goes in. Its turn would else go to a small one that passes it, and the
    /// memory and the place that come free next to whichever ticket is the head then, again and
    /// again (seen: over half an hour, for a compile no peer could take).
    fn save_for(&mut self, t: u64) {
        if self.live.contains_key(&t) && self.saved.replace(t) != Some(t) {
            self.generation += 1;
        }
    }

    /// How many tickets go before the next one of build `id`, the builds taking turns.
    fn before_next(&self, id: &BuildId) -> usize {
        let b = self.by_id.get(id);
        let own = b.and_then(|b| self.builds.get(b)).map_or(0, |b| b.queued);
        let others = (self.builds.iter())
            .filter(|(i, _)| Some(*i) != b)
            .map(|(_, o)| o.queued.min(own + 1) as usize)
            .sum::<usize>();
        own as usize + others
    }

    /// The first queued ticket for `used`, by when it was queued (a `Remote` one only if
    /// `remote_ok`): what goes in on that use's floor while the head waits on memory.
    fn first_of(&self, used: Use, remote_ok: bool) -> Option<u64> {
        match used {
            Use::Work | Use::Test => self.work.first().copied(),
            Use::Compile => {
                let local = self.fifo_local.iter().map(|&(t, _)| t).find(|t| {
                    self.step();
                    self.live.contains_key(t) && !self.work.contains(t)
                });
                let remote = self
                    .fifo_remote
                    .front()
                    .map(|&(t, _)| t)
                    .filter(|_| remote_ok);
                match (local, remote) {
                    (Some(l), Some(r)) => Some(l.min(r)),
                    (l, r) => l.or(r),
                }
            }
        }
    }

    /// The first queued ticket that `fits` (a `Remote` one only if `remote_ok`): those put first,
    /// the boosted,
    /// then build by build in round-robin order, [`PASS_LOOKS`] of them at most.
    fn fitting(&self, remote_ok: bool, fits: impl Fn(u64) -> bool) -> Option<u64> {
        let queued = (self.rr.iter())
            .flat_map(|(_, _, b)| self.builds[b].queue.iter())
            .map(|&(_, t)| t);
        let first = self.preferred.iter().map(|&(_, t)| t);
        (first.chain(self.boosted.iter().copied()).chain(queued))
            .take(PASS_LOOKS)
            .inspect(|_| self.step())
            .filter(|t| (self.live.get(t)).is_some_and(|l| remote_ok || l.1 == Kind::Local))
            .find(|&t| fits(t))
    }

    /// When the next queued ticket turns aged after `now` (the order may change then though
    /// the queues don't); `None` if none will.
    fn next_aging(&self, now: Instant) -> Option<Instant> {
        self.fifo_local
            .iter()
            .chain(&self.fifo_remote)
            .filter(|(t, _)| self.live.contains_key(t))
            .filter_map(|(_, at)| at.checked_add(AGED))
            .filter(|&aged| aged > now)
            .min()
    }

    /// The queued tickets in the order they would be admitted at `now`, at most `limit` of
    /// them.
    fn order(&self, limit: u32, now: Instant) -> Vec<u64> {
        #[cfg(test)]
        self.orders.set(self.orders.get() + 1);
        let mut sim = self.clone();
        let mut out = Vec::new();
        while out.len() < limit as usize {
            let Some(t) = sim.head(true, now) else { break };
            sim.take(t);
            out.push(t);
        }
        out
    }
}

/// The simulated admission order that notices and `status` read: one
/// simulation per change of the queues, not one per notice (each costs O(queue), so a
/// notice per queued ticket cost O(queue²) on the heartbeat thread). It is exactly what a
/// new simulation would say: it is kept only while the queues' generation is the same and no
/// queued ticket has turned aged since (the only time-dependent rule).
struct OrderCache {
    generation: u64,
    /// When it was made, and when the next ticket turns aged (`None`: none will).
    from: Instant,
    until: Option<Instant>,
    order: Arc<Vec<u64>>,
    /// Each ticket's index in `order`.
    index: HashMap<u64, u32>,
}

impl Inner {
    /// [`Queues::order`] of the first [`POSITION_STEPS`] at the clock's now, simulated again
    /// only if the queues changed or a ticket aged since the last time ([`OrderCache`]).
    fn order_cached(&mut self) -> &OrderCache {
        let now = (self.clock)();
        let fresh = self.order_cache.as_ref().is_some_and(|c| {
            c.generation == self.q.generation && now >= c.from && c.until.is_none_or(|u| now < u)
        });
        if !fresh {
            let order = self.q.order(POSITION_STEPS, now);
            let index = order
                .iter()
                .enumerate()
                .map(|(i, &t)| (t, u32::try_from(i).unwrap_or(u32::MAX)))
                .collect();
            self.order_cache = Some(OrderCache {
                generation: self.q.generation,
                from: now,
                until: self.q.next_aging(now),
                order: Arc::new(order),
                index,
            });
        }
        self.order_cache.as_ref().expect("made above")
    }

    fn in_use(&self) -> u32 {
        self.local + self.remote
    }

    /// Every parked ticket checks its `give_up` again, or (`released`: a slot was) those that
    /// may take a slot here.
    fn wake_parked(&mut self, released: bool) {
        for (id, on_release) in &self.parked {
            if released && !on_release {
                continue;
            }
            if let Some(w) = self.waiters.get_mut(id) {
                w.woken = true;
                w.parker.notify_one();
            }
        }
    }

    fn admissible(&self, kind: Kind) -> bool {
        self.in_use() < self.total && (kind == Kind::Local || self.remote < self.remote_cap)
    }

    /// The ticket to admit next, if a token would admit it.
    fn head(&self) -> Option<u64> {
        if self.in_use() >= self.total {
            return None;
        }
        self.q.head(self.remote < self.remote_cap, (self.clock)())
    }

    /// What a token admits now: the head, unless (`gated`) it must wait on memory; then the
    /// first ticket of the other use, if the gate lets that one in (its own floor has room),
    /// else one small enough to pass the head ([`Inner::passing`]). A head that waits for its
    /// drive ([`Inner::drive_gate`]) is passed by the first ticket that waits for neither.
    fn next(&self, gated: bool) -> Next {
        let Some(id) = self.head() else {
            return Next::default();
        };
        let w = &self.waiters[&id];
        let full = self.full_drives();
        let Some(wait) = gated
            .then(|| self.memory_gate(w.predicted, w.used))
            .flatten()
        else {
            let Some(wait) = self.ticket_waits(&full, id) else {
                return Next {
                    admit: Some(id),
                    ..Next::default()
                };
            };
            // The first that waits for no drive, then: looking at the memory of each would read
            // that of every compile running each time.
            let admit = (self.q)
                .fitting(self.remote < self.remote_cap, |t| {
                    self.ticket_waits(&full, t).is_none()
                })
                .filter(|t| {
                    let o = &self.waiters[t];
                    !gated || self.memory_gate(o.predicted, o.used).is_none()
                });
            return Next {
                admit,
                passes: false,
                held: Some((id, wait)),
            };
        };
        let other = match w.used {
            Use::Compile => Use::Work,
            Use::Work | Use::Test => Use::Compile,
        };
        let admit = (self.moving_for(other) < self.floor())
            .then(|| self.q.first_of(other, self.remote < self.remote_cap))
            .flatten()
            .filter(|t| {
                let o = &self.waiters[t];
                self.memory_gate(o.predicted, o.used).is_none()
                    && self.ticket_waits(&full, *t).is_none()
            });
        let passer = match admit {
            None => self.passing(wait, &full),
            Some(_) => None,
        };
        Next {
            admit: admit.or(passer),
            passes: passer.is_some(),
            held: Some((id, wait)),
        }
    }

    /// The ticket to admit past a head that waits as `wait`: the first, in about the queue's
    /// order, that fits the memory there is; under pressure only one of at most [`TRIFLE`].
    ///
    /// It can't starve the head: once the head would fit but for the compiles that passed it,
    /// no more pass, so it waits for those running then at most; and they fill no progress
    /// floor, so one that never fits still goes in as the others end. That holds for a ticket
    /// that stays the head, as the oldest does ([`Queues::save_for`]).
    fn passing(&self, wait: WaitOn, full: &[(LowDrive, u32)]) -> Option<u64> {
        let room = self.room_to_pass(wait).unwrap_or(0).max(TRIFLE);
        self.q
            .fitting(self.remote < self.remote_cap, |t| {
                self.waiters[&t].predicted <= room && self.ticket_waits(full, t).is_none()
            })
            .filter(|t| {
                let w = &self.waiters[t];
                self.memory_gate(w.predicted, w.used).is_none()
            })
    }

    /// The most memory a ticket may need to pass a head that waits as `wait`; `None` while none
    /// may ([`Inner::passing`]).
    fn room_to_pass(&self, wait: WaitOn) -> Option<u64> {
        let WaitOn::Memory {
            need,
            headroom,
            small,
        } = wait
        else {
            return None;
        };
        let passed: u64 = (self.held.values())
            .filter(|h| h.passed && !h.exited)
            .map(|h| h.predicted)
            .sum();
        (headroom.saturating_add(passed) < need).then_some(headroom.max(small.min(LARGE - 1)))
    }

    /// What a ticket predicted to need `predicted` bytes waits on when that is too much to pass
    /// the head, which waits on memory: memory for itself. `None` if it could pass.
    fn waits_with_head(&self, predicted: u64) -> Option<WaitOn> {
        let (_, wait) = self.mem_wait?;
        let WaitOn::Memory {
            headroom, small, ..
        } = wait
        else {
            return None;
        };
        let room = self.room_to_pass(wait).unwrap_or(0).max(TRIFLE);
        (predicted > room).then_some(WaitOn::Memory {
            need: predicted,
            headroom,
            small,
        })
    }

    /// What queued ticket `t` waits on.
    fn waits_on(&self, full: &[(LowDrive, u32)], t: u64) -> WaitOn {
        match self.mem_wait {
            Some((id, w)) if id == t => w,
            _ => (self.waiters.get(&t))
                .and_then(|w| self.waits_with_head(w.predicted))
                .or_else(|| self.ticket_waits(full, t))
                .unwrap_or(WaitOn::Tokens),
        }
    }

    /// Whether a request of `build` (`None`: of any drive) for `used`, predicted to need
    /// `predicted` bytes, goes in now by count, memory (`gated`: memory may hold it back) and its drive, no ticket before it:
    /// none could take the token, or all wait on memory and it is small enough to pass them, or
    /// for their drives. `Some(true)`: it passes a head that waits on memory.
    fn enters(
        &self,
        build: Option<&BuildId>,
        predicted: u64,
        used: Use,
        gated: bool,
    ) -> Option<bool> {
        if build.is_some_and(|b| self.build_waits(b, used).is_some()) {
            return None;
        }
        let passes = if self.head().is_none() {
            false
        } else {
            let next = self.next(gated);
            let (_, wait) = next.held.filter(|_| next.admit.is_none())?;
            let on_drive = matches!(wait, WaitOn::Drive { .. });
            if on_drive && build.is_none() {
                return None;
            }
            if !on_drive && predicted > self.room_to_pass(wait).unwrap_or(0).max(TRIFLE) {
                return None;
            }
            !on_drive
        };
        let fits = !gated || self.memory_gate(predicted, used).is_none();
        fits.then_some(passes)
    }

    /// Local tokens held by compiles: `local` less those of admitted work.
    fn local_compiles(&self) -> u32 {
        let work = self
            .held
            .values()
            .filter(|h| h.work && h.kind == Kind::Local && !h.stopped && !h.borrowed)
            .count();
        self.local
            .saturating_sub(u32::try_from(work).unwrap_or(u32::MAX))
    }

    fn count(&mut self, kind: Kind) -> &mut u32 {
        match kind {
            Kind::Local => &mut self.local,
            Kind::Remote => &mut self.remote,
        }
    }

    /// Record admitted slot `id` (of `build`, counted admitted there) for `used` with its
    /// token.
    fn hold(
        &mut self,
        id: u64,
        kind: Kind,
        build: u64,
        predicted: u64,
        session: Option<Session>,
        used: Use,
    ) {
        *self.count(kind) += 1;
        self.hold_entry(id, kind, build, predicted, session, false, used);
    }

    /// The `held` entry of slot `id` for `used` with its token's `session` (`borrowed`: on a
    /// grant, uncounted, no token).
    #[allow(clippy::too_many_arguments)]
    fn hold_entry(
        &mut self,
        id: u64,
        kind: Kind,
        build: u64,
        predicted: u64,
        session: Option<Session>,
        borrowed: bool,
        used: Use,
    ) {
        let since = (self.clock)();
        self.last_move = Some(Instant::now());
        self.held.insert(
            id,
            Held {
                kind,
                build,
                predicted,
                pid: None,
                start: None,
                since,
                exited: false,
                stalled: false,
                stopped: false,
                beside: false,
                test_since: (used == Use::Test).then(|| (self.clock)()),
                rustc_stopped: false,
                rustc_gone: false,
                client: None,
                watch: None,
                session,
                borrowed,
                grant: false,
                work: used.is_work(),
                extra: None,
                borrows_waiting: 0,
                killed: false,
                rss_seen: AtomicU64::new(0),
                passed: false,
            },
        );
    }

    /// The `--jobserver-auth=` value of held slot `id`'s token.
    fn auth(&self, id: u64) -> Option<String> {
        let h = self.held.get(&id)?;
        h.session.as_ref().map(|s| s.auth().to_string())
    }

    /// Admit queued ticket `id` with its token and wake it (`passes`: past the head).
    fn admit(&mut self, id: u64, session: Option<Session>, passes: bool) {
        let build = self.q.take(id).expect("queued ticket");
        let w = self.waiters.get_mut(&id).expect("queued ticket");
        w.admitted = true;
        let (kind, predicted, parker, used) = (w.kind, w.predicted, w.parker.clone(), w.used);
        self.hold(id, kind, build, predicted, session, used);
        if let Some(h) = self.held.get_mut(&id) {
            h.passed = passes;
        }
        self.wakeups += 1;
        self.last_admit = Some(Instant::now());
        parker.notify_one();
    }

    /// What admitted compiles are predicted to need beyond what they hold: Σ max(0,
    /// predicted − the most their rustc held) over those bound to a running one; an unbound one
    /// counts at its prediction, one whose rustc exited at nothing.
    ///
    /// One that ran for [`SETTLED`] counts for at most as much again as it held: the most memory
    /// is taken at the end, which for a large optimized program is many minutes away. What
    /// starts now has mostly ended by then, and as it grows so does what it counts for.
    /// (Seen: two that held 2 GiB together counted for 23 more over ten minutes, and 80
    /// compiles waited at 4 of 18 slots.) What the kernel compressed or swapped out of it left
    /// its resident size, but is no growth still to come: so the most it held, not what it holds.
    ///
    /// That holds for one that is small. One that needs [`LARGE`] or more is still there when
    /// they grow: for it all that is predicted counts (seen: twelve release builds let in while
    /// each held a GiB or two, which then took 4 to 17 each on a machine of 64, 40 minutes each).
    ///
    /// On Linux, what went to swap of a running one is owed too: the RAM that freed looks
    /// available, and it is filled by letting more in, whose memory goes to swap in turn (seen: 30
    /// compiles with 14 GiB of theirs in swap, 29 of 31 GiB of it full, and 16 of 62 GiB
    /// "available"). All of it for a large one; half for a small one, as part of it is never
    /// looked at again.
    fn outstanding(&self) -> Outstanding {
        let now = (self.clock)();
        let (mut whole, mut left, mut held) = (0, 0, 0);
        for h in self.held.values().filter(|h| !h.exited) {
            let Some(pid) = h.pid else {
                left += h.predicted;
                whole += h.predicted;
                continue;
            };
            let (rss, swapped) = (self.held_by)(pid).unwrap_or((0, 0));
            whole += swapped;
            left += swapped / 2;
            let most = h.rss_seen.fetch_max(rss, Ordering::Relaxed).max(rss);
            held += rss;
            let more = h.predicted.saturating_sub(most);
            whole += more;
            let settled = now.saturating_duration_since(h.since) >= SETTLED;
            left += match settled {
                true => more.min(most.max(SETTLED_LEAST)),
                false => more,
            };
        }
        self.sampler.set_compiles(held);
        Outstanding { whole, soon: left }
    }

    /// Compiles admitted whatever the memory headroom, unless pressure is critical: max(2,
    /// cores ÷ 8), and as many pieces of admitted work. A compile that hangs, a slot held for
    /// a stopped rustc, or work that runs for minutes can't stop all progress.
    fn floor(&self) -> u32 {
        (self.total / 8).max(2)
    }

    /// Admitted work that counts toward its floor: each piece of work (not its extra tokens)
    /// whose process may still run, neither stopped nor stalled (borrowed: nor exited).
    fn moving_work(&self) -> u32 {
        let n = self
            .held
            .values()
            .filter(|h| h.work && h.extra.is_none() && !h.stopped && !h.stalled)
            .filter(|h| !(h.borrowed && h.exited))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Slots of admitted work that [`Inner::moving`] counts: each piece and its extra tokens.
    fn moving_work_slots(&self) -> u32 {
        let n = self
            .held
            .values()
            .filter(|h| h.work && !h.stopped && !h.stalled)
            .filter(|h| !(h.borrowed && h.exited))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// What counts toward the progress floor of `used`: compiles moving, or pieces of work,
    /// but for those waiting on a borrow of their own grant and those that passed the head.
    fn moving_for(&self, used: Use) -> u32 {
        let moving = match used {
            Use::Compile => self.moving().saturating_sub(self.moving_work_slots()),
            Use::Work | Use::Test => self.moving_work(),
        };
        moving
            .saturating_sub(self.waiting_on_borrows(used))
            .saturating_sub(self.passers_moving(used))
    }

    /// Holders of `used` that [`Inner::moving_for`] would count and that passed a head waiting
    /// on memory: were they to fill the floor, that head could wait behind a stream of them.
    fn passers_moving(&self, used: Use) -> u32 {
        let n = (self.held.values())
            .filter(|h| h.passed && h.work == used.is_work())
            .filter(|h| !h.stopped && !h.stalled && h.borrows_waiting == 0)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Holders of `used` that [`Inner::moving_for`] would count and that wait on a borrow of
    /// their grant ([`Held::borrows_waiting`]).
    fn waiting_on_borrows(&self, used: Use) -> u32 {
        let n = self
            .held
            .values()
            .filter(|h| h.borrows_waiting > 0 && h.work == used.is_work())
            .filter(|h| h.extra.is_none() && !h.stopped && !h.stalled)
            .filter(|h| !(h.borrowed && h.exited))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Count one more (`by` 1) or one fewer (`by` -1) borrow waiting on `lender`'s grant.
    fn borrow_waits(&mut self, lender: Option<u64>, by: i32) {
        if let Some(h) = lender.and_then(|id| self.held.get_mut(&id)) {
            h.borrows_waiting = h.borrows_waiting.saturating_add_signed(by);
        }
    }

    /// Borrowed slots (on a grant) whose rustc moves: neither stopped, exited nor stalled. In no
    /// `in_use` count, they still take memory, so the memory gate's floor counts them.
    fn borrowed_running(&self) -> u32 {
        let n = self
            .held
            .values()
            .filter(|h| h.borrowed && !h.stopped && !h.exited && !h.stalled)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Admitted compiles that count toward the progress floor: all in use but those whose
    /// rustc leads a flight and is stalled, which make no progress, plus
    /// the borrowed ones moving. Stopped ones aren't in use.
    fn moving(&self) -> u32 {
        let stalled = self
            .held
            .values()
            .filter(|h| h.stalled && !h.stopped && !h.borrowed)
            .count();
        self.in_use()
            .saturating_sub(u32::try_from(stalled).unwrap_or(u32::MAX))
            .saturating_add(self.borrowed_running())
    }

    /// The memory no compile is admitted into, on a machine of `physical` bytes.
    fn reserve(&self, physical: u64) -> u64 {
        self.reserve.unwrap_or_else(|| memory::reserve(physical))
    }

    /// Whether every slot held is stopped, exited on a grant, or waits on a borrow of its own
    /// grant (its extra tokens with it): held back too, that borrow would wait for its waiter.
    fn nothing_runs(&self) -> bool {
        let waits = |h: &Held| h.borrows_waiting > 0;
        self.held.values().all(|h| {
            h.stopped
                || h.borrowed && h.exited
                || waits(h)
                || (h.extra.and_then(|o| self.held.get(&o))).is_some_and(waits)
        })
    }

    /// Whether a slot for `used` predicted to need `predicted` bytes must wait on memory now.
    fn memory_gate(&self, predicted: u64, used: Use) -> Option<WaitOn> {
        // Nothing running (stopped compiles aside, and work that waits on a borrow of its own),
        // borrowed ones included: never held back. Stopped ones still count in `outstanding`.
        if self.nothing_runs() {
            return None;
        }
        // Memory that can't be read never holds a compile back.
        let outstanding = self.outstanding();
        let s = (self.probe)().ok()?;
        let (moves, trifle) = (self.moving_for(used) < self.floor(), predicted <= TRIFLE);
        if (moves || trifle) && s.pressure < Pressure::Critical {
            return None;
        }
        let left = s.available.saturating_sub(self.reserve(s.physical));
        let headroom = left.saturating_sub(outstanding.whole);
        let small = left.saturating_sub(outstanding.soon);
        let room = if predicted < LARGE { small } else { headroom };
        (s.pressure >= Pressure::Warn || room < predicted).then_some(WaitOn::Memory {
            need: predicted,
            headroom,
            small,
        })
    }

    /// The drive that build `id` (`remote`: a peer's) writes to, if it runs low.
    fn drive_of(&self, id: &BuildId, remote: bool) -> Option<LowDrive> {
        if self.low.is_empty() {
            return None;
        }
        let dev = match remote {
            true => self.peers_dir?,
            false => *self.dirs.get(&id.target_dir)?,
        };
        self.low.iter().find(|l| l.dev == dev).copied()
    }

    /// The low drives that take no more compiles now, each with those running there. One that is
    /// stopped or stalled counts for none, as for the progress floor: it may never end.
    fn full_drives(&self) -> Vec<(LowDrive, u32)> {
        if self.low.is_empty() {
            return Vec::new();
        }
        let on: Vec<u64> = (self.held.values())
            .filter(|h| !h.work && !h.stopped && !h.stalled && !(h.borrowed && h.exited))
            .filter_map(|h| self.q.builds.get(&h.build))
            .filter_map(|b| self.drive_of(&b.id, b.remote))
            .map(|d| d.dev)
            .collect();
        let running = |l: &LowDrive| on.iter().filter(|d| **d == l.dev).count();
        (self.low.iter())
            .map(|l| (*l, u32::try_from(running(l)).unwrap_or(u32::MAX)))
            .filter(|(l, n)| *n >= l.compiles.max(1))
            .collect()
    }

    /// Whether a slot for `used` on `drive` ([`Inner::drive_of`]) must wait for room there,
    /// the drives in `full` ([`Inner::full_drives`]) having none.
    fn drive_gate(full: &[(LowDrive, u32)], drive: Option<LowDrive>, used: Use) -> Option<WaitOn> {
        let low = drive.filter(|_| used == Use::Compile)?;
        (full.iter())
            .find(|(l, _)| l.dev == low.dev)
            .map(|&(l, running)| WaitOn::Drive {
                free: l.free,
                running,
            })
    }

    /// [`Inner::drive_gate`] of a compile of local build `id`.
    fn build_waits(&self, id: &BuildId, used: Use) -> Option<WaitOn> {
        Inner::drive_gate(&self.full_drives(), self.drive_of(id, false), used)
    }

    /// [`Inner::drive_gate`] of queued ticket `t`.
    fn ticket_waits(&self, full: &[(LowDrive, u32)], t: u64) -> Option<WaitOn> {
        if full.is_empty() {
            return None;
        }
        let b = self.q.builds.get(&self.q.live.get(&t)?.0)?;
        Inner::drive_gate(
            full,
            self.drive_of(&b.id, b.remote),
            self.waiters.get(&t)?.used,
        )
    }

    /// Ticket `id`'s (k, n, eta): see [`Ticket::position`].
    fn position(&mut self, id: u64) -> (u32, u32, Option<u32>) {
        let n = u32::try_from(self.q.live.len()).unwrap_or(u32::MAX);
        if !self.q.live.contains_key(&id) {
            return (0, n, Some(0));
        }
        match self.order_cached().index.get(&id).copied() {
            Some(i) => {
                let k = i.saturating_add(1);
                (k, n, self.eta(k))
            }
            None => (n, n, None),
        }
    }

    /// Builds with compiles queued or admitted.
    fn builds_active(&self) -> u32 {
        let n = self
            .q
            .builds
            .values()
            .filter(|b| b.queued + b.admitted > 0)
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Forget the compile ends older than [`RATE_WINDOW`] at `now`.
    fn prune_done(&mut self, now: Instant) {
        while (self.done_at.front())
            .is_some_and(|&t| now.saturating_duration_since(t) > RATE_WINDOW)
        {
            self.done_at.pop_front();
        }
    }

    /// ⌈k × mean compile time ÷ cores⌉, once 5 compiles were timed.
    fn eta(&self, k: u32) -> Option<u32> {
        if self.compile_secs.len() < ETA_MIN {
            return None;
        }
        let mean = self.compile_secs.iter().sum::<f64>() / self.compile_secs.len() as f64;
        Some((f64::from(k) * mean / f64::from(self.total.max(1))).ceil() as u32)
    }

    /// Request `id`, predicted to need `predicted`, is past its queue deadline at `now`: `Ok`
    /// once it may leave for the fallback cap, else `Err(when to look again)`. Overdue requests
    /// leave one per `mem_resample`, the smallest prediction first, so those that queued
    /// together never all run outside admission at once.
    ///
    /// One in the queue stays while the queue moves: under more load than the machine can take
    /// in that time, compiles run beside the full pool would only slow it further. So does one
    /// (`used`) that waits on memory while slots change hands ([`SHORT_OF_MEMORY`]).
    fn overdue_turn(
        &mut self,
        id: u64,
        predicted: u64,
        used: Use,
        now: Instant,
    ) -> Result<(), Instant> {
        if self.released.remove(&id) {
            return Ok(());
        }
        if self.q.live.contains_key(&id)
            && let Some(stuck) = self.last_admit.map(|t| t + self.stuck_after)
            && now < stuck
        {
            return Err(stuck);
        }
        if let Some(stuck) = (self.last_move).map(|t| t + self.stuck_after * SHORT_OF_MEMORY)
            && now < stuck
            && self.memory_gate(predicted, used).is_some()
        {
            // Memory may be there sooner, and another reason to wait then.
            let again = (self.stuck_after / 8).max(self.mem_resample);
            return Err(stuck.min(now + again));
        }
        self.overdue.insert((predicted, id));
        // Outside admission nothing counts what it writes: on a drive that runs low no more
        // than one leaves in the time after which the queue is stuck.
        let spacing = match self.ticket_waits(&self.full_drives(), id) {
            Some(_) => self.stuck_after.max(self.mem_resample),
            None => self.mem_resample,
        };
        let due = self.last_release.map_or(now, |t| t + spacing);
        if now < due {
            return Err(due);
        }
        self.last_release = Some(now);
        let (_, first) = self.overdue.pop_first().expect("inserted above");
        if first == id {
            return Ok(());
        }
        self.released.insert(first);
        if let Some(w) = self.waiters.get(&first) {
            w.parker.notify_one();
            self.wakeups += 1;
        }
        Err(now + spacing)
    }

    /// Request `id` (predicted `predicted`) waits no more: it is no longer overdue.
    fn leave_overdue(&mut self, id: u64, predicted: u64) {
        self.overdue.remove(&(predicted, id));
        self.released.remove(&id);
    }

    /// Cancel every queued ticket of cargo `cargo_pid`, and wake the parked ones to see it.
    fn cancel_build(&mut self, cargo_pid: u32) -> usize {
        self.wake_parked(false);
        let builds: Vec<u64> = self
            .q
            .builds
            .iter()
            .filter(|(_, b)| b.id.cargo_pid == cargo_pid)
            .map(|(&i, _)| i)
            .collect();
        let mut n = 0;
        for b in builds {
            let queued: Vec<u64> = match self.q.builds.get(&b) {
                Some(build) => build.queue.iter().map(|&(_, t)| t).collect(),
                None => continue,
            };
            for t in queued {
                if self.q.remove(t).is_none() {
                    continue;
                }
                if let Some(w) = self.waiters.get_mut(&t) {
                    w.cancelled = true;
                    w.parker.notify_one();
                    self.wakeups += 1;
                    n += 1;
                }
            }
        }
        n
    }
}

impl Admission {
    pub fn new(cores: u32, remote_cap: u32, js: Option<Arc<Jobserver>>) -> Arc<Admission> {
        let nudge = UnixStream::pair().and_then(|(a, b)| {
            a.set_nonblocking(true)?;
            b.set_nonblocking(true)?;
            Ok((a, b))
        });
        Admission::with_nudge(cores, remote_cap, js, nudge)
    }

    /// [`Admission::new`] with the pump's nudge pair made already (or not).
    fn with_nudge(
        cores: u32,
        remote_cap: u32,
        js: Option<Arc<Jobserver>>,
        nudge: io::Result<(UnixStream, UnixStream)>,
    ) -> Arc<Admission> {
        let nudge = nudge
            .inspect_err(|e| {
                tracing::error!("admission without a pump, so without the jobserver: {e}")
            })
            .ok();
        // Without a way to wake the pump the FIFO can't be waited on: count tokens instead
        // ([`Admission::jobserver`] then says there is none).
        let js = js
            .filter(|_| nudge.is_some())
            .map(OnceLock::from)
            .unwrap_or_default();
        let sampler = Arc::new(MemSampler::new(memory::SWAPOUT_WARN));
        let probe = default_probe(sampler.clone());
        Arc::new_cyclic(|me| Admission {
            me: me.clone(),
            inner: Mutex::new(Inner {
                total: cores.max(1),
                cores: cores.max(1),
                external: 0,
                predecessor: 0,
                remote_cap,
                remote_cfg: remote_cap,
                power_cap: None,
                local: 0,
                remote: 0,
                waiters: HashMap::new(),
                parked: HashMap::new(),
                q: Queues::default(),
                held: HashMap::new(),
                next: 0,
                pumping: false,
                wakeups: 0,
                mem_wait: None,
                token_wait: false,
                probe,
                held_by: procwatch::rss_and_swap,
                sampler: sampler.clone(),
                reserve: None,
                mem_resample: MEM_RESAMPLE,
                kill_grace: KILL_GRACE,
                compile_secs: VecDeque::new(),
                done_at: VecDeque::new(),
                changes: 0,
                cargos: HashMap::new(),
                clock: Arc::new(Instant::now),
                order_cache: None,
                overdue: BTreeSet::new(),
                released: HashSet::new(),
                last_release: None,
                last_admit: None,
                stuck_after: STUCK_AFTER,
                last_move: None,
                low: Vec::new(),
                dirs: HashMap::new(),
                peers_dir: None,
                sent: HashMap::new(),
            }),
            js,
            nudge,
            memory_waits: AtomicU64::new(0),
            rotations_on_death: AtomicU64::new(0),
            cargo_deaths: AtomicU64::new(0),
            sampler,
            live: OnceLock::new(),
            lends: Mutex::new(Lends::default()),
            lent: AtomicUsize::new(0),
            changed: Condvar::new(),
            lend_wake: (Mutex::new(false), Condvar::new()),
            codegen_loans: AtomicBool::new(true),
            giving_way: AtomicBool::new(false),
            any_low: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn me(&self) -> Arc<Admission> {
        self.me.upgrade().expect("admission in use")
    }

    /// Sample memory with `probe` instead of [`memory::sample`] (tests, `MMRC_TEST_MEM`).
    pub fn set_memory(&self, probe: Arc<dyn Fn() -> io::Result<MemSample> + Send + Sync>) {
        let mut g = self.lock();
        g.probe = probe;
        self.dispatch(&mut g);
    }

    /// The memory reserve in bytes (config `memory_reserve_mb`; `None`: computed from the
    /// RAM, [`memory::reserve`]). Queued compiles are looked at again.
    pub fn set_memory_reserve(&self, bytes: Option<u64>) {
        let mut g = self.lock();
        g.reserve = bytes;
        self.dispatch(&mut g);
    }

    /// The drives that run low now (none: each compile may write where it does), with the
    /// drives of the target dirs asked for ([`Admission::target_dirs`]) and of what peers'
    /// compiles write here. Nothing running is stopped.
    pub fn set_low_drives(
        &self,
        low: Vec<LowDrive>,
        dirs: HashMap<PathBuf, u64>,
        peers_dir: Option<u64>,
    ) {
        let mut g = self.lock();
        if low.is_empty() && g.low.is_empty() {
            return;
        }
        self.any_low.store(!low.is_empty(), Ordering::Relaxed);
        g.dirs = if low.is_empty() { HashMap::new() } else { dirs };
        g.peers_dir = peers_dir;
        if g.low != low {
            g.low = low;
            g.wake_parked(true);
            self.wake_borrows(&mut g);
            self.dispatch(&mut g);
        }
    }

    /// The low drive with the fewest compiles at once.
    pub fn lowest_drive(&self) -> Option<LowDrive> {
        let g = self.lock();
        g.low.iter().min_by_key(|l| (l.compiles, l.free)).copied()
    }

    /// The target dirs of the builds with compiles queued, running here or on a peer.
    pub fn target_dirs(&self) -> Vec<PathBuf> {
        let g = self.lock();
        let builds = (g.q.builds.values())
            .filter(|b| !b.remote)
            .map(|b| &b.id.target_dir);
        let all: BTreeSet<&PathBuf> = builds.chain(g.sent.keys()).collect();
        all.into_iter().cloned().collect()
    }

    /// While a drive runs low: note the drive of `build`'s target dir, asked outside the lock.
    fn learn(&self, build: &BuildId) {
        if !self.any_low.load(Ordering::Relaxed)
            || build.target_dir.as_os_str().is_empty()
            || self.lock().dirs.contains_key(&build.target_dir)
        {
            return;
        }
        let dev = (build.target_dir.ancestors()).find_map(|d| crate::sys::fs::device(d).ok());
        if let Some(dev) = dev {
            let mut g = self.lock();
            // They come again with the next look at the drives.
            if g.dirs.len() < DIRS_KEPT {
                g.dirs.insert(build.target_dir.clone(), dev);
            }
        }
    }

    /// Whether a compile of `build` may go to a peer now, its results coming back here: always
    /// but while its drive runs low ([`LowDrive`]). Then fewer may be away at once than run here
    /// at once, none with one at a time here. `only_there`: it may not run here, so one may
    /// always be away.
    pub fn may_send(&self, build: &BuildId, only_there: bool) -> bool {
        if !self.any_low.load(Ordering::Relaxed) {
            return true;
        }
        self.learn(build);
        let g = self.lock();
        let Some(low) = g.drive_of(build, false) else {
            return true;
        };
        let away: u32 = (g.sent.iter())
            .filter(|(d, _)| g.dirs.get(*d) == Some(&low.dev))
            .map(|(_, n)| n)
            .sum();
        away < low.compiles.max(1) - u32::from(!only_there)
    }

    /// A compile of `build` is on a peer until this is dropped ([`Admission::may_send`]).
    pub fn sending(self: &Arc<Self>, build: &BuildId) -> Sent {
        let dir = build.target_dir.clone();
        *self.lock().sent.entry(dir.clone()).or_default() += 1;
        Sent {
            adm: self.clone(),
            dir,
        }
    }

    /// Swap-outs per second (over the last 10 s) above which memory is under pressure
    /// (config `swapout_warn_pages_per_s`).
    pub fn set_swapout_warn(&self, pages_per_s: u64) {
        self.sampler.set_warn(pages_per_s);
    }

    /// How long after its last admission the queue counts as stuck (`Options`).
    pub fn set_stuck_after(&self, d: Duration) {
        self.lock().stuck_after = d;
    }

    /// Read the time from `clock` (tests: aging without waiting 2 minutes).
    #[cfg(test)]
    fn set_clock(&self, clock: Clock) {
        let mut g = self.lock();
        g.clock = clock;
        g.order_cache = None;
    }

    /// The memory resample period and the SIGTERM-to-SIGKILL grace (`Options`).
    pub fn set_timing(&self, mem_resample: Duration, kill_grace: Duration) {
        let mut g = self.lock();
        g.mem_resample = mem_resample;
        g.kill_grace = kill_grace;
    }

    /// The jobserver whose tokens admission hands out (`None`: it counts tokens itself, and
    /// rustc gets no jobserver of ours).
    pub fn jobserver(&self) -> Option<Arc<Jobserver>> {
        self.js.get().cloned()
    }

    /// Whether [`Admission::adopt_jobserver`] could ever take one: there is none yet, and a
    /// pump to wait on its FIFO.
    pub fn could_adopt(&self) -> bool {
        self.js.get().is_none() && self.nudge.is_some()
    }

    /// Hand out tokens from the jobserver `make` makes (given the pool's size) from now on:
    /// one that could not be made at the start (a full disk).
    /// Only while no slot is held, so counted tokens and the FIFO's never mix: `make` is
    /// called, under the admission lock, only then.
    pub fn adopt_jobserver(
        &self,
        make: impl FnOnce(usize) -> Result<Arc<Jobserver>, String>,
    ) -> Adopt {
        let mut g = self.lock();
        if !self.could_adopt() || !g.held.is_empty() {
            return Adopt::NotNow;
        }
        match make(g.total as usize) {
            Ok(js) => {
                // Under the lock no token is taken meanwhile: every one from now on is the
                // FIFO's.
                let _ = self.js.set(js);
                self.dispatch(&mut g);
                Adopt::Adopted
            }
            Err(why) => Adopt::Failed(why),
        }
    }

    /// A token for one more compile, if one can be taken right now: `Some(its session)`
    /// (`Some(None)` without a jobserver).
    ///
    /// Runs under the admission lock, as do [`Session::give_back`] and a session's drop.
    /// The jobserver's filesystem work happens there too: a due rotation
    /// makes a FIFO (mkfifo, chmod, open, fill), a drop that retires an epoch or recounts
    /// drains, refills and unlinks one. All are local, non-blocking calls on the daemon's own
    /// directory (the FIFO is opened `O_NONBLOCK`), at most once per epoch, so the lock is not
    /// held across anything that can wait.
    fn take_token(&self) -> Option<Option<Session>> {
        let Some(js) = self.js.get() else {
            return Some(None);
        };
        let s = js.session();
        s.take().then_some(Some(s))
    }

    /// Admit what can be admitted now; where the head is left waiting.
    fn try_admit(&self, g: &mut Inner) -> Block {
        loop {
            // Without a pump nothing could wait on memory: never hold a compile back then.
            let next = g.next(self.nudge.is_some());
            if let Some((id, WaitOn::Memory { .. })) = next.held
                && let Some(w) = g.waiters.get_mut(&id)
                && !std::mem::replace(&mut w.waited_on_memory, true)
            {
                self.memory_waits.fetch_add(1, Ordering::Relaxed);
            }
            if let Some((id, WaitOn::Memory { .. } | WaitOn::Drive { .. })) = next.held
                && g.q.saved.is_none()
                && g.q.aged_turn(g.remote < g.remote_cap, (g.clock)()) == Some(id)
            {
                g.q.save_for(id);
            }
            g.mem_wait = next.held;
            g.token_wait = false;
            let Some(id) = next.admit else {
                return match next.held {
                    Some(_) => Block::Memory,
                    None => Block::Idle,
                };
            };
            match self.take_token() {
                Some(s) => g.admit(id, s, next.passes),
                None => {
                    g.token_wait = true;
                    return Block::Tokens;
                }
            }
        }
    }

    /// Admit what can be admitted now; with the head left waiting on memory or a token, make
    /// sure the pump waits for it.
    fn dispatch(&self, g: &mut Inner) {
        let block = self.try_admit(g);
        if (g.mem_wait.is_none() || g.token_wait)
            && !g.q.live.is_empty()
            && self.lent.load(Ordering::Relaxed) > 0
        {
            self.poke_lender();
        }
        match block {
            Block::Idle => {
                if g.pumping {
                    // Let it see there is nothing left to wait for.
                    self.nudge();
                }
            }
            Block::Memory | Block::Tokens => self.pump(g),
        }
    }

    fn pump(&self, g: &mut Inner) {
        if g.pumping {
            self.nudge();
            return;
        }
        let me = self.me();
        let spawned = std::thread::Builder::new()
            .name("mmrc-admission".into())
            .stack_size(256 * 1024)
            .spawn(move || me.run_pump());
        match spawned {
            Ok(_) => g.pumping = true,
            // The next release tries again.
            Err(e) => crate::log::limited("admission_pump", |n| {
                tracing::error!("admission pump: {e}{}", crate::log::more(n))
            }),
        }
    }

    fn nudge(&self) {
        if let Some((_, tx)) = &self.nudge {
            // Full: the pump has a nudge pending already.
            let _ = (&*tx).write(&[0]);
        }
    }

    /// The pump: while some ticket could be admitted, wait for a token in the current epoch's
    /// FIFO, or (the head waiting on memory) for `mem_resample`, or a nudge; then admit.
    fn run_pump(self: Arc<Self>) {
        let Some((rx, _)) = &self.nudge else {
            return;
        };
        loop {
            let (block, resample) = {
                let mut g = self.lock();
                let b = self.try_admit(&mut g);
                if b == Block::Idle {
                    g.pumping = false;
                    return;
                }
                (b, g.mem_resample)
            };
            match (block, self.js.get()) {
                (Block::Tokens, Some(js)) => {
                    let s = js.session();
                    if let Err(e) = wait_readable(Some(s.waitable()), raw(rx), None) {
                        pump_backoff(&e);
                    }
                    drain(rx);
                    // Rotated meanwhile: the next turn waits on the new epoch's FIFO.
                    if s.take_if_current() {
                        let mut g = self.lock();
                        let next = g.next(true);
                        match next.admit {
                            Some(id) => g.admit(id, Some(s), next.passes),
                            None => s.give_back(),
                        }
                    }
                }
                _ => {
                    if let Err(e) = wait_readable(None, raw(rx), Some(resample)) {
                        pump_backoff(&e);
                    }
                    drain(rx);
                }
            }
        }
    }

    /// Queue a ticket of `kind` for `build`, predicted to need `predicted_rss` bytes (admitted
    /// at once if it is the head and a token and the memory are there).
    pub fn ticket_for(self: &Arc<Self>, kind: Kind, build: BuildId, predicted_rss: u64) -> Ticket {
        self.ticket_ranked(kind, build, predicted_rss, Use::Compile, 0)
    }

    /// [`Admission::ticket_for`] of a slot for `used`.
    pub fn ticket_using(
        self: &Arc<Self>,
        kind: Kind,
        build: BuildId,
        predicted_rss: u64,
        used: Use,
    ) -> Ticket {
        self.ticket_ranked(kind, build, predicted_rss, used, 0)
    }

    /// [`Admission::ticket_using`], ranked `rank` among its build's tickets: the compile time
    /// after it on its build's longest chain, ms (0: not known). Within a build, the tickets
    /// with the most go first, then those that came first.
    pub fn ticket_ranked(
        self: &Arc<Self>,
        kind: Kind,
        build: BuildId,
        predicted_rss: u64,
        used: Use,
        rank: u64,
    ) -> Ticket {
        self.learn(&build);
        let mut g = self.lock();
        let id = g.next;
        g.next += 1;
        let dead = g.cargos.get(&build.cargo_pid).is_some_and(|c| c.dead);
        g.waiters.insert(
            id,
            Waiter {
                kind,
                parker: Arc::new(Condvar::new()),
                admitted: false,
                woken: false,
                cancelled: dead,
                predicted: predicted_rss,
                label: String::new(),
                waited_on_memory: false,
                used,
                rank,
            },
        );
        if !dead {
            let b = g.q.build_index(&build, kind == Kind::Remote);
            let now = (g.clock)();
            g.q.push(id, b, kind, now, used, rank);
            self.dispatch(&mut g);
        }
        Ticket {
            adm: self.clone(),
            id,
            done: false,
        }
    }

    /// The folder whose builds go first changed: of the compiles queued already, those of the
    /// builds `first` says yes to are put first ([`Ticket::prefer`]), and no others.
    pub fn put_first(&self, first: &dyn Fn(&BuildId) -> bool) {
        let builds: Vec<(u64, BuildId)> = {
            let g = self.lock();
            let live: BTreeSet<u64> = g.q.live.values().map(|(b, _)| *b).collect();
            (live.into_iter())
                .filter_map(|b| Some((b, g.q.builds.get(&b)?)))
                .filter(|(_, b)| !b.remote)
                .map(|(i, b)| (i, b.id.clone()))
                .collect()
        };
        // Asked without the lock: it may look at the build's cargo.
        let chosen: BTreeSet<u64> = (builds.into_iter())
            .filter(|(_, id)| first(id))
            .map(|(b, _)| b)
            .collect();
        let mut g = self.lock();
        let live: Vec<(u64, u64)> = g.q.live.iter().map(|(t, (b, _))| (*t, *b)).collect();
        for (t, b) in live {
            if !chosen.contains(&b) {
                g.q.unprefer(t);
            } else if let Some(rank) = g.waiters.get(&t).map(|w| w.rank) {
                g.q.prefer(t, rank);
            }
        }
    }

    /// [`Admission::ticket_for`] of the default build of `kind`, predicted at 1 GiB (tests,
    /// and peers' jobs).
    pub fn ticket(&self, kind: Kind) -> Ticket {
        self.me()
            .ticket_for(kind, BuildId::default_for(kind), memory::DEFAULT_OTHER)
    }

    /// A token for `kind` only if one is free right now, no ticket that could take it is
    /// queued (one that waits on memory can't), and the memory gate lets it in.
    pub fn try_acquire_for(
        &self,
        kind: Kind,
        build: &BuildId,
        predicted: u64,
    ) -> Option<SlotGuard> {
        self.try_acquire_using(kind, build, predicted, Use::Compile)
    }

    /// [`Admission::try_acquire_for`] of a slot for `used`.
    pub fn try_acquire_using(
        &self,
        kind: Kind,
        build: &BuildId,
        predicted: u64,
        used: Use,
    ) -> Option<SlotGuard> {
        self.learn(build);
        let mut g = self.lock();
        if !g.admissible(kind) || g.cargos.get(&build.cargo_pid).is_some_and(|c| c.dead) {
            return None;
        }
        let passes = g.enters(Some(build), predicted, used, self.nudge.is_some())?;
        let session = self.take_token()?;
        let id = g.next;
        g.next += 1;
        let b = g.q.build_index(build, kind == Kind::Remote);
        g.q.admitted(b);
        let auth = session.as_ref().map(|s| s.auth().to_string());
        g.hold(id, kind, b, predicted, session, used);
        if let Some(h) = g.held.get_mut(&id) {
            h.passed = passes;
        }
        Some(SlotGuard {
            adm: self.me(),
            id,
            auth,
        })
    }

    /// One more local token for admitted work of `build` holding slot `owner` already (a thread of
    /// it, not a piece of work of its own: it counts toward no floor), only if one is free
    /// right now, no ticket that could take it is queued, and memory is under no pressure. None
    /// while `owner` is stopped: its extra tokens count as it does.
    pub fn try_acquire_extra(&self, build: &BuildId, owner: u64) -> Option<SlotGuard> {
        let mut g = self.lock();
        if !g.admissible(Kind::Local) || g.head().is_some() {
            return None;
        }
        if g.held.get(&owner).is_some_and(|h| h.stopped) {
            return None;
        }
        if g.cargos.get(&build.cargo_pid).is_some_and(|c| c.dead) {
            return None;
        }
        if self.nudge.is_some() && (g.probe)().is_ok_and(|s| s.pressure >= Pressure::Warn) {
            return None;
        }
        let session = self.take_token()?;
        let id = g.next;
        g.next += 1;
        let b = g.q.build_index(build, false);
        g.q.admitted(b);
        let auth = session.as_ref().map(|s| s.auth().to_string());
        g.hold(id, Kind::Local, b, 0, session, Use::Work);
        if let Some(h) = g.held.get_mut(&id) {
            h.extra = Some(owner);
        }
        Some(SlotGuard {
            adm: self.me(),
            id,
            auth,
        })
    }

    /// One more local token for the loan of held slot `owner` (a thread of it: it counts toward
    /// no floor), on the terms of [`Admission::try_acquire_extra`]; `codegen`: for a compile's
    /// codegen threads. Those get one at "warn" too (not at critical), and while every queued
    /// ticket waits on memory, as long as that is under no pressure and the reserve is free; one
    /// token stays for the next ticket then.
    fn lend_token(&self, owner: u64, codegen: bool) -> Option<SlotGuard> {
        let mut g = self.lock();
        let b = g.held.get(&owner).filter(|h| !h.stopped)?.build;
        let queue_on_memory = g.mem_wait.is_some() && !g.token_wait;
        let free = if queue_on_memory {
            codegen && g.in_use() + 1 < g.total
        } else {
            g.admissible(Kind::Local) && g.head().is_none()
        };
        if !free {
            return None;
        }
        let cargo = g.q.builds.get(&b).map(|x| x.id.cargo_pid);
        if cargo.is_some_and(|c| g.cargos.get(&c).is_some_and(|c| c.dead)) {
            return None;
        }
        let worst = if codegen && !queue_on_memory {
            Pressure::Critical
        } else {
            Pressure::Warn
        };
        let short = |s: MemSample| {
            s.pressure >= worst || queue_on_memory && s.available < g.reserve(s.physical)
        };
        if self.nudge.is_some() && (g.probe)().is_ok_and(short) {
            return None;
        }
        let session = self.take_token()?;
        let id = g.next;
        g.next += 1;
        g.q.admitted(b);
        let auth = session.as_ref().map(|s| s.auth().to_string());
        g.hold(id, Kind::Local, b, 0, session, Use::Work);
        if let Some(h) = g.held.get_mut(&id) {
            h.extra = Some(owner);
        }
        Some(SlotGuard {
            adm: self.me(),
            id,
            auth,
        })
    }

    fn lends(&self) -> MutexGuard<'_, Lends> {
        self.lends.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// This daemon only drains and its successor runs beside it, which leaves the slots held
    /// here free: from now on none is lent, and lent ones go back as soon as they are idle.
    /// (Its last compile would be lent every slot otherwise, and the successor had one.)
    pub fn give_way(&self) {
        self.giving_way.store(true, Ordering::Relaxed);
        self.poke_lender();
    }

    /// Whether compiles' codegen threads draw on loans of their own (default), or on the FIFO.
    pub fn set_codegen_loans(&self, on: bool) {
        self.codegen_loans.store(on, Ordering::Relaxed);
    }

    /// Look after `lent`, the loan of held slot `id`, until that slot is dropped.
    fn lend(&self, id: u64, lent: Lent) {
        let mut l = self.lends();
        // Dropped at the end, outside the lock: its slots' drops take it.
        let before = l.loans.insert(id, lent);
        if before.is_none() {
            self.lent.fetch_add(1, Ordering::Relaxed);
        }
        if !l.running {
            let me = self.me();
            let spawned = std::thread::Builder::new()
                .name("mmrc-lender".into())
                .stack_size(128 * 1024)
                .spawn(move || me.run_lender());
            match spawned {
                Ok(_) => l.running = true,
                // The next loan tries again; this one keeps what it was lent.
                Err(e) => crate::log::limited("lender", |n| {
                    tracing::error!("token lender: {e}{}", crate::log::more(n))
                }),
            }
        }
        drop(l);
        drop(before);
        self.poke_lender();
    }

    /// The loan of slot `id`, which is going: no longer looked after.
    fn unlend(&self, id: u64) -> Option<Lent> {
        if self.lent.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let gone = self.lends().loans.remove(&id);
        if gone.is_some() {
            self.lent.fetch_sub(1, Ordering::Relaxed);
        }
        gone
    }

    /// Wake the lender now.
    fn poke_lender(&self) {
        let (m, cv) = &self.lend_wake;
        *m.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cv.notify_one();
    }

    /// The lender: every [`LEND_TICK`], or when poked, [`Admission::tend`] the loans; it ends
    /// when there are none.
    fn run_lender(self: Arc<Self>) {
        loop {
            {
                let (m, cv) = &self.lend_wake;
                let mut poked = m.lock().unwrap_or_else(|p| p.into_inner());
                if !*poked {
                    poked = cv
                        .wait_timeout(poked, LEND_TICK)
                        .map(|(g, _)| g)
                        .unwrap_or_else(|p| p.into_inner().0);
                }
                *poked = false;
            }
            // Slots given back are dropped outside the lends lock: each drop looks there.
            let mut back = Vec::new();
            {
                let mut l = self.lends();
                if l.loans.is_empty() {
                    l.running = false;
                    return;
                }
                self.tend(&mut l, &mut back);
            }
            drop(back);
        }
    }

    /// One look at the loans: their idle tokens go back to the pool (`back`) while a ticket
    /// waits for a token or the daemon gives way ([`Admission::give_way`]), or, but for those of a loan's grant, once they sat unused for
    /// [`UNUSED_TICKS`] (that loan then waits,
    /// longer each time, up to [`HOLD_OFF_MAX`] ticks, before it is lent to again); otherwise
    /// the loans whose tokens are all in use are lent the pool's idle tokens, the largest rank
    /// first, half of what is left at a time (at least one), up to the whole pool each.
    fn tend(&self, l: &mut Lends, back: &mut Vec<SlotGuard>) {
        let wanted = self.giving_way.load(Ordering::Relaxed) || self.wants_tokens();
        let now = Instant::now();
        let mut hungry: Vec<(u64, u64)> = Vec::new();
        for (&id, x) in &mut l.loans {
            let idle = if x.extra.is_empty() { 0 } else { x.loan.idle() };
            if idle > 0 {
                x.unused += 1;
                if wanted || x.unused >= UNUSED_TICKS {
                    let before = x.extra.len();
                    let keep = if wanted { 0 } else { x.granted };
                    while x.extra.len() > keep && x.loan.reclaim() {
                        back.extend(x.extra.pop());
                    }
                    x.granted = x.granted.min(x.extra.len());
                    if !wanted && x.extra.len() < before {
                        x.backoff = (x.backoff * 2).clamp(1, HOLD_OFF_MAX);
                        x.hold_off = x.backoff;
                    }
                    x.unused = 0;
                }
                continue;
            }
            x.unused = 0;
            if !x.extra.is_empty() {
                // All in use: it is drawing on them.
                x.backoff = 0;
            }
            if x.hold_off > 0 {
                x.hold_off -= 1;
                continue;
            }
            hungry.push((x.rank.left(now.saturating_duration_since(x.since)), id));
        }
        if wanted || hungry.is_empty() {
            return;
        }
        hungry.sort_unstable_by(|a, b| b.cmp(a));
        let (total, mut left) = {
            let g = self.lock();
            hungry.retain(|(_, id)| g.held.get(id).is_some_and(|h| !h.stopped));
            (g.total, g.total.saturating_sub(g.in_use()))
        };
        let cap = total.saturating_sub(1) as usize;
        for (_, id) in hungry {
            if left == 0 {
                return;
            }
            let Some(x) = l.loans.get_mut(&id) else {
                continue;
            };
            let n = (left / 2)
                .max(1)
                .min(cap.saturating_sub(x.extra.len()) as u32);
            for _ in 0..n {
                match self.lend_token(id, x.codegen) {
                    Some(g) => {
                        x.extra.push(g);
                        x.loan.lend();
                        left -= 1;
                    }
                    None => return,
                }
            }
        }
    }

    /// A slot for a compile (or admitted work) that runs under admitted work's grant: no core
    /// token and not counted in use, so it never queues behind the slots its own ancestor
    /// holds. The memory gate still applies: while it says wait, memory is sampled again every
    /// `mem_resample` (as for the head) until it lets this in or `give_up()`, as while its drive
    /// takes no more compiles ([`LowDrive`]), and `on_wait`
    /// hears what holds it back each time that changes (its notices tell the latest figures).
    /// While it waits, the slot `lender` whose grant it is on counts toward no progress floor:
    /// it waits on this. `None`: given up, or its cargo died.
    #[allow(clippy::too_many_arguments)]
    pub fn borrow(
        &self,
        build: &BuildId,
        predicted: u64,
        used: Use,
        lender: Option<u64>,
        give_up: &dyn Fn() -> bool,
        deadline: Option<Instant>,
        on_wait: &dyn Fn(WaitOn),
    ) -> Result<SlotGuard, Gone> {
        self.learn(build);
        let mut told: Option<WaitOn> = None;
        // Its place among the overdue, should it wait past `deadline`.
        let turn = {
            let mut g = self.lock();
            g.next += 1;
            g.borrow_waits(lender, 1);
            g.next - 1
        };
        let r = loop {
            let (resample, gate, seen) = {
                let mut g = self.lock();
                if g.cargos.get(&build.cargo_pid).is_some_and(|c| c.dead) {
                    break Err(Gone::Cancelled);
                }
                let gate = self
                    .nudge
                    .as_ref()
                    .and_then(|_| g.memory_gate(predicted, used))
                    .or_else(|| g.build_waits(build, used));
                if gate.is_none() {
                    let id = g.next;
                    g.next += 1;
                    let b = g.q.build_index(build, false);
                    g.q.admitted(b);
                    g.hold_entry(id, Kind::Local, b, predicted, None, true, used);
                    break Ok(SlotGuard {
                        adm: self.me(),
                        id,
                        auth: None,
                    });
                }
                (g.mem_resample, gate, g.changes)
            };
            let on = gate.unwrap_or(WaitOn::Tokens);
            if told != Some(on) {
                told = Some(on);
                on_wait(on);
            }
            if give_up() {
                break Err(Gone::GaveUp);
            }
            // The queue's safety net, overdue requests leaving one at a time.
            let now = Instant::now();
            let sleep = match deadline {
                Some(d) if now >= d => match self.lock().overdue_turn(turn, predicted, used, now) {
                    Ok(()) => break Err(Gone::TimedOut),
                    Err(next) => resample
                        .min(next.saturating_duration_since(now))
                        .max(Duration::from_millis(1)),
                },
                Some(d) => resample.min(d - now),
                None => resample,
            };
            // A slot released or a build cancelled looks again at once.
            let g = self.lock();
            if g.changes == seen {
                let _ = self.changed.wait_timeout(g, sleep);
            }
        };
        let mut g = self.lock();
        g.leave_overdue(turn, predicted);
        g.borrow_waits(lender, -1);
        r
    }

    /// The most memory held slot `id`'s rustc was seen to hold (0: never looked at).
    pub fn rss_seen(&self, id: u64) -> u64 {
        let g = self.lock();
        let seen = g.held.get(&id).map(|h| &h.rss_seen);
        seen.map_or(0, |s| s.load(Ordering::Relaxed))
    }

    /// Whether `id` is a live grant ([`SlotGuard::mark_grant`]).
    pub fn grant_live(&self, id: u64) -> bool {
        self.lock().held.get(&id).is_some_and(|h| h.grant)
    }

    /// The slot of the admitted work holding a grant that `pid` is, or one of its ancestors
    /// (up to 64 up) is: the fallback for work whose environment lost `MMRC_GRANT`.
    pub fn under_grant(&self, pid: crate::sys::Pid) -> Option<u64> {
        let granted: std::collections::HashMap<crate::sys::Pid, u64> = {
            let g = self.lock();
            g.held
                .iter()
                .filter(|(_, h)| h.grant && !h.exited)
                .filter_map(|(&id, h)| h.pid.map(|p| (p, id)))
                .collect()
        };
        if granted.is_empty() {
            return None;
        }
        let mut p = pid;
        for _ in 0..64 {
            if p <= 1 {
                return None;
            }
            if let Some(&id) = granted.get(&p) {
                return Some(id);
            }
            match procwatch::parent_and_start(p) {
                Some((parent, _)) if parent != p => p = parent,
                _ => return None,
            }
        }
        None
    }

    /// A local token for a compile of `build` only while fewer than `cap` local compiles hold
    /// one (admitted work's tokens are not compiles), a token is free and memory allows: a
    /// capped request (`local_compiles`). It skips the queue: the cap, not the queue's order,
    /// bounds what it takes.
    pub fn try_acquire_capped(
        &self,
        build: &BuildId,
        predicted: u64,
        cap: u32,
    ) -> Option<SlotGuard> {
        self.learn(build);
        let mut g = self.lock();
        if g.local_compiles() >= cap || !g.admissible(Kind::Local) {
            return None;
        }
        if g.build_waits(build, Use::Compile).is_some() {
            return None;
        }
        if g.cargos.get(&build.cargo_pid).is_some_and(|c| c.dead) {
            return None;
        }
        if self.nudge.is_some() && g.memory_gate(predicted, Use::Compile).is_some() {
            return None;
        }
        let session = self.take_token();
        if g.pumping {
            // Taking it past the queue may have started a new epoch, while the pump waits for
            // the head's token at the FIFO of the one before.
            self.nudge();
        }
        let session = session?;
        let id = g.next;
        g.next += 1;
        let b = g.q.build_index(build, false);
        g.q.admitted(b);
        let auth = session.as_ref().map(|s| s.auth().to_string());
        g.hold(id, Kind::Local, b, predicted, session, Use::Compile);
        Some(SlotGuard {
            adm: self.me(),
            id,
            auth,
        })
    }

    /// Local compiles holding a token now.
    pub fn local_in_use(&self) -> u32 {
        self.lock().local
    }

    /// A ticket that is never admitted: its [`Ticket::wait_until`] waits only for its
    /// `give_up`, checked at each wake: of its [`Ticket::waker`], and with `on_release` of
    /// every release of a slot here (a capped request may take a local token then). Its owner
    /// takes tokens itself ([`Admission::try_acquire_capped`]).
    pub fn parked_ticket(self: &Arc<Self>, predicted: u64, on_release: bool) -> Ticket {
        let mut g = self.lock();
        let id = g.next;
        g.next += 1;
        g.waiters.insert(
            id,
            Waiter {
                kind: Kind::Local,
                parker: Arc::new(Condvar::new()),
                admitted: false,
                woken: false,
                cancelled: false,
                predicted,
                label: String::new(),
                waited_on_memory: false,
                used: Use::Compile,
                rank: 0,
            },
        );
        g.parked.insert(id, on_release);
        Ticket {
            adm: self.clone(),
            id,
            done: false,
        }
    }

    /// [`Admission::try_acquire_for`] in the default build of `kind`, predicted at 1 GiB.
    pub fn try_acquire(&self, kind: Kind) -> Option<SlotGuard> {
        self.try_acquire_for(kind, &BuildId::default_for(kind), memory::DEFAULT_OTHER)
    }

    /// Block until admitted.
    pub fn acquire(&self, kind: Kind) -> SlotGuard {
        self.ticket(kind)
            .wait(&|| false)
            .expect("only a give-up leaves the queue unadmitted")
    }

    pub fn summary(&self) -> AdmissionSummary {
        let g = self.lock();
        AdmissionSummary {
            builds: g.builds_active(),
            cores: g.cores.max(1),
            total: g.total,
            external: g.external + g.predecessor,
            outside: g.external,
            local_in_use: g.local,
            remote_in_use: g.remote,
            remote_cap: g.remote_cap,
            stopped: u32::try_from(
                g.held
                    .values()
                    .filter(|h| h.stopped && !h.beside && h.extra.is_none())
                    .count(),
            )
            .unwrap_or(u32::MAX),
        }
    }

    /// What a notice says of queued ticket `id`'s wait: its place and ETA, or the
    /// memory it waits for. Never blocks: `None` while the lock is busy, or once `id` left
    /// the queue.
    pub fn try_wait_state(&self, id: u64) -> Option<crate::notice::WaitState> {
        use crate::notice::WaitState;
        let mut g = match self.inner.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        if !g.q.live.contains_key(&id) {
            return None;
        }
        if let Some((head, WaitOn::Memory { need, headroom, .. })) = g.mem_wait
            && head == id
        {
            return Some(memory_state(need, headroom));
        }
        let own = g.waiters.get(&id).map_or(0, |w| w.predicted);
        if let Some(WaitOn::Memory { need, headroom, .. }) = g.waits_with_head(own) {
            return Some(memory_state(need, headroom));
        }
        if let Some(WaitOn::Drive { free, running }) = g.ticket_waits(&g.full_drives(), id) {
            return Some(drive_state(free, running));
        }
        let (position, of, eta_secs) = g.position(id);
        Some(WaitState::Queued {
            position,
            of,
            eta_secs,
            busy: g.in_use(),
            total: g.total,
            builds: g.builds_active(),
        })
    }

    /// Tickets waiting to be admitted.
    pub fn waiting(&self) -> usize {
        self.lock().q.live.len()
    }

    /// Tokens in the jobserver's current FIFO (`None` without one): what new compiles and
    /// codegen threads can take now (status reports the FIFO's real availability).
    pub fn tokens_available(&self) -> Option<u32> {
        self.js
            .get()
            .map(|js| u32::try_from(js.available()).unwrap_or(u32::MAX))
    }

    /// The queued tickets in admission order (the first 10,000 with their position).
    pub fn queued(&self) -> Vec<QueuedTicket> {
        let mut g = self.lock();
        let order = g.order_cached().order.clone();
        let mut placed: std::collections::HashSet<u64> = order.iter().copied().collect();
        let full = g.full_drives();
        let entry = |t: u64, position: Option<u32>| QueuedTicket {
            label: g
                .waiters
                .get(&t)
                .map(|w| w.label.clone())
                .unwrap_or_default(),
            waiting_on: g.waits_on(&full, t),
            position,
        };
        let mut out: Vec<QueuedTicket> = order
            .iter()
            .enumerate()
            .map(|(i, &t)| entry(t, Some(i as u32 + 1)))
            .collect();
        let mut rest: Vec<u64> =
            g.q.live
                .keys()
                .copied()
                .filter(|t| placed.insert(*t))
                .collect();
        rest.sort_unstable();
        out.extend(rest.into_iter().map(|t| entry(t, None)));
        out
    }

    /// Local tickets waiting to be admitted: this machine's own compiles queued (a peer
    /// with any refuses jobs `Busy`).
    pub fn waiting_local(&self) -> usize {
        let g = self.lock();
        g.q.live
            .keys()
            .filter(|t| g.waiters.get(t).is_some_and(|w| w.kind == Kind::Local))
            .count()
    }

    /// This machine's memory now, as admission reads it (`None` if it can't be read).
    pub fn memory(&self) -> Option<MemSample> {
        let probe = self.lock().probe.clone();
        probe().ok()
    }

    /// The memory a compile could be admitted into now, in bytes: available − outstanding −
    /// reserve (peers are told it). `None` if memory can't be read (which
    /// never holds a compile back).
    pub fn mem_headroom(&self) -> Option<u64> {
        let g = self.lock();
        let outstanding = g.outstanding();
        let s = (g.probe)().ok()?;
        Some(
            s.available
                .saturating_sub(outstanding.soon)
                .saturating_sub(g.reserve(s.physical)),
        )
    }

    /// The memory a peer may count on for a compile it sends now: the headroom; while fewer
    /// compiles run than go in whatever that is ([`Inner::floor`]) and nothing swaps, the
    /// reserve too. (A machine whose other programs leave less than the reserve free compiles a
    /// few at a time all the same; told of no headroom, no peer would send it any.)
    pub fn mem_for_peers(&self) -> Option<u64> {
        let headroom = self.mem_headroom()?;
        let g = self.lock();
        if g.moving_for(Use::Compile) >= g.floor() {
            return Some(headroom);
        }
        let outstanding = g.outstanding();
        let s = (g.probe)().ok()?;
        if s.pressure > Pressure::Normal {
            return Some(headroom);
        }
        Some(headroom.max(s.available.saturating_sub(outstanding.soon)))
    }

    /// Remote compiles that could be admitted right now: the free tokens, at most what is left
    /// of the remote cap; none while the queue's head waits for memory (a job sent for one of
    /// those tokens would only wait behind it).
    pub fn remote_available(&self) -> u32 {
        let g = self.lock();
        if matches!(g.mem_wait, Some((_, WaitOn::Memory { .. }))) {
            return 0;
        }
        // Their inputs and outputs are written here.
        let peers = BuildId::default_for(Kind::Remote);
        if g.drive_of(&peers, true).is_some() {
            return 0;
        }
        g.remote_cap
            .saturating_sub(g.remote)
            .min(g.total.saturating_sub(g.in_use()))
    }

    /// Whether a queued ticket waits for a token (not on memory, nor on the remote cap):
    /// tokens lent to admitted work and idle there are wanted back.
    pub fn wants_tokens(&self) -> bool {
        let g = self.lock();
        g.token_wait
            || g.mem_wait.is_none() && g.q.head(g.remote < g.remote_cap, (g.clock)()).is_some()
    }

    /// One active build's fair share of the pool: the pool ÷ the builds with compiles or work
    /// queued or admitted (at least 1 each); the whole pool while at most one is active.
    pub fn fair_share(&self) -> u32 {
        let g = self.lock();
        (g.total / g.builds_active().max(1)).max(1)
    }

    /// Whether a local slot for `used`, predicted to need `predicted` bytes, would be had now:
    /// a token is free (by count, and in the jobserver's FIFO), no ticket that could take it
    /// is queued (one that waits on memory can't), and the memory gate lets it in. Not while the
    /// queue waits for room on a drive.
    pub fn can_start_now(&self, predicted: u64, used: Use) -> bool {
        self.could_start(None, predicted, used)
    }

    /// [`Admission::can_start_now`] for a compile of `build`, whatever other drives lack.
    pub fn build_can_start(&self, build: &BuildId, predicted: u64, used: Use) -> bool {
        self.learn(build);
        self.could_start(Some(build), predicted, used)
    }

    fn could_start(&self, build: Option<&BuildId>, predicted: u64, used: Use) -> bool {
        let g = self.lock();
        g.admissible(Kind::Local)
            && self.js.get().is_none_or(|js| js.available() > 0)
            && (g.enters(build, predicted, used, self.nudge.is_some())).is_some()
    }

    /// Tokens no compile holds now.
    pub fn idle_tokens(&self) -> u32 {
        let g = self.lock();
        g.total.saturating_sub(g.in_use())
    }

    /// New limits. A smaller pool waits for holders to return tokens; none is revoked.
    pub fn resize(&self, cores: u32, remote_cap: u32) {
        let mut g = self.lock();
        g.cores = cores.max(1);
        g.remote_cfg = remote_cap;
        g.remote_cap = g.power_cap.map_or(remote_cap, |p| remote_cap.min(p));
        self.set_total(&mut g);
    }

    /// `n` slots are taken by compiles that run outside mmrc (their CPU, in cores): the pool
    /// is that much smaller (at least 1), for local and remote work alike. A smaller pool
    /// waits for holders to return tokens; none is revoked.
    pub fn set_external(&self, n: u32) {
        let mut g = self.lock();
        if g.external == n {
            return;
        }
        g.external = n;
        self.set_total(&mut g);
    }

    /// `n` slots are held by the compiles of the previous daemon, which drains after handing
    /// over to this one: the pool is that much smaller (at least 1), as for
    /// [`Admission::set_external`].
    pub fn set_predecessor(&self, n: u32) {
        let mut g = self.lock();
        if g.predecessor == n {
            return;
        }
        g.predecessor = n;
        self.set_total(&mut g);
    }

    /// The pool made `cores − external − predecessor` (at least 1), and whoever that lets in
    /// admitted.
    fn set_total(&self, g: &mut Inner) {
        let total = g
            .cores
            .saturating_sub(g.external)
            .saturating_sub(g.predecessor)
            .max(1);
        if total != g.total {
            g.total = total;
            if let Some(js) = self.js.get() {
                js.set_tokens(total as usize);
            }
        }
        g.wake_parked(true);
        self.dispatch(g);
    }

    /// Peers' compiles at most `cap` while the machine saves power (`None`: the configured
    /// cap). Nothing held is revoked.
    pub fn set_power_cap(&self, cap: Option<u32>) {
        let mut g = self.lock();
        if g.power_cap == cap {
            return;
        }
        g.power_cap = cap;
        g.remote_cap = cap.map_or(g.remote_cfg, |p| g.remote_cfg.min(p));
        g.wake_parked(true);
        self.dispatch(&mut g);
    }

    /// Borrows waiting on memory look again.
    fn wake_borrows(&self, g: &mut Inner) {
        g.changes += 1;
        self.changed.notify_all();
    }

    /// Admitted compile `id` is over: its token is back; admit whoever it lets in.
    fn release(&self, g: &mut Inner, id: u64) {
        self.wake_borrows(g);
        if let Some(h) = g.held.remove(&id) {
            g.last_move = Some(Instant::now());
            if !h.stopped && !h.borrowed {
                let n = g.count(h.kind);
                *n = n.saturating_sub(1);
            }
            g.q.released(h.build);
            if let Some(s) = h.session {
                // A no-op if it gave it back when stopped and found none on resuming.
                s.give_back();
            }
            if let Some(live) = self.live.get() {
                // Takes the liveness lock only, never held while it reports.
                let client = h.client.and_then(|c| c.watch);
                h.watch
                    .into_iter()
                    .chain(client)
                    .for_each(|w| live.cancel(w));
            }
            g.wake_parked(true);
        }
        self.dispatch(g);
    }

    /// Watch slots' rustc for being stopped with `live`. Only the first call
    /// has effect.
    pub fn set_liveness(&self, live: LivenessHandle) {
        let _ = self.live.set(live);
    }

    /// Held slot `id`'s rustc or wrapper `pid` has been stopped for `stopped_for` (`stopped`),
    /// or runs again. A slot that waits on a stopped one ([`Held::waits_on_stopped`]: ctrl-Z, a
    /// debugger) stops counting against the core-token budget and
    /// the progress floor, and its token and its extra ones go back to the pool: stopped
    /// compiles can't block admission for the whole machine. The memory gate still counts it.
    /// Its rustc may hold codegen tokens of its FIFO too: if its epoch is the current one, a new
    /// epoch starts at
    /// once, as when a rustc dies, so admission is back to the full width. That new FIFO is
    /// made without the codegen tokens of every rustc of the old epoch, running or stopped, so
    /// until they end the machine is oversubscribed by those (at most `tokens` in all, however
    /// many rotations: [`Jobserver`]), plus the slots resumed: running again, a slot counts
    /// again and takes a token if there is one.
    fn slot_stopped(&self, id: u64, pid: crate::sys::Pid, stopped: bool) {
        let mut g = self.lock();
        let Some(h) = g.held.get_mut(&id) else {
            return;
        };
        if h.pid == Some(pid) {
            h.rustc_stopped = stopped;
        }
        let mut rustc = None;
        if let Some(c) = h.client.as_mut().filter(|c| c.pid == pid) {
            c.stopped = stopped;
            rustc = h.pid.filter(|_| stopped && !h.rustc_gone && !h.exited);
        }
        self.stop_changed(&mut g, id);
        drop(g);
        // Its rustc runs on: once that is gone the slot waits on the stopped wrapper.
        if let Some(rustc) = rustc {
            let adm = self.me.clone();
            let gone = move || {
                if let Some(a) = adm.upgrade() {
                    a.rustc_gone(id, rustc);
                }
            };
            // Outside the lock: one gone already runs this here and now.
            ProcWatch::global().on_exit_unless_lost(rustc, Box::new(gone));
        }
    }

    /// While compiles or build scripts wait for a slot, the test programs that have run for
    /// [`LONG_TEST`] give theirs up, the oldest first, at most half as many as there are slots
    /// at a time: how many did now. One gets none back: it runs on beside the slots.
    pub fn pass_long_tests(&self) -> u32 {
        let mut g = self.lock();
        if g.in_use() < g.total {
            return 0;
        }
        let queued = |(id, w): &(&u64, &Waiter)| w.used != Use::Test && g.q.live.contains_key(id);
        let waiting = g.waiters.iter().filter(queued).count();
        let beside = g.held.values().filter(|h| h.beside).count();
        let room = usize::try_from(g.total / 2).unwrap_or(0).max(1);
        let now = (g.clock)();
        let mut long: Vec<(Instant, u64)> = (g.held.iter())
            .filter(|(_, h)| !h.stopped && !h.borrowed && !h.exited && h.pid.is_some())
            .filter_map(|(&id, h)| h.test_since.map(|t| (t, id)))
            .filter(|&(t, _)| now.saturating_duration_since(t) >= LONG_TEST)
            .collect();
        long.sort_unstable();
        long.truncate(waiting.min(room.saturating_sub(beside)));
        for &(_, id) in &long {
            if let Some(h) = g.held.get_mut(&id) {
                h.beside = true;
            }
            self.stop_changed(&mut g, id);
        }
        u32::try_from(long.len()).unwrap_or(u32::MAX)
    }

    /// Held slot `id`'s rustc `pid` is gone.
    fn rustc_gone(&self, id: u64, pid: crate::sys::Pid) {
        let mut g = self.lock();
        if let Some(h) = g.held.get_mut(&id).filter(|h| h.pid == Some(pid)) {
            h.rustc_gone = true;
            self.stop_changed(&mut g, id);
        }
    }

    /// Whether slot `id` waits on a stopped process may have changed: it and its extra tokens
    /// stop counting, or count again.
    fn stop_changed(&self, g: &mut Inner, id: u64) {
        let Some(h) = g.held.get(&id) else {
            return;
        };
        let (stopped, pid) = (h.waits_on_stopped(), h.pid);
        if h.stopped == stopped {
            return;
        }
        tracing::debug!(?pid, stopped, "what a slot runs stopped or runs again");
        let mut counts = Vec::new();
        for (_, h) in (g.held.iter_mut()).filter(|&(&i, ref h)| i == id || h.extra == Some(id)) {
            h.stopped = stopped;
            if let Some(s) = &h.session {
                if stopped {
                    s.give_back();
                } else {
                    // Never blocks: no token free now, none is owed when it ends.
                    s.take();
                }
            }
            if !h.borrowed {
                // A borrowed slot (on a grant) was never counted.
                counts.push(h.kind);
            }
        }
        if stopped && pid.is_some() && !g.held[&id].beside {
            // Its codegen tokens are out of the old FIFO until it runs again.
            self.rotate_for(g.held[&id].session.as_ref());
        }
        for kind in counts {
            let n = g.count(kind);
            *n = if stopped { n.saturating_sub(1) } else { *n + 1 };
        }
        if stopped {
            // Its slot is free, as after a release: whoever looks for one itself looks again.
            g.wake_parked(true);
            self.wake_borrows(g);
        }
        self.dispatch(g);
    }

    /// Cargo `cargo_pid` died: its queued tickets leave the queue (their waits return `None`).
    pub fn cancel_build(&self, cargo_pid: u32) {
        let mut g = self.lock();
        g.cancel_build(cargo_pid);
        self.dispatch(&mut g);
    }

    /// Leader liveness found rustc `pid` stalled (or moving again): while stalled, its slot
    /// doesn't count toward the progress floor. The mark stays until the
    /// slot goes, also while [`SlotGuard::hold_until_exit`] holds it, unless the rustc moves
    /// again while its leader watch lasts. Admission re-checks.
    pub fn rustc_stalled(&self, pid: crate::sys::Pid, stalled: bool) {
        let mut g = self.lock();
        let mut changed = false;
        for h in g.held.values_mut() {
            if h.pid == Some(pid) && h.stalled != stalled {
                h.stalled = stalled;
                changed = true;
            }
        }
        if changed {
            if stalled {
                // The floor has room again: whoever looks for a slot itself looks again.
                g.wake_parked(true);
                self.wake_borrows(&mut g);
            }
            self.dispatch(&mut g);
        }
    }

    /// A rustc died (by a signal, or without its wrapper's `Exit`) and may have held codegen
    /// tokens: start a new jobserver epoch now. With its slot, prefer
    /// [`SlotGuard::recount`], which rotates only when that is needed.
    pub fn recount(&self) {
        if let Some(js) = self.js.get() {
            js.rotate_now();
            self.rotations_on_death.fetch_add(1, Ordering::Relaxed);
            let mut g = self.lock();
            self.dispatch(&mut g);
        }
    }

    /// [`Admission::recount`] for the rustc of slot `id`: only if its session is of the current
    /// epoch (or it has none), so the N rustc one cargo's death kills cost one rotation, not N
    /// (also a lost watcher's burst).
    fn recount_for(&self, id: u64) {
        if self.js.get().is_none() {
            return;
        }
        let mut g = self.lock();
        let session = g.held.get(&id).and_then(|h| h.session.as_ref());
        if self.rotate_for(session) {
            self.rotations_on_death.fetch_add(1, Ordering::Relaxed);
        }
        self.dispatch(&mut g);
    }

    /// Start a new jobserver epoch for a run of `session` that died or stopped, maybe holding
    /// codegen tokens: only if its epoch is current ([`Session::rotate_if_current`]); without a
    /// session (a borrowed slot), always. True if it rotated. Lock order: admission, then
    /// jobserver.
    fn rotate_for(&self, session: Option<&Session>) -> bool {
        match (session, self.js.get()) {
            (Some(s), _) => s.rotate_if_current(),
            (None, Some(js)) => {
                js.rotate_now();
                true
            }
            (None, None) => false,
        }
    }

    /// How long a slot for `used` (a queued ticket's own use) would wait for a token: queued
    /// as ticket `ticket`, at its place in the order (admitted: not at all), else (about to
    /// queue) behind every queued ticket. Its place × the mean local compile time (of the last
    /// 100; `mean` until 5 were timed) ÷ the slots that turn over, or its place ÷ the rate local
    /// compiles ended at lately (over [`RATE_WINDOW`], once [`RATE_MIN`] did) if that is longer.
    /// The slots that turn over: those admitted now ([`turning_slots`]); while a head of the
    /// other use waits on memory, this use's floor (the gate lets this use in up to it). Unless
    /// one does, at least as long as tickets waited with nothing admitted: how long a queue
    /// stands still says how long it may yet. One that needs too much memory to pass such a head
    /// waits as that does, at least as long as the oldest ticket has: the small ones that go in
    /// meanwhile say nothing of it. Tokens lent to threads come back within
    /// [`LENT_BACK`], for as many of the first in the queue, until a ticket has waited
    /// [`LENT_LATE`]: where other programs have the cores, those threads take long too. `None`
    /// with neither mean.
    pub fn queue_wait(
        &self,
        mean: Option<Duration>,
        ticket: Option<u64>,
        used: Use,
    ) -> Option<Duration> {
        self.wait_for(None, mean, ticket, used, 0)
    }

    /// [`Admission::queue_wait`] of a request of `build`: about to queue, it goes in its
    /// build's turn, behind the build's own tickets and as many of each other build. It is
    /// predicted to need `predicted` bytes.
    pub fn queue_wait_in(
        &self,
        build: &BuildId,
        mean: Option<Duration>,
        ticket: Option<u64>,
        used: Use,
        predicted: u64,
    ) -> Option<Duration> {
        self.wait_for(Some(build), mean, ticket, used, predicted)
    }

    fn wait_for(
        &self,
        build: Option<&BuildId>,
        mean: Option<Duration>,
        ticket: Option<u64>,
        used: Use,
        predicted: u64,
    ) -> Option<Duration> {
        let mut g = self.lock();
        let (used, predicted) = (ticket.and_then(|t| g.waiters.get(&t)))
            .map_or((used, predicted), |w| (w.used, w.predicted));
        let held = g
            .mem_wait
            .map(|(head, _)| g.waiters.get(&head).map_or(used, |w| w.used));
        let now = (g.clock)();
        // How long the oldest ticket waits (each fifo's front is queued: see `unqueue`).
        let oldest = (g.q.fifo_local.front())
            .map_or(Duration::ZERO, |(_, at)| now.saturating_duration_since(*at));
        let stands = g.last_admit.map_or(Duration::ZERO, |t| t.elapsed());
        let still = match held {
            Some(h) if h == used && g.waits_with_head(predicted).is_some() => stands.max(oldest),
            Some(h) if h == used => stands,
            Some(_) => Duration::ZERO,
            None => stands.min(oldest),
        }
        .as_secs_f64();
        let m = if g.compile_secs.len() >= ETA_MIN {
            g.compile_secs.iter().sum::<f64>() / g.compile_secs.len() as f64
        } else {
            mean?.as_secs_f64()
        };
        let k = match ticket {
            // It has its slot.
            Some(t) if !g.q.live.contains_key(&t) => return Some(Duration::ZERO),
            Some(t) => f64::from(g.position(t).0.max(1)),
            None => build.map_or(g.q.live.len(), |b| g.q.before_next(b)) as f64 + 1.0,
        };
        // The tokens lent to threads come back as soon as those end, not as compiles do; those
        // that did not by now belong to threads that take long.
        let soon = held.is_none() && oldest < LENT_LATE;
        let lent = (g.held.values())
            .filter(|h| soon && h.extra.is_some() && !h.stopped)
            .count() as f64;
        if k <= lent {
            return Some(LENT_BACK);
        }
        let k = k - lent;
        let turning = match held {
            Some(h) if h != used => g.floor().min(g.total),
            _ => turning_slots(g.in_use(), g.floor(), g.total, !g.q.live.is_empty()),
        };
        let by_cores = k * m / f64::from(turning.max(1));
        g.prune_done(now);
        let by_rate = match g.done_at.front() {
            Some(&first) if g.done_at.len() >= RATE_MIN => {
                let span = now.saturating_duration_since(first).as_secs_f64();
                k * span / g.done_at.len() as f64
            }
            _ => 0.0,
        };
        let wait = by_cores.max(by_rate).max(still);
        Some(Duration::from_secs_f64(wait.min(1e9)))
    }

    /// One local compile took `d` (for the ETA: the mean of the last 100), ending now (for
    /// the rate the queue moves at).
    pub fn record_compile(&self, d: Duration) {
        let mut g = self.lock();
        g.compile_secs.push_back(d.as_secs_f64());
        while g.compile_secs.len() > ETA_WINDOW {
            g.compile_secs.pop_front();
        }
        let now = (g.clock)();
        g.done_at.push_back(now);
        g.prune_done(now);
    }

    /// (memory waits, rotations on death, cargo deaths) so far.
    pub fn counters(&self) -> (u64, u64, u64) {
        (
            self.memory_waits.load(Ordering::Relaxed),
            self.rotations_on_death.load(Ordering::Relaxed),
            self.cargo_deaths.load(Ordering::Relaxed),
        )
    }

    /// A handler of cargo `cargo_pid` runs, or a slot of it is held past its handler
    /// ([`SlotGuard::hold_until_exit`]), until the guard drops. The first one watches the
    /// cargo: when it exits, [`Admission::cancel_build`] runs, and its rustc are killed
    /// (SIGTERM, then SIGKILL after `kill_grace`). Pids 0 and 1 are never watched.
    pub fn cargo(self: &Arc<Self>, cargo_pid: u32) -> CargoGuard {
        let guard = CargoGuard {
            adm: self.clone(),
            cargo_pid,
        };
        let Ok(pid) = crate::sys::Pid::try_from(cargo_pid) else {
            return guard;
        };
        // Never watched: no cargo (0, or a pid the client could not vouch for), init, or no
        // watcher (an exit couldn't be told from "can't watch").
        if pid <= 1 || !ProcWatch::global().running() {
            return guard;
        }
        {
            let mut g = self.lock();
            let c = g.cargos.entry(cargo_pid).or_insert_with(|| Cargo {
                refs: 0,
                start: procwatch::start_time(pid),
                watch: None,
                dead: false,
            });
            c.refs += 1;
            // Its pid may be a new cargo's by now, not dead.
            let now = c.dead.then(|| procwatch::start_time(pid)).flatten();
            if now.is_some() && now != c.start {
                (c.start, c.dead) = (now, false);
            } else if c.refs > 1 {
                return guard;
            }
        }
        // Outside the lock: a cargo gone already runs the callback here and now.
        let weak = self.me.clone();
        // A cargo that can't be watched is not dead: never cancel its build for that.
        let watch = ProcWatch::global().on_exit_unless_lost(
            pid,
            Box::new(move || {
                if let Some(adm) = weak.upgrade() {
                    adm.cargo_died(cargo_pid);
                }
            }),
        );
        let mut g = self.lock();
        match g.cargos.get_mut(&cargo_pid) {
            Some(c) if !c.dead => c.watch = watch,
            _ => {}
        }
        guard
    }

    /// Whether cargo `cargo_pid` died while requests of it were here.
    pub fn cargo_dead(&self, cargo_pid: u32) -> bool {
        self.lock().cargos.get(&cargo_pid).is_some_and(|c| c.dead)
    }

    fn cargo_died(&self, cargo_pid: u32) {
        let (rustcs, grace, cancelled, running) = {
            let mut g = self.lock();
            let Some(c) = g.cargos.get_mut(&cargo_pid) else {
                return;
            };
            c.dead = true;
            c.watch = None;
            let cancelled = g.cancel_build(cargo_pid);
            self.wake_borrows(&mut g);
            // Not running: its rustc exited (its `Exit`, or gone though its slot is still held
            // until its exit is seen: a normal end).
            let running: Vec<&Held> = g
                .held
                .values()
                .filter(|h| !h.exited)
                .filter(|h| h.pid.is_none_or(|p| procwatch::start_time(p) == h.start))
                .filter(|h| {
                    g.q.builds
                        .get(&h.build)
                        .is_some_and(|b| b.id.cargo_pid == cargo_pid)
                })
                .collect();
            let n = running.len();
            let rustcs: Vec<Rustc> = running
                .into_iter()
                .filter_map(|h| Some((h.pid?, h.start, false)))
                .collect();
            // Signalled below: their exits are deaths, whoever watches them.
            let pids: Vec<crate::sys::Pid> = rustcs.iter().map(|r| r.0).collect();
            for h in g.held.values_mut() {
                if h.pid.is_some_and(|p| pids.contains(&p)) {
                    h.killed = true;
                }
            }
            self.dispatch(&mut g);
            (rustcs, g.kill_grace, cancelled, n)
        };
        if cancelled == 0 && running == 0 {
            // A normal end: its last handlers were only storing outputs.
            tracing::debug!("cargo {cargo_pid} exited");
            return;
        }
        self.cargo_deaths.fetch_add(1, Ordering::Relaxed);
        // Per cargo: through the limiter (agents cancel builds by the dozen); `cargo_deaths`
        // keeps the count.
        crate::log::limited("cargo_death", |n| {
            tracing::info!(
                "cargo {cargo_pid} died with {cancelled} request(s) queued and {running} \
                 running: the queued left, {} rustc stopped{}",
                rustcs.len(),
                crate::log::more(n)
            )
        });
        if rustcs.is_empty() {
            return;
        }
        let rustcs = signal_all(&rustcs, crate::sys::SIGTERM);
        // A one-shot timer for the survivors, not a poll.
        let spawned = std::thread::Builder::new()
            .name("mmrc-kill-grace".into())
            .stack_size(64 * 1024)
            .spawn(move || {
                std::thread::sleep(grace);
                signal_all(&rustcs, crate::sys::SIGKILL);
            });
        if let Err(e) = spawned {
            // Thread exhaustion: exactly when load peaks, so through the limiter.
            crate::log::limited("kill_grace_thread", |n| {
                tracing::warn!(
                    "no thread to SIGKILL the rustc of cargo {cargo_pid} after its grace: {e}{}",
                    crate::log::more(n)
                )
            });
        }
    }

    #[cfg(test)]
    fn wakeups(&self) -> u64 {
        self.lock().wakeups
    }

    #[cfg(test)]
    fn steps(&self) -> u64 {
        self.lock().q.steps.get()
    }

    /// Simulations of the admission order so far (tests).
    #[cfg(test)]
    fn orders(&self) -> u64 {
        self.lock().q.orders.get()
    }
}

/// The slots a queue turns over at, of `total`: with tickets `queued`, those admitted now
/// (`in_use`; at least the memory gate's `floor`, which admits whatever the headroom), since
/// a queued ticket gets a slot only as one of them ends; with none queued, every slot.
fn turning_slots(in_use: u32, floor: u32, total: u32, queued: bool) -> u32 {
    if queued {
        in_use.clamp(floor.min(total), total)
    } else {
        total
    }
}

/// The default memory probe: the machine's through `sampler` (unit tests: plenty, unless a
/// test injects one).
fn default_probe(sampler: Arc<MemSampler>) -> MemProbe {
    #[cfg(not(test))]
    return Arc::new(move || sampler.sample());
    #[cfg(test)]
    let _ = sampler;
    #[cfg(test)]
    Arc::new(|| {
        Ok(MemSample {
            available: 1 << 40,
            physical: 1 << 40,
            pressure: Pressure::Normal,
        })
    })
}

/// Send `sig` to each (pid, start time, its group signalled before) still that process: its
/// group if it leads one of its own (asked now: a rustc the wrapper `exec`s makes its group after
/// it was bound), else the pid; the group a gone one led and that was signalled before (its
/// linker may outlive it; the number is no other process's while the group has members). The
/// ones signalled. Never without a start time (the number may be anyone's), never the daemon,
/// never a group the daemon is in.
fn signal_all(rustcs: &[Rustc], sig: i32) -> Vec<Rustc> {
    let (me, my_group) = (crate::sys::pid(), crate::sys::own_group());
    let mut signalled = Vec::new();
    for &(pid, start, grouped) in rustcs {
        if pid <= 1 || pid == me || start.is_none() {
            // Never ours to signal.
            continue;
        }
        let now = procwatch::start_time(pid);
        let group = grouped && now.is_none()
            || now == start && pid != my_group && crate::sys::leads_group(pid);
        if now == start || group {
            crate::sys::signal(pid, sig, group);
            signalled.push((pid, start, group));
        }
    }
    signalled
}

/// A rustc to signal: its pid, its start time, and whether its group was signalled.
type Rustc = (crate::sys::Pid, Option<u64>, bool);

/// Take whatever nudges are pending.
fn drain(rx: &UnixStream) {
    let mut buf = [0u8; 64];
    while matches!((&*rx).read(&mut buf), Ok(n) if n > 0) {}
}

/// How long the pump pauses after its wait failed, rather than spin.
const PUMP_BACKOFF: Duration = Duration::from_millis(100);

/// The pump's wait failed (unreachable while its descriptors stay open): say so, through the
/// limiter, and pause before the next try.
fn pump_backoff(e: &io::Error) {
    crate::log::limited("admission_wait", |n| {
        tracing::error!("admission pump wait: {e}{}", crate::log::more(n))
    });
    std::thread::sleep(PUMP_BACKOFF);
}

/// Block until `fifo` (if any) or `nudge` is readable, or `timeout` passes. An error if
/// `poll` fails, or reports a descriptor unusable (`POLLNVAL`, `POLLERR`): waiting again at
/// once would spin.
#[cfg(unix)]
fn wait_readable(
    fifo: Option<Waitable>,
    nudge: RawSock,
    timeout: Option<Duration>,
) -> io::Result<()> {
    let mut fds: Vec<libc::pollfd> = [Some(nudge), fifo]
        .into_iter()
        .flatten()
        .map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let until = timeout.map(|t| Instant::now() + t);
    loop {
        let left = until.map_or(-1, |u| {
            let l = u.saturating_duration_since(Instant::now());
            libc::c_int::try_from(l.as_millis()).unwrap_or(libc::c_int::MAX)
        });
        // SAFETY: poll on descriptors the caller keeps open.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, left) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if let Some(p) = fds
            .iter()
            .find(|p| p.revents & (libc::POLLNVAL | libc::POLLERR) != 0)
        {
            return Err(io::Error::other(format!(
                "descriptor {} unusable (revents {:#x})",
                p.fd, p.revents
            )));
        }
        return Ok(());
    }
}

/// Block until the semaphore `fifo` (if any) has a token or `nudge` is readable, or `timeout`
/// passes. A token the wait took is put back: the caller takes its own.
#[cfg(windows)]
fn wait_readable(
    fifo: Option<Waitable>,
    nudge: RawSock,
    timeout: Option<Duration>,
) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0};
    use windows_sys::Win32::Networking::WinSock::{
        FD_CLOSE, FD_READ, WSACloseEvent, WSACreateEvent, WSAEventSelect,
    };
    use windows_sys::Win32::System::Threading::{
        INFINITE, ReleaseSemaphore, WaitForMultipleObjects,
    };
    // SAFETY: a new event of our own, closed below.
    let ev = unsafe { WSACreateEvent() };
    if ev == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the nudge socket (non-blocking already) and our event.
    if unsafe { WSAEventSelect(nudge, ev, (FD_READ | FD_CLOSE) as i32) } != 0 {
        let e = io::Error::last_os_error();
        // SAFETY: our event.
        unsafe { WSACloseEvent(ev) };
        return Err(e);
    }
    let handles: Vec<Waitable> = [Some(ev as Waitable), fifo].into_iter().flatten().collect();
    let ms = timeout.map_or(INFINITE, |t| {
        u32::try_from(t.as_millis()).unwrap_or(INFINITE - 1)
    });
    // SAFETY: handles that stay open for the call.
    let r = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, ms) };
    let e = io::Error::last_os_error();
    // SAFETY: as above; ends the event selection before the event goes.
    unsafe {
        WSAEventSelect(nudge, 0, 0);
        WSACloseEvent(ev);
    }
    if r == WAIT_FAILED {
        return Err(e);
    }
    if let Some(sem) = fifo
        && r == WAIT_OBJECT_0 + 1
    {
        // SAFETY: the semaphore the wait took one token from.
        unsafe { ReleaseSemaphore(sem, 1, std::ptr::null_mut()) };
    }
    Ok(())
}

/// A queued request; dropping it leaves the queue (returning its token if it was admitted).
#[derive(Debug)]
pub struct Ticket {
    adm: Arc<Admission>,
    id: u64,
    /// Its token went to a [`SlotGuard`], or it left the queue.
    done: bool,
}

impl Ticket {
    /// Its id in the queue.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn booster(&self) -> Booster {
        Booster {
            adm: Arc::downgrade(&self.adm),
            id: self.id,
        }
    }

    pub fn waker(&self) -> Waker {
        Waker {
            adm: Arc::downgrade(&self.adm),
            id: self.id,
        }
    }

    /// Put it before the tickets of other folders (three of every four admissions), among its
    /// own by `rank`: the compile time after it on its build's longest chain, ms.
    pub fn prefer(&self, rank: u64) {
        self.adm.lock().q.prefer(self.id, rank);
    }

    /// Name what it compiles, for `status`.
    pub fn set_label(&self, label: &str) {
        if let Some(w) = self.adm.lock().waiters.get_mut(&self.id) {
            w.label = label.to_string();
        }
    }

    /// (k, n, eta): it is k-th to be admitted (simulated over a snapshot of the queues, at
    /// most 10,000 admissions; beyond, k is n and there is no eta), of n queued tickets; the
    /// eta is ⌈k × mean compile time ÷ cores⌉ seconds, once 5 compiles were timed. Admitted
    /// (or gone): (0, n, Some(0)).
    pub fn position(&self) -> (u32, u32, Option<u32>) {
        self.adm.lock().position(self.id)
    }

    /// What a notice says of its wait: read without blocking, so `None` while the
    /// admission lock is busy (or once the ticket left the queue).
    pub fn wait_state(
        &self,
    ) -> impl Fn() -> Option<crate::notice::WaitState> + Send + Sync + 'static {
        let (adm, id) = (Arc::downgrade(&self.adm), self.id);
        move || adm.upgrade()?.try_wait_state(id)
    }

    /// What it waits for now: memory if it is the head and admitting it would leave less than
    /// the reserve, or needs too much to pass such a head; room on its drive if that has none, else tokens.
    pub fn waiting_on(&self) -> WaitOn {
        let g = self.adm.lock();
        g.waits_on(&g.full_drives(), self.id)
    }

    /// Blocks until admitted (see the module doc for the order; a Remote ticket also needs
    /// remote in use < remote cap) or until a wake finds `give_up()` true (None; the ticket
    /// leaves the queue) or its cargo died (None). No timer.
    pub fn wait(self, give_up: &dyn Fn() -> bool) -> Option<SlotGuard> {
        self.wait_or_cancel(give_up).ok()
    }

    /// [`Ticket::wait`], telling a give-up from a cancel.
    pub fn wait_or_cancel(self, give_up: &dyn Fn() -> bool) -> Result<SlotGuard, Gone> {
        self.wait_until(give_up, None)
    }

    /// [`Ticket::wait_or_cancel`], leaving the queue at `deadline` if not admitted by then
    /// (`Gone::TimedOut`): one bounded wait, not a poll.
    pub fn wait_until(
        mut self,
        give_up: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Result<SlotGuard, Gone> {
        self.wait_keeping(give_up, deadline)
    }

    /// The slot, if the ticket was admitted by now (it leaves the queue); else `None`, and it
    /// stays queued.
    pub fn try_admitted(&mut self) -> Option<SlotGuard> {
        let mut g = self.adm.lock();
        let w = g.waiters.get(&self.id)?;
        if !w.admitted {
            return None;
        }
        let predicted = w.predicted;
        g.waiters.remove(&self.id);
        g.leave_overdue(self.id, predicted);
        self.done = true;
        Some(SlotGuard {
            adm: self.adm.clone(),
            id: self.id,
            auth: g.auth(self.id),
        })
    }

    /// [`Ticket::wait_until`], the ticket kept: given up (`Gone::GaveUp`), it stays in the
    /// queue until dropped.
    pub fn wait_keeping(
        &mut self,
        give_up: &dyn Fn() -> bool,
        deadline: Option<Instant>,
    ) -> Result<SlotGuard, Gone> {
        // Also checked once up front: the reason to give up may predate the waker.
        let mut check = true;
        // Past the deadline, `give_up` is asked at once, then at each turn among the overdue
        // that is not its own.
        let mut overdue = false;
        let mut g = self.adm.lock();
        loop {
            let w = g.waiters.get_mut(&self.id).expect("own ticket");
            let (predicted, used) = (w.predicted, w.used);
            if w.admitted {
                g.waiters.remove(&self.id);
                g.leave_overdue(self.id, predicted);
                self.done = true;
                return Ok(SlotGuard {
                    adm: self.adm.clone(),
                    id: self.id,
                    auth: g.auth(self.id),
                });
            }
            if w.cancelled {
                g.waiters.remove(&self.id);
                g.leave_overdue(self.id, predicted);
                self.done = true;
                return Err(Gone::Cancelled);
            }
            if check || w.woken {
                w.woken = false;
                check = false;
                // Outside the lock: `give_up` may take locks of its own.
                drop(g);
                if give_up() {
                    return Err(Gone::GaveUp);
                }
                g = self.adm.lock();
                continue;
            }
            let parker = w.parker.clone();
            match deadline {
                None => g = parker.wait(g).unwrap_or_else(|p| p.into_inner()),
                Some(d) => {
                    let now = Instant::now();
                    let mut left = d.saturating_duration_since(now);
                    if left.is_zero() {
                        if !std::mem::replace(&mut overdue, true) {
                            check = true;
                            continue;
                        }
                        // Leaves the queue (Drop) at its turn among the overdue.
                        match g.overdue_turn(self.id, predicted, used, now) {
                            Ok(()) => {
                                drop(g);
                                return Err(Gone::TimedOut);
                            }
                            Err(next) => {
                                check = true;
                                left = next
                                    .saturating_duration_since(now)
                                    .max(Duration::from_millis(1))
                            }
                        }
                    }
                    g = parker
                        .wait_timeout(g, left)
                        .map(|(g, _)| g)
                        .unwrap_or_else(|p| p.into_inner().0);
                }
            }
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut g = self.adm.lock();
        g.q.remove(self.id);
        g.parked.remove(&self.id);
        if let Some(w) = g.waiters.get(&self.id) {
            let predicted = w.predicted;
            g.leave_overdue(self.id, predicted);
        }
        match g.waiters.remove(&self.id) {
            Some(w) if w.admitted => self.adm.release(&mut g, self.id),
            // The pump may have been waiting for this one.
            _ => self.adm.dispatch(&mut g),
        }
    }
}

/// Holds one implicit token; dropping it returns the token to the pool (a token of a jobserver
/// epoch since retired goes into the current one).
#[derive(Debug)]
pub struct SlotGuard {
    adm: Arc<Admission>,
    id: u64,
    /// Its token's FIFO (the session itself is in its `Held`).
    auth: Option<String>,
}

impl SlotGuard {
    /// Its id: for admitted work, its grant's ([`SlotGuard::mark_grant`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// This slot's admitted work holds a grant (`MMRC_GRANT` = [`SlotGuard::id`]):
    /// compiles under it borrow ([`Admission::borrow`]) while the slot is held.
    pub fn mark_grant(&self) {
        if let Some(h) = self.adm.lock().held.get_mut(&self.id) {
            h.grant = true;
        }
    }

    /// The `--jobserver-auth=` value for the rustc this token admits: the FIFO it came from
    /// (`None` without a jobserver).
    pub fn jobserver_auth(&self) -> Option<String> {
        self.auth.clone()
    }

    /// The `--jobserver-auth=` value for the compile this token admits: a loan of its own
    /// that its codegen threads draw on, ranked `rank` (the time left on the unit's longest
    /// chain, as it compiles), looked after until this slot is dropped (see [`Admission`]'s loans); the
    /// FIFO the token came from if loans are off or one can't be made; `None` without a
    /// jobserver.
    pub fn codegen_jobserver(&self, rank: Rank) -> Option<String> {
        let auth = self.auth.clone()?;
        let adm = &self.adm;
        let Some(js) = adm
            .js
            .get()
            .filter(|_| adm.codegen_loans.load(Ordering::Relaxed))
        else {
            return Some(auth);
        };
        if let Some(x) = adm.lends().loans.get(&self.id) {
            return Some(x.loan.auth());
        }
        let loan = match js.loan(self.id, 0) {
            Ok(l) => l,
            Err(e) => {
                crate::log::limited("codegen_loan", |n| {
                    tracing::warn!("codegen loan: {e}{}", crate::log::more(n))
                });
                return Some(auth);
            }
        };
        let theirs = loan.auth();
        adm.lend(self.id, Lent::new(loan, Vec::new(), rank, true));
        Some(theirs)
    }

    /// Look after `loan`, this slot's admitted work's own token store holding a token for each
    /// of `extra`, ranked `rank`, until this slot is dropped (see [`Admission`]'s loans).
    pub fn lend_with(&self, loan: Loan, extra: Vec<SlotGuard>, rank: Rank) {
        self.adm.lend(self.id, Lent::new(loan, extra, rank, false));
    }

    /// This slot's rustc is `pid` (the wrapper's `Started`), predicted to need
    /// `predicted_rss` bytes: from now on it counts in `outstanding` by what it lacks of that.
    /// Not bound (false) if `pid` has no start time: it is gone, or can't be told from a later
    /// process with its number. Callers vet `pid` first ([`procwatch::Peer::rustc`]).
    pub fn bind_rustc(&self, pid: crate::sys::Pid, predicted_rss: u64) -> bool {
        match procwatch::start_time(pid) {
            Some(start) => self.bind_rustc_started(pid, start, predicted_rss),
            None => false,
        }
    }

    /// [`SlotGuard::bind_rustc`] with `pid`'s start time, read when it was vetted.
    pub fn bind_rustc_started(&self, pid: crate::sys::Pid, start: u64, predicted_rss: u64) -> bool {
        if pid <= 1 {
            return false;
        }
        let mut g = self.adm.lock();
        let now = (g.clock)();
        let Some(h) = g.held.get_mut(&self.id) else {
            return false;
        };
        h.pid = Some(pid);
        h.start = Some(start);
        h.since = now;
        h.rss_seen = AtomicU64::new(0);
        h.predicted = predicted_rss;
        h.exited = false;
        h.stalled = false;
        // Its earlier rustc's marks go with it, and the wrapper runs: it just said so.
        (h.rustc_stopped, h.rustc_gone) = (false, false);
        if let Some(c) = &mut h.client {
            c.stopped = false;
        }
        let old = h.watch.take();
        self.adm.stop_changed(&mut g, self.id);
        drop(g);
        // Watched for being stopped, outside the admission lock: the watch's
        // reports take it.
        let Some(live) = self.adm.live.get() else {
            return true;
        };
        if let Some(w) = old {
            live.cancel(w);
        }
        let adm = Arc::downgrade(&self.adm);
        let id = self.id;
        let watch = live.watch_stopped(
            pid,
            start,
            Box::new(move |stopped| {
                if let Some(a) = adm.upgrade() {
                    a.slot_stopped(id, pid, stopped);
                }
            }),
        );
        if let Some(w) = watch {
            let mut g = self.adm.lock();
            match g.held.get_mut(&self.id) {
                Some(h) if h.pid == Some(pid) && h.watch.is_none() => h.watch = Some(w),
                _ => {
                    drop(g);
                    live.cancel(w);
                }
            }
        }
        true
    }

    /// The wrapper `pid` (started at `start`) runs this slot's rustc: while the slot waits on
    /// it, its `Started` or its `Exit`, and it is stopped (ctrl-Z stops a build's queued wrappers
    /// too), the slot counts as one whose rustc is ([`Admission::slot_stopped`]).
    pub fn watch_client(&self, pid: crate::sys::Pid, start: u64) {
        let Some(live) = self.adm.live.get() else {
            return;
        };
        let client = Client {
            pid,
            watch: None,
            stopped: false,
        };
        match self.adm.lock().held.get_mut(&self.id) {
            Some(h) => h.client = Some(client),
            None => return,
        }
        let (adm, id) = (self.adm.me.clone(), self.id);
        let report = move |stopped| {
            if let Some(a) = adm.upgrade() {
                a.slot_stopped(id, pid, stopped);
            }
        };
        // Outside the admission lock: the watch's reports take it. Only this guard's drop takes
        // the slot away.
        let watch = live.watch_stopped(pid, start, Box::new(report));
        if let Some(h) = self.adm.lock().held.get_mut(&self.id)
            && let Some(c) = &mut h.client
        {
            c.watch = watch;
        }
    }

    /// Its rustc was killed (an `Exit` by a signal) and may have held codegen tokens: see
    /// [`Admission::recount`].
    pub fn recount(&self) {
        self.adm.recount_for(self.id);
    }

    /// Its rustc exited (the wrapper's `Exit`): it needs no more memory; admission re-checks.
    pub fn rustc_exited(&self) {
        let mut g = self.adm.lock();
        if let Some(h) = g.held.get_mut(&self.id) {
            h.exited = true;
        }
        self.adm.stop_changed(&mut g, self.id);
        self.adm.wake_borrows(&mut g);
        self.adm.dispatch(&mut g);
    }

    /// Keep the slot until `pid` exits (its handler is ending without the wrapper's `Exit`);
    /// then, as that rustc may have died holding codegen tokens, recount
    /// ([`Admission::recount`]) and release.
    pub fn hold_until_exit(self, pid: crate::sys::Pid) {
        self.hold_until_exit_with(pid, Vec::new(), true);
    }

    /// [`SlotGuard::hold_until_exit`], releasing `also` with this slot (an `Admit`'s extra
    /// tokens), and recounting only if `recount` (work that never drew codegen tokens from
    /// the FIFO lost none).
    pub fn hold_until_exit_with(self, pid: crate::sys::Pid, also: Vec<SlotGuard>, recount: bool) {
        let (start, cargo_pid) = {
            let g = self.adm.lock();
            let h = g.held.get(&self.id);
            let start = h.and_then(|h| h.start.filter(|_| h.pid == Some(pid)));
            let cargo_pid = h
                .and_then(|h| g.q.builds.get(&h.build))
                .map(|b| b.id.cargo_pid);
            (start, cargo_pid)
        };
        let gone = start.is_some() && procwatch::start_time(pid) != start;
        // Its cargo stays watched while the slot is held, not only while its handler runs: a
        // rustc held here still dies with its cargo.
        let cargo = cargo_pid.filter(|_| !gone).map(|c| self.adm.cargo(c));
        let adm = self.adm.clone();
        let id = self.id;
        let done = move || {
            // A process the daemon signalled died, whether or not `recount`.
            let killed = adm.lock().held.get(&id).is_some_and(|h| h.killed);
            if recount || killed {
                adm.recount_for(id);
            }
            drop(also);
            drop(self);
            drop(cargo);
        };
        if gone {
            // Gone already (the number may be another process's now).
            done();
            return;
        }
        ProcWatch::global().on_exit(pid, Box::new(done));
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        // Its loan's slots go after it, outside the admission lock.
        let lent = self.adm.unlend(self.id);
        {
            let mut g = self.adm.lock();
            self.adm.release(&mut g, self.id);
        }
        drop(lent);
    }
}

impl Lent {
    fn new(loan: Loan, extra: Vec<SlotGuard>, rank: Rank, codegen: bool) -> Lent {
        Lent {
            loan,
            granted: extra.len(),
            extra,
            rank,
            since: Instant::now(),
            codegen,
            unused: 0,
            hold_off: 0,
            backoff: 0,
        }
    }
}

/// A compile on a peer; see [`Admission::sending`].
#[derive(Debug)]
pub struct Sent {
    adm: Arc<Admission>,
    dir: PathBuf,
}

impl Drop for Sent {
    fn drop(&mut self) {
        let mut g = self.adm.lock();
        if let Some(n) = g.sent.get_mut(&self.dir) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                g.sent.remove(&self.dir);
            }
        }
    }
}

/// A request handler of one cargo; see [`Admission::cargo`].
#[derive(Debug)]
pub struct CargoGuard {
    adm: Arc<Admission>,
    cargo_pid: u32,
}

impl CargoGuard {
    /// Its cargo died while requests of it were here.
    pub fn dead(&self) -> bool {
        self.adm.cargo_dead(self.cargo_pid)
    }
}

impl Drop for CargoGuard {
    fn drop(&mut self) {
        let watch = {
            let mut g = self.adm.lock();
            let Some(c) = g.cargos.get_mut(&self.cargo_pid) else {
                return;
            };
            c.refs = c.refs.saturating_sub(1);
            if c.refs > 0 {
                return;
            }
            g.cargos.remove(&self.cargo_pid).and_then(|c| c.watch)
        };
        if let Some(w) = watch {
            ProcWatch::global().cancel(w);
        }
    }
}

/// Raises a ticket to the boosted queue; a no-op once it is admitted or gone.
#[derive(Clone, Debug)]
pub struct Booster {
    adm: Weak<Admission>,
    id: u64,
}

impl Booster {
    pub fn boost(&self) {
        let Some(adm) = self.adm.upgrade() else {
            return;
        };
        let mut g = adm.lock();
        g.q.boost(self.id);
    }

    /// Put its ticket first ([`Ticket::prefer`]): a compile of the folder that goes first waits
    /// for this one.
    pub fn prefer(&self) {
        if let Some(adm) = self.adm.upgrade() {
            adm.lock().q.prefer(self.id, u64::MAX);
        }
    }
}

/// Wakes a waiting ticket so it re-checks its `give_up`; a no-op once it is admitted or gone.
#[derive(Clone, Debug)]
pub struct Waker {
    adm: Weak<Admission>,
    id: u64,
}

impl Waker {
    /// Whether its ticket still waits (a wake would reach it).
    pub fn pending(&self) -> bool {
        self.adm.upgrade().is_some_and(|adm| {
            adm.lock()
                .waiters
                .get(&self.id)
                .is_some_and(|w| !w.admitted)
        })
    }

    pub fn wake(&self) {
        let Some(adm) = self.adm.upgrade() else {
            return;
        };
        let mut g = adm.lock();
        let Some(w) = g.waiters.get_mut(&self.id).filter(|w| !w.admitted) else {
            return;
        };
        w.woken = true;
        let parker = w.parker.clone();
        g.wakeups += 1;
        parker.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::sys::fs::OpenOptionsExt;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A request past its deadline leaves at its turn, whether or not the queue moved.
    fn pool(cores: u32, remote_cap: u32) -> Arc<Admission> {
        let adm = Admission::new(cores, remote_cap, None);
        adm.set_stuck_after(Duration::ZERO);
        adm
    }

    /// Wait for `t` on its own thread, report `tag` on `tx` once admitted, and hold the slot
    /// until `hold` says so (or its sender is gone).
    fn waiter(
        t: Ticket,
        tag: u32,
        tx: mpsc::Sender<u32>,
        hold: mpsc::Receiver<()>,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let g = t.wait(&|| false).unwrap();
            tx.send(tag).unwrap();
            let _ = hold.recv();
            drop(g);
        })
    }

    #[test]
    fn boosted_ticket_admitted_before_earlier_unboosted() {
        let adm = pool(1, 1);
        let held = adm.acquire(Kind::Local);
        let (t1, t2) = (adm.ticket(Kind::Local), adm.ticket(Kind::Local));
        t2.booster().boost();
        let (tx, rx) = mpsc::channel();
        let (h1, r1) = mpsc::channel();
        let (h2, r2) = mpsc::channel();
        let threads = [waiter(t1, 1, tx.clone(), r1), waiter(t2, 2, tx, r2)];
        drop(held);
        assert_eq!(rx.recv().unwrap(), 2);
        assert_eq!(adm.waiting(), 1, "t1 still queued");
        h2.send(()).unwrap();
        assert_eq!(rx.recv().unwrap(), 1);
        h1.send(()).unwrap();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(adm.summary().local_in_use, 0);
    }

    #[test]
    fn wake_with_give_up_leaves_queue_and_next_is_admitted() {
        let adm = pool(1, 1);
        let held = adm.acquire(Kind::Local);
        let (t1, t2) = (adm.ticket(Kind::Local), adm.ticket(Kind::Local));
        let waker = t1.waker();
        let quit = Arc::new(AtomicBool::new(false));
        let q = quit.clone();
        let gave_up = std::thread::spawn(move || t1.wait(&|| q.load(Ordering::SeqCst)).is_none());
        // A wake with no reason to give up keeps it queued.
        waker.wake();
        assert_eq!(adm.waiting(), 2);
        quit.store(true, Ordering::SeqCst);
        waker.wake();
        assert!(gave_up.join().unwrap());
        assert_eq!(adm.waiting(), 1);
        waker.wake(); // gone: a no-op
        drop(held);
        let g = t2.wait(&|| false).expect("next admitted");
        assert_eq!(adm.summary().local_in_use, 1);
        drop(g);
        assert_eq!(adm.summary().local_in_use, 0);
    }

    #[test]
    fn boost_after_admission_is_noop() {
        let adm = pool(1, 1);
        let t = adm.ticket(Kind::Local);
        let b = t.booster();
        let g = t.wait(&|| false).unwrap();
        let (t1, t2) = (adm.ticket(Kind::Local), adm.ticket(Kind::Local));
        b.boost();
        assert_eq!(adm.waiting(), 2);
        drop(g);
        // The order is unchanged: t1 was admitted, not t2.
        t2.waker().wake();
        assert!(t2.wait(&|| true).is_none(), "t2 was not admitted");
        let g1 = t1.wait(&|| false).unwrap();
        drop(g1);
        drop(adm);
        b.boost(); // the pool is gone: a no-op
    }

    #[test]
    fn release_wakes_only_the_head() {
        let adm = pool(1, 1);
        let held = adm.acquire(Kind::Local);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let mut wakers = Vec::new();
        let mut threads = Vec::new();
        for _ in 0..50 {
            let t = adm.ticket(Kind::Local);
            wakers.push(t.waker());
            let (tx, stop) = (tx.clone(), stop.clone());
            threads.push(std::thread::spawn(move || {
                let g = t.wait(&|| stop.load(Ordering::SeqCst));
                if g.is_some() {
                    tx.send(()).unwrap();
                }
                // Held until every other waiter has given up.
                while !stop.load(Ordering::SeqCst) {
                    std::thread::park();
                }
                drop(g);
            }));
        }
        assert_eq!(adm.waiting(), 50);
        let before = adm.wakeups();
        drop(held);
        rx.recv().unwrap();
        assert_eq!(adm.wakeups() - before, 1);
        assert_eq!(adm.waiting(), 49);
        stop.store(true, Ordering::SeqCst);
        for w in &wakers {
            w.wake();
        }
        for t in threads {
            t.thread().unpark();
            t.join().unwrap();
        }
        assert_eq!(adm.waiting(), 0);
        assert_eq!(adm.summary().local_in_use, 0);
    }

    #[test]
    fn resize_grows_and_shrinks_without_revoking() {
        let adm = pool(2, 2);
        let (a, b) = (adm.acquire(Kind::Local), adm.acquire(Kind::Local));
        adm.resize(1, 1);
        let s = adm.summary();
        assert_eq!((s.total, s.local_in_use), (1, 2), "nothing revoked");
        let (t1, t2) = (adm.ticket(Kind::Local), adm.ticket(Kind::Local));
        let (tx, rx) = mpsc::channel();
        let (h1, r1) = mpsc::channel();
        let (h2, r2) = mpsc::channel();
        let threads = [waiter(t1, 1, tx.clone(), r1), waiter(t2, 2, tx, r2)];
        drop(a);
        assert_eq!(adm.waiting(), 2, "a token over the new size is still out");
        drop(b);
        assert_eq!(rx.recv().unwrap(), 1);
        assert_eq!(adm.waiting(), 1, "one at a time");
        assert_eq!(adm.summary().local_in_use, 1);
        // Growing admits the other at once.
        adm.resize(2, 2);
        assert_eq!(rx.recv().unwrap(), 2);
        h1.send(()).unwrap();
        h2.send(()).unwrap();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(adm.summary().local_in_use, 0);
    }

    /// Low power caps peers' compiles below the configured share; a resize keeps the cap, and
    /// lifting it restores the configured share.
    #[test]
    fn power_cap_lowers_the_remote_share() {
        let adm = pool(8, 6);
        assert_eq!(adm.remote_available(), 6);
        adm.set_power_cap(Some(2));
        assert_eq!(adm.remote_available(), 2);
        adm.resize(8, 5);
        assert_eq!(adm.remote_available(), 2, "the cap holds across a reload");
        adm.set_power_cap(None);
        assert_eq!(adm.remote_available(), 5);
    }

    /// The slots a draining predecessor still holds come out of the pool, beside those of
    /// compiles outside mmrc, until it gives them back.
    #[test]
    fn a_draining_predecessor_takes_slots() {
        let adm = Admission::new(8, 0, None);
        adm.set_external(2);
        adm.set_predecessor(3);
        let s = adm.summary();
        assert_eq!((s.total, s.external), (3, 5));
        adm.set_predecessor(0);
        assert_eq!(adm.summary().total, 6);
    }

    /// Compiles outside mmrc take slots out of the pool, local and remote alike, never
    /// below one; a reload keeps them out, and giving them back restores the pool.
    #[test]
    fn external_load_takes_slots() {
        let adm = pool(8, 6);
        adm.set_external(5);
        let s = adm.summary();
        assert_eq!((s.total, s.external), (3, 5));
        assert_eq!(adm.remote_available(), 3, "peers see the smaller pool");
        let held: Vec<_> = (0..3)
            .filter_map(|_| adm.try_acquire(Kind::Local))
            .collect();
        assert_eq!(held.len(), 3);
        assert!(adm.try_acquire(Kind::Local).is_none());
        adm.resize(10, 6);
        assert_eq!(adm.summary().total, 5, "the load stays out across a reload");
        adm.set_external(20);
        assert_eq!(adm.summary().total, 1);
        drop(held);
        adm.set_external(0);
        assert_eq!(adm.summary().total, 10);
        assert_eq!(adm.remote_available(), 6);
    }

    #[test]
    fn remote_share_capped() {
        let adm = pool(4, 1);
        assert_eq!(adm.remote_available(), 1);
        let r1 = adm.ticket(Kind::Remote);
        let r2 = adm.ticket(Kind::Remote);
        let l1 = adm.ticket(Kind::Local);
        let l2 = adm.ticket(Kind::Local);
        let [r1, _l1, _l2] = [r1, l1, l2].map(|t| t.wait(&|| false).expect("admitted"));
        let s = adm.summary();
        assert_eq!((s.local_in_use, s.remote_in_use), (2, 1));
        assert_eq!(
            adm.waiting(),
            1,
            "the second Remote waits with a token free"
        );
        assert_eq!(adm.remote_available(), 0);
        assert!(adm.try_acquire(Kind::Remote).is_none());
        // A Local request is not held up by the capped Remote one.
        drop(adm.try_acquire(Kind::Local).expect("the free token"));
        drop(r1);
        let g = r2.wait(&|| false).expect("admitted once the share is free");
        assert_eq!(adm.summary().remote_in_use, 1);
        drop(g);
    }

    /// The remote share is capped by the config's `serve_slots` on a machine with more cores
    /// (`Welcome.slots`).
    #[test]
    fn remote_available_capped_at_serve_slots() {
        let cfg = crate::config::Config {
            cores: Some(8),
            serve_slots: Some(2),
            ..Default::default()
        };
        let adm = pool(cfg.cores() as u32, cfg.serve_slots());
        assert!(adm.remote_available() <= 2);
        let _l: Vec<_> = (0..7).map(|_| adm.acquire(Kind::Local)).collect();
        assert_eq!(adm.remote_available(), 1, "one token left");
    }

    #[test]
    fn release_on_panic() {
        let adm = pool(1, 1);
        let a = adm.clone();
        let _ = std::thread::spawn(move || {
            let _g = a.acquire(Kind::Local);
            panic!("boom");
        })
        .join();
        assert_eq!(adm.summary().local_in_use, 0);
        assert!(adm.try_acquire(Kind::Local).is_some());
    }

    /// With a jobserver every admitted compile holds a token of its FIFO, and when codegen
    /// threads hold the rest the pump hands the next token returned to the head ticket.
    #[cfg(unix)]
    #[test]
    fn tokens_come_from_the_fifo_and_the_pump_hands_them_on() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 2, Some(js.clone()));
        let fifo = js.path();
        let mut codegen = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let a = adm.acquire(Kind::Local);
        assert_eq!(a.jobserver_auth(), Some(format!("fifo:{}", fifo.display())));
        // A codegen thread of `a`'s rustc takes the last token.
        codegen.read_exact(&mut [0u8; 1]).unwrap();
        assert!(
            adm.try_acquire(Kind::Local).is_none(),
            "no token in the FIFO"
        );
        let (tx, rx) = mpsc::channel();
        let (release, hold) = mpsc::channel();
        let th = waiter(adm.ticket(Kind::Local), 1, tx, hold);
        assert_eq!(adm.waiting(), 1);
        codegen.write_all(b"+").unwrap();
        assert_eq!(rx.recv().unwrap(), 1, "the pump handed the token on");
        drop(release);
        th.join().unwrap();
        drop(a);
        assert_eq!(adm.summary().local_in_use, 0);
        let mut b = [0u8; 8];
        assert_eq!(codegen.read(&mut b).unwrap(), 2, "every token is back");
        codegen.write_all(b"++").unwrap();
    }

    /// A compile's codegen threads draw on a loan of its own: lent the pool's idle tokens while
    /// its tokens are all in use and nothing waits, each counted in use; a token given back
    /// while a compile waits goes to that compile; every token is back once its slot goes,
    /// also those its rustc never gave back.
    #[cfg(unix)]
    #[test]
    fn codegen_loans_count_in_the_pool_and_give_way_to_queued_compiles() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 4, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(4, 4, Some(js.clone()));
        let a = adm.acquire(Kind::Local);
        let auth = a.codegen_jobserver(Rank::fixed(1000)).unwrap();
        assert_ne!(Some(auth.clone()), a.jobserver_auth(), "a loan of its own");
        assert_eq!(
            a.codegen_jobserver(Rank::fixed(1000)),
            Some(auth.clone()),
            "one per slot"
        );
        let path = PathBuf::from(auth.strip_prefix("fifo:").unwrap());
        let mut loan = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        // Its codegen threads take what is lent, up to the whole pool.
        let mut taken = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while taken < 3 {
            assert!(Instant::now() < deadline, "lent only {taken} of 3");
            match loan.read(&mut [0u8; 8]) {
                Ok(n) => taken += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("{e}"),
            }
        }
        std::thread::sleep(LEND_TICK * 3);
        assert_eq!(taken, 3);
        assert_eq!(adm.idle_tokens(), 0, "codegen threads count in the pool");
        assert!(adm.try_acquire(Kind::Local).is_none());
        // A compile queues: the next codegen token given back goes to it.
        let t = adm.ticket(Kind::Local);
        loan.write_all(b"+").unwrap();
        let g = t.wait(&|| false).expect("admitted on a token taken back");
        assert_eq!(adm.summary().local_in_use, 4);
        drop(g);
        // The slot goes with two tokens unreturned: all four are back in the FIFO.
        drop(a);
        assert_eq!(adm.summary().local_in_use, 0);
        assert_eq!(js.available(), 4);
        assert!(!path.exists(), "the loan is gone with its slot");
    }

    /// A daemon that only drains beside its successor lends no idle slot to the compiles it has
    /// left, and takes back what they don't use: the successor leaves free what is held here.
    #[cfg(unix)]
    #[test]
    fn a_daemon_that_gives_way_keeps_no_idle_slot() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 6, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(6, 6, Some(js));
        let until = |what: &str, n: u32| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while adm.local_in_use() != n {
                assert!(Instant::now() < deadline, "{what}: {}", adm.local_in_use());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let a = adm.acquire(Kind::Local);
        let auth = a.codegen_jobserver(Rank::fixed(1000)).unwrap();
        let mut loan = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(auth.strip_prefix("fifo:").unwrap())
            .unwrap();
        // Its threads use two; it is lent the rest as well.
        let mut taken = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while taken < 2 {
            assert!(Instant::now() < deadline, "lent only {taken}");
            match loan.read(&mut [0u8; 1]) {
                Ok(n) => taken += n,
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        adm.give_way();
        until("itself and the two in use", 3);
        loan.write_all(b"+").unwrap();
        until("one came back", 2);
        std::thread::sleep(LEND_TICK * 5);
        assert_eq!(adm.local_in_use(), 2, "nothing is lent again");
    }

    /// With loans off, a compile's codegen threads draw on the FIFO its token came from.
    #[cfg(unix)]
    #[test]
    fn codegen_loans_off_share_the_fifo() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 2, Some(js.clone()));
        adm.set_codegen_loans(false);
        let a = adm.acquire(Kind::Local);
        assert_eq!(a.codegen_jobserver(Rank::default()), a.jobserver_auth());
        let counted = Admission::new(2, 2, None);
        assert_eq!(
            counted
                .acquire(Kind::Local)
                .codegen_jobserver(Rank::default()),
            None
        );
    }

    /// Admitted work keeps the tokens of its grant while they sit unused; they go back once a
    /// compile waits.
    #[cfg(unix)]
    #[test]
    fn a_loan_keeps_its_grant_until_a_compile_waits() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 4, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(4, 4, Some(js.clone()));
        let main = adm.acquire(Kind::Local);
        let own = BuildId::default_for(Kind::Local);
        let extra: Vec<SlotGuard> = (0..2)
            .map(|_| adm.try_acquire_extra(&own, main.id()).expect("free tokens"))
            .collect();
        let loan = js.loan(main.id(), extra.len()).unwrap();
        main.lend_with(loan, extra, Rank::fixed(1000));
        std::thread::sleep(LEND_TICK * (UNUSED_TICKS + 4));
        assert_eq!(adm.summary().local_in_use, 3, "the grant stays, unused");
        let a = (adm.ticket(Kind::Local).wait(&|| false)).expect("the token left over");
        let b = (adm.ticket(Kind::Local).wait(&|| false)).expect("on a granted token taken back");
        // They go back one after the other, and the first lets it in.
        let deadline = Instant::now() + Duration::from_secs(10);
        while adm.summary().local_in_use != 3 {
            let used = adm.summary().local_in_use;
            assert!(
                Instant::now() < deadline,
                "both idle granted tokens go back: {used} in use"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        drop((a, b, main));
        assert_eq!(adm.summary().local_in_use, 0);
        assert_eq!(js.available(), 4);
    }

    /// A loan's rank is the time left on its unit's chain: its own compile counts down as it
    /// runs, what is built after it stays; so a compile far into a long chain ranks below a
    /// fresh one whose chain has more left.
    #[test]
    fn a_loans_rank_shrinks_as_its_compile_runs() {
        let s = Duration::from_secs;
        let r = Rank::chain(Some(s(30)), Some(s(10)));
        assert_eq!(r.left(Duration::ZERO), 30_000);
        assert_eq!(r.left(s(4)), 26_000);
        assert_eq!(
            r.left(s(25)),
            20_000,
            "past its own compile, the chain after it is left"
        );
        assert_eq!(
            Rank::chain(Some(s(30)), None).left(s(25)),
            30_000,
            "no compile time: fixed"
        );
        assert_eq!(Rank::chain(None, Some(s(8))).left(s(3)), 5_000);
        assert_eq!(Rank::chain(None, None).left(Duration::ZERO), 0);
        assert_eq!(
            Rank::chain(Some(s(5)), Some(s(9))).left(Duration::ZERO),
            5_000
        );
        let far = Rank::chain(Some(s(30)), Some(s(28)));
        let fresh = Rank::chain(Some(s(15)), Some(s(5)));
        assert!(far.left(Duration::ZERO) > fresh.left(Duration::ZERO));
        assert!(far.left(s(20)) < fresh.left(Duration::ZERO));
    }

    /// A resize starts a new epoch with the new count; tokens of the old one are dropped when
    /// returned.
    #[cfg(unix)]
    #[test]
    fn resize_with_jobserver_refills_in_a_new_epoch() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 2, Some(js.clone()));
        let a = adm.acquire(Kind::Local);
        let old = js.path();
        adm.resize(3, 3);
        assert_ne!(js.path(), old);
        assert_eq!(js.tokens(), 3);
        let b = adm.acquire(Kind::Local);
        assert_eq!(
            b.jobserver_auth(),
            Some(format!("fifo:{}", js.path().display()))
        );
        drop((a, b));
        assert!(!old.exists(), "the old epoch went with its last run");
        let mut f = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(js.path())
            .unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(f.read(&mut buf).unwrap(), 3);
        f.write_all(b"+++").unwrap();
    }

    const GIB: u64 = 1 << 30;

    fn build(n: u32) -> BuildId {
        BuildId {
            cargo_pid: 0,
            target_dir: PathBuf::from(format!("/t/{n}")),
        }
    }

    /// A memory probe a test sets: (the probe, its value).
    fn memory(adm: &Admission, available: u64, physical: u64) -> Arc<Mutex<MemSample>> {
        let mem = Arc::new(Mutex::new(MemSample {
            available,
            physical,
            pressure: Pressure::Normal,
        }));
        let m = mem.clone();
        adm.set_memory(Arc::new(move || Ok(*m.lock().unwrap())));
        mem
    }

    /// A pid no process has (one that ran and was reaped).
    fn gone_pid() -> crate::sys::Pid {
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id() as crate::sys::Pid;
        c.wait().unwrap();
        pid
    }

    /// Whether `t` was admitted (it left the queue with a token).
    fn admitted(t: &Ticket) -> bool {
        t.adm.lock().waiters.get(&t.id).is_some_and(|w| w.admitted)
    }

    /// Beyond the progress floor (2 here), the head waits until the headroom covers it.
    #[test]
    fn memory_gate_holds_head_until_headroom() {
        let adm = pool(4, 4);
        let mem = memory(&adm, 8 * GIB, 64 * GIB);
        let reserve = memory::reserve(64 * GIB);
        let need = 3 * GIB / 2;
        // Not bound to a rustc yet: each counts at its prediction.
        let a: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), need);
                assert!(admitted(&t));
                t.wait(&|| false).unwrap()
            })
            .collect();
        // 8 − 3 − 1.5 = 3.5 < 4.
        let b = adm.ticket_for(Kind::Local, build(3), need);
        assert!(!admitted(&b));
        assert_eq!(
            b.waiting_on(),
            WaitOn::Memory {
                need,
                headroom: 8 * GIB - 2 * need - reserve,
                small: 8 * GIB - 2 * need - reserve,
            }
        );
        assert_eq!(adm.remote_available(), 0, "peers send none for its tokens");
        assert_eq!(adm.counters().0, 1, "one memory wait");
        // try_acquire is gated too.
        assert!(adm.try_acquire_for(Kind::Local, &build(4), need).is_none());
        // 10 − 3 − 1.5 = 5.5 ≥ 4: the pump's resample sees it.
        mem.lock().unwrap().available = 10 * GIB;
        let g = b.wait(&|| false).expect("admitted once memory is free");
        assert_eq!(adm.remote_available(), 1);
        drop((a, g));
        assert_eq!(adm.summary().local_in_use, 0);
    }

    /// Small compiles pass a head that waits on memory, so slots don't stand idle behind it;
    /// one that needs more than there is doesn't, nor any while memory is under pressure.
    #[test]
    fn small_compiles_pass_a_head_waiting_on_memory() {
        let adm = pool(8, 8);
        let mem = memory(&adm, 10 * GIB, 64 * GIB);
        let take = |i, need| {
            let t = adm.ticket_for(Kind::Local, build(i), need);
            t.wait(&|| false).unwrap()
        };
        let running = [take(1, 2 * GIB), take(2, 2 * GIB)];
        // 2 GiB are left beyond the reserve.
        let head = adm.ticket_for(Kind::Local, build(3), 6 * GIB);
        let large = adm.ticket_for(Kind::Local, build(4), 3 * GIB);
        assert!(!admitted(&head) && !admitted(&large));
        mem.lock().unwrap().pressure = Pressure::Warn;
        let small = adm.ticket_for(Kind::Local, build(5), GIB / 2);
        assert!(!admitted(&small), "memory is under pressure");
        mem.lock().unwrap().pressure = Pressure::Normal;
        let small = small.wait(&|| false).unwrap();
        // Another of the head's own build, queued behind it.
        let sibling = adm.ticket_for(Kind::Local, build(3), GIB / 2);
        assert!(admitted(&sibling));
        assert!(!admitted(&head) && !admitted(&large));
        drop((running, small));
    }

    /// One too large to pass a head that waits on memory waits as long as that does, however
    /// many small ones go in meanwhile: that is its estimate, and memory is what it is told.
    /// (Seen: a compile that needed 13 GB waited 25 minutes at "3 of 22, ~7 s", and went to no
    /// other machine as it would start here sooner.)
    #[test]
    fn a_large_compile_behind_a_head_waiting_on_memory_expects_to_wait_as_long() {
        let s = Duration::from_secs;
        let adm = pool(8, 8);
        let (base, offset) = (Instant::now(), Arc::new(Mutex::new(Duration::ZERO)));
        let o = offset.clone();
        adm.set_clock(Arc::new(move || base + *o.lock().unwrap()));
        let _mem = memory(&adm, 10 * GIB, 64 * GIB);
        let take = |i, need| {
            let t = adm.ticket_for(Kind::Local, build(i), need);
            t.wait(&|| false).unwrap()
        };
        let running = [take(1, 2 * GIB), take(2, 2 * GIB)];
        let head = adm.ticket_for(Kind::Local, build(3), 6 * GIB);
        let large = adm.ticket_for(Kind::Local, build(4), 5 * GIB);
        *offset.lock().unwrap() += s(600);
        let small = take(5, GIB / 4);
        for _ in 0..5 {
            adm.record_compile(s(1));
        }
        let new = |need| {
            let b = build(6);
            (adm.queue_wait_in(&b, Some(s(1)), None, Use::Compile, need)).unwrap()
        };
        let queued = |t: &Ticket| adm.queue_wait(None, Some(t.id()), Use::Compile).unwrap();
        assert!(queued(&head) >= s(600) && queued(&large) >= s(600));
        assert!(new(5 * GIB) >= s(600), "one about to queue");
        assert!(new(GIB / 4) < s(60), "a small one passes");
        for t in [&head, &large] {
            assert!(matches!(t.waiting_on(), WaitOn::Memory { .. }));
            // `None` while the pump has the lock.
            let told = std::iter::repeat_with(|| adm.try_wait_state(t.id()));
            let told = told.flatten().next().unwrap();
            assert!(matches!(told, crate::notice::WaitState::Memory { .. }));
        }
        drop((running, small));
    }

    /// A build script known to be quick waits on no memory, whatever waits before it, unless
    /// pressure is critical.
    #[test]
    fn a_trifle_waits_on_no_memory() {
        let adm = pool(8, 8);
        let mem = memory(&adm, GIB, 64 * GIB);
        let ask = |i, need, used| adm.ticket_using(Kind::Local, build(i), need, used);
        let running: Vec<SlotGuard> = (1..=2)
            .flat_map(|i| [(i, Use::Compile), (i + 2, Use::Work)])
            .map(|(i, used)| ask(i, 2 * GIB, used).wait(&|| false).unwrap())
            .collect();
        let head = ask(5, 2 * GIB, Use::Compile);
        let script = ask(6, GIB / 4, Use::Work);
        assert!(!admitted(&head) && !admitted(&script), "no memory");
        mem.lock().unwrap().pressure = Pressure::Warn;
        let quick = ask(7, TRIFLE, Use::Work);
        assert!(admitted(&quick));
        mem.lock().unwrap().pressure = Pressure::Critical;
        let late = ask(8, TRIFLE, Use::Work);
        assert!(!admitted(&late), "nothing goes in now");
        mem.lock().unwrap().pressure = Pressure::Normal;
        late.wait(&|| false).unwrap();
        assert!(!admitted(&head) && !admitted(&script));
        drop((running, quick));
    }

    /// `adm`'s drive 1 runs low, taking `compiles` at once: the target dirs of builds 1 to 9 are
    /// on it, those of the others on drive 2, which has room.
    fn low_drive(adm: &Admission, compiles: u32) {
        let dirs = (1..20).map(|n| (build(n).target_dir, if n < 10 { 1 } else { 2 }));
        let low = LowDrive {
            dev: 1,
            free: 9 * GIB,
            compiles,
        };
        adm.set_low_drives(vec![low], dirs.collect(), Some(2));
    }

    /// While a drive runs low only so many compiles that write there run at once; each that ends
    /// lets the next in, those for other drives, build scripts and tests go in past them, and
    /// they all go in once the drive has room again.
    #[test]
    fn a_low_drive_takes_few_compiles_at_once() {
        let adm = pool(8, 8);
        low_drive(&adm, 2);
        assert_eq!(adm.lowest_drive().map(|l| l.compiles), Some(2));
        let ask = |n| adm.ticket_for(Kind::Local, build(n), 0);
        let first = ask(1).wait(&|| false).unwrap();
        let second = ask(2).wait(&|| false).unwrap();
        let waiting: Vec<Ticket> = (3..=6).map(ask).collect();
        let now = || waiting.iter().filter(|t| admitted(t)).count();
        assert_eq!(now(), 0);
        let on = WaitOn::Drive {
            free: 9 * GIB,
            running: 2,
        };
        assert_eq!(waiting[0].waiting_on(), on);
        assert!(!adm.build_can_start(&build(7), 0, Use::Compile));
        assert!(adm.build_can_start(&build(12), 0, Use::Compile));
        let elsewhere = ask(11);
        let script = adm.ticket_using(Kind::Local, build(8), 0, Use::Work);
        assert!(admitted(&elsewhere) && admitted(&script));
        drop(first);
        assert_eq!(now(), 1, "one ended, one goes in");
        adm.set_low_drives(Vec::new(), HashMap::new(), None);
        assert_eq!(now(), 4, "room again");
        assert_eq!(adm.lowest_drive(), None);
        drop((second, elsewhere, script));
    }

    /// However full the drive one compile runs, then the next: builds end, if slowly. A compile
    /// that a running test waits for on a grant waits its turn too, and has it.
    #[test]
    fn a_full_drive_still_takes_one_compile() {
        let adm = pool(4, 4);
        low_drive(&adm, 0);
        let test = adm.ticket_using(Kind::Local, build(9), 0, Use::Work);
        let test = test.wait(&|| false).unwrap();
        let mut last = None;
        for n in 1..=5 {
            let next = adm.ticket_for(Kind::Local, build(n), 0);
            assert_eq!(admitted(&next), last.is_none(), "{n}");
            drop(last.take());
            last = Some(next.wait(&|| false).unwrap());
        }
        let (tx, rx) = mpsc::channel();
        let a = adm.clone();
        let borrower = std::thread::spawn(move || {
            let on_wait = |on| tx.send(Some(on)).unwrap();
            let b = build(9);
            let r = a.borrow(&b, 0, Use::Compile, None, &|| false, None, &on_wait);
            tx.send(None).unwrap();
            r.is_ok()
        });
        let on = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(matches!(on, Some(WaitOn::Drive { .. })), "{on:?}");
        drop(last);
        assert!(borrower.join().unwrap(), "never went in");
        drop(test);
    }

    /// Compiles sent to peers write their results here: with a drive low fewer are away at once,
    /// none once only one may run here, but for what can run nowhere else.
    #[test]
    fn a_low_drive_limits_what_is_sent_away() {
        let adm = pool(8, 8);
        let b = build(1);
        let many: Vec<Sent> = (0..5).map(|_| adm.sending(&b)).collect();
        assert!(adm.may_send(&b, false), "no drive is low");
        assert_eq!(adm.target_dirs(), std::slice::from_ref(&b.target_dir));
        drop(many);
        low_drive(&adm, 3);
        let one = adm.sending(&b);
        assert!(adm.may_send(&b, false));
        let two = adm.sending(&build(2));
        assert!(!adm.may_send(&b, false), "of the drive, not the dir");
        assert!(adm.may_send(&b, true) && adm.may_send(&build(11), false));
        drop((one, two));
        low_drive(&adm, 1);
        assert!(!adm.may_send(&b, false) && adm.may_send(&b, true));
    }

    /// While the queue waits on memory, a request small enough to pass the head has its slot at
    /// once, and [`Admission::can_start_now`] says so; a larger one, and any while memory is under
    /// pressure, queues.
    #[test]
    fn a_small_request_goes_in_past_a_head_waiting_on_memory() {
        let adm = pool(8, 8);
        let mem = memory(&adm, 10 * GIB, 64 * GIB);
        let request = |need| {
            let can = adm.can_start_now(need, Use::Compile);
            let got = adm.try_acquire_for(Kind::Local, &build(9), need);
            assert_eq!(can, got.is_some(), "{need}");
            got
        };
        let take = |i| {
            let t = adm.ticket_for(Kind::Local, build(i), 2 * GIB);
            t.wait(&|| false).unwrap()
        };
        let mut running = vec![take(1), take(2)];
        // 2 GiB are left beyond the reserve.
        let head = adm.ticket_for(Kind::Local, build(3), 3 * GIB);
        assert!(!admitted(&head));
        assert!(request(5 * GIB / 2).is_none(), "larger than what is left");
        mem.lock().unwrap().pressure = Pressure::Warn;
        assert!(request(GIB / 2).is_none(), "memory is under pressure");
        mem.lock().unwrap().pressure = Pressure::Normal;
        let small = [request(GIB / 2), request(GIB / 2), request(GIB / 4)];
        assert!(small.iter().all(Option::is_some));
        // It counts as passing the head: the head would fit but for these, so no more go in.
        running.pop();
        assert!(admitted(&head), "the 2 GiB and what was left");
        let next = adm.ticket_for(Kind::Local, build(4), 3 * GIB);
        assert!(!admitted(&next));
        assert!(request(GIB / 4).is_none(), "{:?}", next.waiting_on());
    }

    /// Codegen threads draw on the slots that stand idle while the queue waits on memory: all but
    /// one, none for admitted work's threads, and none once memory is short.
    #[test]
    fn idle_slots_go_to_codegen_threads_while_the_queue_waits_on_memory() {
        let adm = pool(6, 6);
        let mem = memory(&adm, 10 * GIB, 64 * GIB);
        let take = |i| {
            let t = adm.ticket_for(Kind::Local, build(i), 2 * GIB);
            t.wait(&|| false).unwrap()
        };
        let running = [take(1), take(2)];
        let head = adm.ticket_for(Kind::Local, build(3), 6 * GIB);
        assert!(!admitted(&head));
        let owner = running[0].id;
        assert!(adm.lend_token(owner, false).is_none(), "admitted work's");
        let mut lent: Vec<_> = (0..6).filter_map(|_| adm.lend_token(owner, true)).collect();
        assert_eq!(lent.len(), 3, "one of the 4 idle stays");
        lent.pop();
        mem.lock().unwrap().pressure = Pressure::Warn;
        assert!(adm.lend_token(owner, true).is_none(), "under pressure");
        mem.lock().unwrap().pressure = Pressure::Normal;
        mem.lock().unwrap().available = memory::reserve(64 * GIB) - GIB;
        assert!(adm.lend_token(owner, true).is_none(), "into the reserve");
        mem.lock().unwrap().available = 10 * GIB;
        assert!(adm.lend_token(owner, true).is_some());
        // The slot left idle is the next small compile's, at once.
        let small = adm.ticket_for(Kind::Local, build(5), GIB / 2);
        assert!(admitted(&small));
        assert!(!admitted(&head));
    }

    /// Compiles that pass the head never keep it out: once it would fit without them no more
    /// pass, and it goes in as those running end, however many more are queued.
    #[test]
    fn passing_compiles_never_starve_the_head() {
        let adm = pool(16, 16);
        memory(&adm, 12 * GIB, 64 * GIB);
        let small = |i| adm.ticket_for(Kind::Local, build(i), GIB);
        let first = adm.ticket_for(Kind::Local, build(1), 4 * GIB);
        let first = first.wait(&|| false).unwrap();
        let other = small(2).wait(&|| false).unwrap();
        // 3 GiB are left, 7 once the first ends.
        let head = adm.ticket_for(Kind::Local, build(3), 6 * GIB);
        let mut queued: Vec<Ticket> = (10..40).map(small).collect();
        let running = |q: &[Ticket]| q.iter().filter(|t| admitted(t)).count();
        assert_eq!(running(&queued), 3, "as many as fit");
        assert!(!admitted(&head));
        drop(first);
        // The head would fit now but for those three: nobody else passes.
        assert_eq!(running(&queued), 3);
        let i = queued.iter().position(admitted).unwrap();
        drop(queued.remove(i));
        assert_eq!(running(&queued), 2, "no other took its place");
        while !admitted(&head) {
            let i = queued.iter().position(admitted).expect("the head goes in");
            drop(queued.remove(i));
        }
        drop(other);
    }

    /// A head that never fits goes in on the progress floor once the compiles that were running
    /// before it end, though small ones go on passing it.
    #[test]
    fn a_head_that_never_fits_goes_in_past_a_stream_of_small_ones() {
        let adm = pool(8, 8);
        memory(&adm, 10 * GIB, 64 * GIB);
        let take = |i| {
            let t = adm.ticket_for(Kind::Local, build(i), 2 * GIB);
            t.wait(&|| false).unwrap()
        };
        let mut running = vec![take(1), take(2)];
        let head = adm.ticket_for(Kind::Local, build(3), 60 * GIB);
        let small: Vec<Ticket> = (10..20)
            .map(|i| adm.ticket_for(Kind::Local, build(i), GIB))
            .collect();
        assert_eq!(small.iter().filter(|t| admitted(t)).count(), 2);
        assert!(!admitted(&head));
        running.pop();
        assert!(admitted(&head), "one of a floor of 2 runs");
    }

    /// How many of 110 queued compiles, every third predicted at 1.5 GiB and the rest at 512
    /// MiB, go in on 18 cores of two 64 GiB machines: one full of idle programs that never
    /// swapped, and one that swapped a moment ago.
    #[test]
    fn idle_programs_leave_the_slots_to_compiles() {
        use crate::daemon::memory::tests::{idle_programs_64gib_sample, laptop_64gib_sample};
        let admits = |s: MemSample| {
            let adm = pool(18, 18);
            adm.set_memory(Arc::new(move || Ok(s)));
            let queued: Vec<Ticket> = (0..110u32)
                .map(|i| {
                    let need = if i % 3 == 0 { 3 * GIB / 2 } else { GIB / 2 };
                    adm.ticket_for(Kind::Local, build(i + 1), need)
                })
                .collect();
            let n = queued.iter().filter(|t| admitted(t)).count();
            eprintln!("{} available: {n} of 18", memory::human(s.available));
            n
        };
        let idle = idle_programs_64gib_sample().sample(0.0, 256, false);
        assert!(admits(idle) >= 15);
        let swapped = laptop_64gib_sample().sample(0.0, 256, true);
        assert!(admits(swapped) <= 5);
    }

    /// A borrowed slot held back by memory hears each new sample of what holds it back, not
    /// only the first (its notices repeated a stale headroom).
    #[test]
    fn borrow_held_back_hears_each_new_headroom() {
        let adm = pool(4, 4);
        let mem = memory(&adm, 8 * GIB, 64 * GIB);
        let need = 3 * GIB / 2;
        let held: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), need);
                t.wait(&|| false).unwrap()
            })
            .collect();
        let (tx, rx) = mpsc::channel::<WaitOn>();
        let borrower = {
            let adm = adm.clone();
            std::thread::spawn(move || {
                let tx = Mutex::new(tx);
                adm.borrow(
                    &build(9),
                    need,
                    Use::Compile,
                    None,
                    &|| false,
                    None,
                    &|on| {
                        let _ = tx.lock().unwrap().send(on);
                    },
                )
                .map(drop)
            })
        };
        let headroom = |on: WaitOn| match on {
            WaitOn::Memory { headroom, .. } => headroom,
            on => panic!("a borrowed slot waits on memory only, not {on:?}"),
        };
        let first = headroom(rx.recv().unwrap());
        // A quarter GiB more is free, still short of what it needs.
        mem.lock().unwrap().available = 8 * GIB + GIB / 4;
        let second = headroom(
            rx.recv_timeout(Duration::from_secs(60))
                .expect("told again"),
        );
        assert_eq!(second, first + GIB / 4);
        mem.lock().unwrap().available = 16 * GIB;
        borrower
            .join()
            .unwrap()
            .expect("admitted once memory is free");
        drop(held);
    }

    /// Running borrowed slots fill the progress floor too: with one counted
    /// slot and memory short, one borrow goes in on the floor, the next waits, and so does an
    /// ordinary ticket. Nothing counted running: borrowed ones alone still fill it.
    #[test]
    fn borrowed_slots_fill_the_progress_floor() {
        let adm = pool(16, 16);
        let mem = memory(&adm, GIB, 64 * GIB);
        let need = 2 * GIB;
        let now = || Some(Instant::now());
        let parent = adm.ticket_for(Kind::Local, build(1), need);
        let parent = parent.wait(&|| false).unwrap();
        let first = adm
            .borrow(
                &build(9),
                need,
                Use::Compile,
                None,
                &|| false,
                now(),
                &|_| {},
            )
            .expect("the floor (2) admits a second compile whatever the memory");
        assert!(
            matches!(
                adm.borrow(
                    &build(9),
                    need,
                    Use::Compile,
                    None,
                    &|| false,
                    now(),
                    &|_| {}
                ),
                Err(Gone::TimedOut)
            ),
            "the floor is full: a further borrow waits on memory"
        );
        let t = adm.ticket_for(Kind::Local, build(2), need);
        assert!(!admitted(&t), "nor does an ordinary ticket skip the gate");
        drop(t);
        // Only borrowed work running: it still counts.
        drop(parent);
        let second = adm
            .borrow(
                &build(9),
                need,
                Use::Compile,
                None,
                &|| false,
                now(),
                &|_| {},
            )
            .expect("one borrowed slot running: under the floor");
        assert!(matches!(
            adm.borrow(
                &build(9),
                need,
                Use::Compile,
                None,
                &|| false,
                now(),
                &|_| {}
            ),
            Err(Gone::TimedOut)
        ));
        // Free memory: admitted again.
        mem.lock().unwrap().available = 32 * GIB;
        let third = adm
            .borrow(
                &build(9),
                need,
                Use::Compile,
                None,
                &|| false,
                now(),
                &|_| {},
            )
            .expect("headroom covers it");
        drop((first, second, third));
    }

    /// A machine whose other programs leave less than the reserve free takes a few compiles
    /// from peers, as many as of its own, and only what fits in what is free.
    #[test]
    fn peers_may_use_the_reserve_while_little_runs() {
        let adm = pool(8, 8);
        let mem = memory(&adm, 3 * GIB, 64 * GIB);
        assert_eq!(adm.mem_headroom(), Some(0), "the reserve is 4 GiB");
        assert_eq!(adm.mem_for_peers(), Some(3 * GIB));
        mem.lock().unwrap().pressure = Pressure::Warn;
        assert_eq!(adm.mem_for_peers(), Some(0), "it swaps");
        mem.lock().unwrap().pressure = Pressure::Normal;
        let one = adm.ticket_for(Kind::Remote, build(1), GIB);
        assert!(admitted(&one));
        assert_eq!(
            adm.mem_for_peers(),
            Some(2 * GIB),
            "less what that will need"
        );
        let two = adm.ticket_for(Kind::Remote, build(2), GIB);
        assert!(admitted(&two));
        assert_eq!(adm.mem_for_peers(), Some(0), "the floor is full");
        mem.lock().unwrap().available = 20 * GIB;
        assert_eq!(adm.mem_for_peers(), Some(14 * GIB), "plenty: the headroom");
        drop((one, two));
    }

    #[test]
    fn memory_gate_never_starves_when_idle() {
        let adm = pool(4, 4);
        memory(&adm, GIB, 64 * GIB);
        let t = adm.ticket_for(Kind::Local, build(1), 3 * GIB / 2);
        assert!(
            admitted(&t),
            "nothing admitted: the head goes in regardless"
        );
        assert_eq!(t.waiting_on(), WaitOn::Tokens);
        drop(t);
        // try_acquire too.
        assert!(adm.try_acquire(Kind::Local).is_some());
    }

    #[test]
    fn pressure_warn_blocks_admission() {
        let adm = pool(4, 4);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let first = (adm.acquire(Kind::Local), adm.acquire(Kind::Local));
        mem.lock().unwrap().pressure = Pressure::Warn;
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        assert!(!admitted(&t));
        assert!(matches!(t.waiting_on(), WaitOn::Memory { need, .. } if need == GIB));
        mem.lock().unwrap().pressure = Pressure::Normal;
        // A release re-checks at once (no need to wait for the resample).
        drop(first.1);
        assert!(admitted(&t));
        let g = t.wait(&|| false).unwrap();
        drop((first.0, g));
    }

    /// A compile can start now only with a token free, none queued ahead and the memory gate
    /// open: a free token under memory "warn" with the floor full is no start.
    #[test]
    fn can_start_now_counts_the_memory_gate() {
        let adm = pool(4, 4);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        assert!(adm.can_start_now(GIB, Use::Compile));
        let held = (adm.acquire(Kind::Local), adm.acquire(Kind::Local));
        assert!(adm.can_start_now(GIB, Use::Compile), "2 of 4 taken");
        mem.lock().unwrap().pressure = Pressure::Warn;
        assert_eq!(adm.idle_tokens(), 2);
        assert!(!adm.can_start_now(GIB, Use::Compile), "the floor is full");
        mem.lock().unwrap().pressure = Pressure::Normal;
        assert!(
            !adm.can_start_now(61 * GIB, Use::Compile),
            "more than is free"
        );
        let third = adm.acquire(Kind::Local);
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        let fourth = t.wait(&|| false).unwrap();
        assert!(!adm.can_start_now(GIB, Use::Compile), "no token");
        drop((held, third, fourth));
    }

    /// At its deadline a queued ticket asks `give_up` once more before it waits for its turn
    /// among the overdue: an alternative found then ends the wait.
    #[test]
    fn a_ticket_at_its_deadline_looks_for_its_alternative() {
        let adm = pool(1, 1);
        adm.set_timing(Duration::from_secs(30), KILL_GRACE);
        let held = adm.acquire(Kind::Local);
        let deadline = Instant::now() + Duration::from_millis(100);
        let asked = std::sync::atomic::AtomicU32::new(0);
        let mut t = adm.ticket_for(Kind::Local, build(1), GIB);
        let give_up = || {
            let n = asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            n > 0 && Instant::now() >= deadline
        };
        let r = t.wait_keeping(&give_up, Some(deadline));
        assert!(matches!(r, Err(Gone::GaveUp)), "{r:?}");
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop((t, held));
    }

    /// Under pressure, admitted work (build-script runs, tests) fills a floor of its own: two
    /// long-running pieces of work leave the compile floor empty, so compiles still go in;
    /// beyond each floor, compiles and work alike wait on memory.
    #[test]
    fn work_never_fills_the_compile_floor() {
        let adm = pool(18, 18);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let w1 = adm.ticket_using(Kind::Local, build(1), GIB / 2, Use::Work);
        let w1 = w1.wait(&|| false).unwrap();
        mem.lock().unwrap().pressure = Pressure::Warn;
        let w2 = adm
            .try_acquire_using(Kind::Local, &build(2), GIB / 2, Use::Work)
            .expect("one piece of work moving < the work floor of 2");
        let c1 = adm.ticket_for(Kind::Local, build(3), GIB);
        assert!(admitted(&c1), "work running: the compile floor is empty");
        let c2 = adm.ticket_for(Kind::Local, build(4), GIB);
        assert!(admitted(&c2), "1 compile moving < 2");
        let c3 = adm.ticket_for(Kind::Local, build(5), GIB);
        assert!(!admitted(&c3), "the compile floor is full");
        assert!(matches!(c3.waiting_on(), WaitOn::Memory { .. }));
        drop(c3);
        let w3 = adm.ticket_using(Kind::Local, build(6), GIB / 2, Use::Work);
        assert!(!admitted(&w3), "the work floor is full");
        drop(w3);
        let c1 = c1.wait(&|| false).unwrap();
        drop(c1);
        let c4 = adm.ticket_for(Kind::Local, build(7), GIB);
        assert!(admitted(&c4), "a compile ended: room on its floor");
        drop((w1, w2, c2, c4));
    }

    /// Under "warn", two build scripts hold the work floor and each runs a probe (a compile)
    /// and a nested build script (work) on its grant: neither waits on memory, since a build
    /// script waiting on its own borrow counts toward no floor. A borrow on no grant, or after
    /// its lender's borrows ended, still waits.
    #[test]
    fn build_scripts_on_the_floor_never_hold_their_own_borrows() {
        let adm = pool(18, 18);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let scripts: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let g = adm
                    .ticket_using(Kind::Local, build(i), GIB / 4, Use::Work)
                    .wait(&|| false)
                    .unwrap();
                g.mark_grant();
                g
            })
            .collect();
        mem.lock().unwrap().pressure = Pressure::Warn;
        let at_once = || true;
        let borrow = |used: Use, lender: Option<u64>| {
            adm.borrow(&build(1), GIB / 8, used, lender, &at_once, None, &|_| {})
        };
        let gated = |r: Result<SlotGuard, Gone>| matches!(r, Err(Gone::GaveUp));
        assert!(gated(borrow(Use::Work, None)), "the work floor is full");
        let probes: Vec<SlotGuard> = scripts
            .iter()
            .map(|s| borrow(Use::Compile, Some(s.id())).expect("a probe goes in"))
            .collect();
        let nested = borrow(Use::Work, Some(scripts[0].id()))
            .expect("a nested build script on its lender's grant goes in");
        assert!(
            gated(borrow(Use::Work, Some(scripts[1].id()))),
            "the nested script moves now: the floor is full again"
        );
        drop(nested);
        let w = adm.ticket_using(Kind::Local, build(3), GIB / 4, Use::Work);
        assert!(!admitted(&w), "no borrow waits: both scripts count again");
        drop((w, probes, scripts));
    }

    /// While the head waits on memory with its own floor full, the first ticket of the other
    /// use goes in on its floor: a piece of work at the head never holds compiles back, nor a
    /// compile at the head a build script.
    #[test]
    fn a_held_head_lets_the_other_use_in() {
        let adm = pool(18, 18);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let works: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                adm.ticket_using(Kind::Local, build(i), GIB / 2, Use::Work)
                    .wait(&|| false)
                    .unwrap()
            })
            .collect();
        mem.lock().unwrap().pressure = Pressure::Warn;
        let w = adm.ticket_using(Kind::Local, build(3), GIB / 2, Use::Work);
        assert!(!admitted(&w), "the work floor is full");
        let c = adm.ticket_for(Kind::Local, build(4), GIB);
        assert!(
            admitted(&c),
            "behind the held work, a compile goes in on its floor"
        );
        assert!(matches!(w.waiting_on(), WaitOn::Memory { .. }));
        let c = c.wait(&|| false).unwrap();
        let c2 = adm.ticket_for(Kind::Local, build(5), GIB);
        assert!(admitted(&c2));
        let c2 = c2.wait(&|| false).unwrap();
        // Now a compile at the head, the compile floor full: work behind it goes in once the
        // work floor has room.
        let c3 = adm.ticket_for(Kind::Local, build(6), GIB);
        assert!(!admitted(&c3));
        drop(works);
        assert!(admitted(&w), "the queued work goes in on its floor");
        let b = adm.ticket_using(Kind::Local, build(7), GIB / 2, Use::Work);
        assert!(admitted(&b), "and so does the next, past the held compile");
        assert!(!admitted(&c3), "the compile floor is still full");
        drop((b, w, c, c2, c3));
    }

    /// Admitted work's extra tokens are threads of work counted already: they fill no floor,
    /// and none is taken under pressure.
    #[test]
    fn extra_tokens_fill_no_floor() {
        let adm = pool(18, 18);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let w = adm.ticket_using(Kind::Local, build(1), GIB / 2, Use::Work);
        let w = w.wait(&|| false).unwrap();
        let extras: Vec<SlotGuard> = (0..4)
            .map(|_| {
                adm.try_acquire_extra(&build(1), w.id())
                    .expect("free tokens")
            })
            .collect();
        assert_eq!(adm.local_in_use(), 5);
        mem.lock().unwrap().pressure = Pressure::Warn;
        assert!(
            adm.try_acquire_extra(&build(1), w.id()).is_none(),
            "no extra under pressure"
        );
        let w2 = adm.try_acquire_using(Kind::Local, &build(2), GIB / 2, Use::Work);
        assert!(w2.is_some(), "one piece of work moving: room for a second");
        drop((w, w2, extras));
    }

    /// Max(2, cores ÷ 8) compiles go in whatever the memory, unless pressure is
    /// critical: a hung compile and low memory still leave room to make progress.
    #[test]
    fn progress_floor_admits_past_a_hung_compile() {
        let adm = pool(4, 4);
        let mem = memory(&adm, GIB, 64 * GIB);
        let hung = adm.acquire(Kind::Local);
        assert!(hung.bind_rustc(std::process::id() as crate::sys::Pid, 4 * GIB));
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        assert!(admitted(&t), "1 admitted < the floor of 2");
        let second = t.wait(&|| false).unwrap();
        let t = adm.ticket_for(Kind::Local, build(2), GIB);
        assert!(!admitted(&t), "beyond the floor the gate holds");
        drop(t);
        drop(second);
        mem.lock().unwrap().pressure = Pressure::Critical;
        let t = adm.ticket_for(Kind::Local, build(3), GIB);
        assert!(!admitted(&t), "critical pressure: no floor");
        mem.lock().unwrap().pressure = Pressure::Warn;
        // The pump's resample sees it: warn, and the floor admits again.
        let g = t.wait(&|| false).unwrap();
        drop((hung, g));
        // 32 cores: a floor of 4.
        let adm = pool(32, 32);
        memory(&adm, GIB, 64 * GIB);
        let held: Vec<Ticket> = (0..5)
            .map(|i| adm.ticket_for(Kind::Local, build(i), GIB))
            .collect();
        let n = held.iter().filter(|t| admitted(t)).count();
        assert_eq!(n, 4, "max(2, 32 ÷ 8)");
    }

    /// A slot whose rustc leads a flight and is stalled doesn't count
    /// toward the progress floor: the floor admits past it, and counts it again once it moves.
    #[test]
    fn progress_floor_skips_stalled_leaders() {
        let adm = pool(4, 4);
        memory(&adm, GIB, 64 * GIB);
        let me = std::process::id() as crate::sys::Pid;
        let hung = adm.acquire(Kind::Local);
        assert!(hung.bind_rustc(me, 4 * GIB));
        let second = adm.ticket_for(Kind::Local, build(1), GIB);
        assert!(admitted(&second), "1 admitted < the floor of 2");
        let second = second.wait(&|| false).unwrap();
        let t = adm.ticket_for(Kind::Local, build(2), GIB);
        assert!(!admitted(&t), "beyond the floor the gate holds");
        adm.rustc_stalled(me, true);
        assert!(
            admitted(&t),
            "the stalled leader does not count: 1 moving < 2"
        );
        let third = t.wait(&|| false).unwrap();
        adm.rustc_stalled(me, false);
        let t = adm.ticket_for(Kind::Local, build(3), GIB);
        assert!(!admitted(&t), "moving again: it counts");
        drop((hung, second, third, t));
    }

    /// A compile stopped mid-codegen holds codegen tokens of its
    /// FIFO besides its own. Reported stopped, a new jobserver epoch starts at once, so
    /// admission is back to the full width, not to the tokens left in the old FIFO.
    #[cfg(unix)]
    #[test]
    fn stopped_mid_codegen_never_shrinks_admission() {
        use crate::daemon::procwatch::Liveness;
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 4, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(4, 4, Some(js.clone()));
        memory(&adm, 60 * GIB, 64 * GIB);
        let lv = Liveness::new(
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_secs(600),
        );
        adm.set_liveness(lv.handle());
        let mut kid = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = kid.id() as crate::sys::Pid;
        let a = adm.acquire(Kind::Local);
        assert!(a.bind_rustc(pid, GIB));
        // Its rustc's codegen threads take the other 3 tokens of its FIFO.
        let fifo = a.jobserver_auth().unwrap();
        let mut codegen = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(fifo.strip_prefix("fifo:").unwrap())
            .unwrap();
        codegen.read_exact(&mut [0u8; 3]).unwrap();
        assert!(adm.try_acquire(Kind::Local).is_none(), "no token left");
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let t = Instant::now();
        while adm.summary().local_in_use > 0 {
            assert!(
                t.elapsed() < Duration::from_secs(30),
                "never reported stopped"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let full: Vec<SlotGuard> = (0..4)
            .map(|i| {
                adm.try_acquire(Kind::Local)
                    .unwrap_or_else(|| panic!("admission shrank to {i} while it is stopped"))
            })
            .collect();
        assert!(adm.try_acquire(Kind::Local).is_none(), "4 in use of 4");
        drop(full);
        drop(a);
        kid.kill().unwrap();
        kid.wait().unwrap();
    }

    /// A stopped slot gets no extra tokens: it counts none, so on resuming it would count one
    /// that is counted already.
    #[test]
    fn a_stopped_slot_is_lent_no_token() {
        let adm = pool(4, 4);
        memory(&adm, 60 * GIB, 64 * GIB);
        let me = std::process::id() as crate::sys::Pid;
        let owner = adm.acquire(Kind::Local);
        assert!(owner.bind_rustc(me, GIB));
        adm.slot_stopped(owner.id(), me, true);
        let own = BuildId::default_for(Kind::Local);
        let extra = [
            adm.lend_token(owner.id(), false),
            adm.try_acquire_extra(&own, owner.id()),
        ];
        assert_eq!(adm.local_in_use(), 0, "lent to while stopped");
        adm.slot_stopped(owner.id(), me, false);
        assert_eq!(adm.local_in_use(), 1);
        drop(extra);
        let extra = adm.lend_token(owner.id(), false).expect("it runs again");
        assert_eq!(adm.local_in_use(), 2);
        drop((extra, owner));
        assert_eq!(adm.local_in_use(), 0);
    }

    /// A test program that has run for a minute lets a waiting build script in, not another
    /// test; its slot and its extra ones count again for nobody when it ends, and no more than
    /// half as many programs as there are slots do so at a time.
    #[test]
    fn a_long_test_gives_its_slots_to_waiting_builds() {
        let adm = pool(4, 4);
        memory(&adm, 60 * GIB, 64 * GIB);
        let start = Instant::now();
        let now = Arc::new(Mutex::new(start));
        let read = now.clone();
        adm.set_clock(Arc::new(move || *read.lock().unwrap()));
        let me = std::process::id() as crate::sys::Pid;
        let own = BuildId::default_for(Kind::Local);
        let test = || {
            let t = adm.ticket_using(Kind::Local, own.clone(), GIB, Use::Test);
            let g = t.wait(&|| false).unwrap();
            assert!(g.bind_rustc(me, GIB));
            g
        };
        let first = test();
        let extra = adm.try_acquire_extra(&own, first.id()).unwrap();
        let (second, third) = (test(), test());
        assert_eq!(adm.local_in_use(), 4);
        *now.lock().unwrap() = start + LONG_TEST;
        assert_eq!(adm.pass_long_tests(), 0, "nothing waits");
        let more = adm.ticket_using(Kind::Local, own.clone(), GIB, Use::Test);
        assert_eq!(adm.pass_long_tests(), 0, "only a test waits");
        drop(more);
        let script = || adm.ticket_using(Kind::Local, build(7), GIB, Use::Work);
        let (one, two) = (script(), script());
        assert_eq!(adm.pass_long_tests(), 2);
        let (one, two) = (one.wait(&|| false).unwrap(), two.wait(&|| false).unwrap());
        // Three slots came free, two for the scripts.
        assert_eq!(adm.local_in_use(), 3);
        assert_eq!(adm.summary().stopped, 0);
        let rest: Vec<_> = (0..3).map(|_| script()).collect();
        assert_eq!(adm.local_in_use(), 4);
        assert_eq!(adm.pass_long_tests(), 0, "half as many as there are slots");
        drop(rest);
        drop((extra, first, second));
        assert_eq!(adm.local_in_use(), 3);
        drop((one, two, third));
        assert_eq!(adm.local_in_use(), 0);
    }

    /// A capped request waits for a slot outside the queue: a compile that stops lets it in as
    /// one that ends does.
    #[test]
    fn a_stopped_compile_wakes_a_parked_ticket() {
        let adm = pool(1, 1);
        let me = std::process::id() as crate::sys::Pid;
        let held = adm.acquire(Kind::Local);
        assert!(held.bind_rustc(me, GIB));
        let t = adm.parked_ticket(GIB, true);
        let woken = || adm.lock().waiters[&t.id].woken;
        assert!(!woken());
        adm.slot_stopped(held.id(), me, true);
        assert!(woken());
        assert!(adm.try_acquire_capped(&build(1), GIB, 1).is_some());
    }

    /// So does one that hangs: it leaves the progress floor.
    #[test]
    fn a_stalled_compile_wakes_a_parked_ticket() {
        let adm = pool(4, 4);
        let me = std::process::id() as crate::sys::Pid;
        let held = adm.acquire(Kind::Local);
        assert!(held.bind_rustc(me, GIB));
        let t = adm.parked_ticket(GIB, true);
        adm.rustc_stalled(me, true);
        assert!(adm.lock().waiters[&t.id].woken);
    }

    /// An admission of `cores` over a jobserver in `dir`, with plenty of memory and a liveness
    /// that reports a stop after 200 ms.
    fn watched_pool(
        dir: &std::path::Path,
        cores: u32,
    ) -> (Arc<Admission>, crate::daemon::procwatch::Liveness) {
        let js = Jobserver::start(
            dir,
            cores as usize,
            Duration::from_secs(3600),
            Duration::ZERO,
        )
        .unwrap();
        let adm = Admission::new(cores, cores, Some(js));
        memory(&adm, 60 * GIB, 64 * GIB);
        let lv = crate::daemon::procwatch::Liveness::new(
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_secs(600),
        );
        adm.set_liveness(lv.handle());
        (adm, lv)
    }

    /// A child that does nothing, killed when dropped.
    struct Sleeper(std::process::Child);

    #[cfg(unix)]
    impl Sleeper {
        fn new() -> Sleeper {
            let mut c = std::process::Command::new("sleep");
            Sleeper(c.arg("600").spawn().unwrap())
        }

        fn pid(&self) -> crate::sys::Pid {
            self.0.id() as crate::sys::Pid
        }

        fn signal(&self, sig: i32) {
            // SAFETY: our own child.
            assert_eq!(unsafe { libc::kill(self.pid(), sig) }, 0);
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Wait until `n` slots count as in use.
    fn wait_in_use(adm: &Admission, n: u32) {
        let t = Instant::now();
        while adm.summary().local_in_use != n {
            let now = adm.summary();
            assert!(t.elapsed() < Duration::from_secs(30), "{now:?}, not {n}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wrappers stopped before they started their rustc (ctrl-Z reaches a build's queued ones
    /// too) don't keep the slots they were admitted to; resumed, they count again.
    #[cfg(unix)]
    #[test]
    fn slots_of_stopped_wrappers_are_given_back() {
        let td = tempfile::tempdir().unwrap();
        let (adm, _lv) = watched_pool(td.path(), 2);
        let wrappers = [Sleeper::new(), Sleeper::new()];
        let mut held = Vec::new();
        for w in &wrappers {
            w.signal(libc::SIGSTOP);
            let slot = adm.acquire(Kind::Local);
            slot.watch_client(w.pid(), procwatch::start_time(w.pid()).unwrap());
            held.push(slot);
        }
        wait_in_use(&adm, 0);
        assert_eq!(adm.summary().stopped, 2);
        let others = [adm.acquire(Kind::Local), adm.acquire(Kind::Local)];
        drop(others);
        wrappers[0].signal(libc::SIGCONT);
        wait_in_use(&adm, 1);
        // The other says `Started` before its resume is seen.
        let rustc = Sleeper::new();
        assert!(held[1].bind_rustc(rustc.pid(), GIB));
        assert_eq!(adm.summary().local_in_use, 2);
        drop(held);
        assert_eq!(adm.summary().local_in_use, 0);
        assert_eq!(adm.tokens_available(), Some(2));
    }

    /// A stopped wrapper whose rustc runs keeps its slot until that rustc is gone: then only
    /// the wrapper could end it.
    #[cfg(unix)]
    #[test]
    fn a_stopped_wrapper_holds_its_slot_while_its_rustc_runs() {
        let td = tempfile::tempdir().unwrap();
        let (adm, _lv) = watched_pool(td.path(), 2);
        let (wrapper, rustc) = (Sleeper::new(), Sleeper::new());
        let slot = adm.acquire(Kind::Local);
        slot.watch_client(wrapper.pid(), procwatch::start_time(wrapper.pid()).unwrap());
        assert!(slot.bind_rustc(rustc.pid(), GIB));
        wrapper.signal(libc::SIGSTOP);
        let stopped = || {
            let g = adm.lock();
            let mut clients = g.held.values().filter_map(|h| h.client.as_ref());
            clients.any(|c| c.stopped)
        };
        let t = Instant::now();
        while !stopped() {
            assert!(t.elapsed() < Duration::from_secs(30), "never seen stopped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(adm.summary().local_in_use, 1, "its rustc runs");
        drop(rustc);
        wait_in_use(&adm, 0);
        slot.rustc_exited();
        assert_eq!(adm.summary().local_in_use, 1, "its `Exit` came");
    }

    /// A compile stopped in codegen gives back the tokens lent to it too, and is lent no more
    /// until it runs again.
    #[cfg(unix)]
    #[test]
    fn a_stopped_rustc_gives_its_lent_tokens_back() {
        let td = tempfile::tempdir().unwrap();
        let (adm, _lv) = watched_pool(td.path(), 4);
        let rustc = Sleeper::new();
        let slot = adm.acquire(Kind::Local);
        assert!(slot.bind_rustc(rustc.pid(), GIB));
        let auth = slot.codegen_jobserver(Rank::default()).unwrap();
        let mut fifo = std::fs::File::options()
            .read(true)
            .write(true)
            .open(auth.strip_prefix("fifo:").unwrap())
            .unwrap();
        // Its codegen threads take every token lent.
        fifo.read_exact(&mut [0u8; 3]).unwrap();
        assert_eq!(adm.summary().local_in_use, 4);
        rustc.signal(libc::SIGSTOP);
        wait_in_use(&adm, 0);
        assert_eq!(adm.summary().stopped, 1, "one compile, however many tokens");
        let others: Vec<SlotGuard> = (0..4).map(|_| adm.acquire(Kind::Local)).collect();
        drop(others);
        std::thread::sleep(LEND_TICK * 4);
        assert_eq!(adm.summary().local_in_use, 0, "lent to while stopped");
        rustc.signal(libc::SIGCONT);
        wait_in_use(&adm, 4);
        drop(slot);
        assert_eq!(adm.summary().local_in_use, 0);
    }

    /// Slots whose rustc has been stopped for `stopped_for` give
    /// their token back and leave `in_use` (and the floor), so as many stopped compiles as
    /// cores don't block admission. Continued, they count again: the pool is oversubscribed
    /// by at most the slots resumed, until compiles end, and every token comes back.
    #[cfg(unix)]
    #[test]
    fn stopped_slots_give_their_tokens_back() {
        use crate::daemon::procwatch::Liveness;
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 2, Some(js.clone()));
        memory(&adm, 60 * GIB, 64 * GIB);
        let lv = Liveness::new(
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_secs(600),
        );
        adm.set_liveness(lv.handle());
        let mut kids: Vec<std::process::Child> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let pids: Vec<crate::sys::Pid> = kids.iter().map(|k| k.id() as crate::sys::Pid).collect();
        let a = adm.acquire(Kind::Local);
        let b = adm.acquire(Kind::Local);
        assert!(a.bind_rustc(pids[0], GIB) && b.bind_rustc(pids[1], GIB));
        assert!(adm.try_acquire(Kind::Local).is_none());
        let until = |what: &str, f: &dyn Fn() -> bool| {
            let t = Instant::now();
            while !f() {
                assert!(t.elapsed() < Duration::from_secs(30), "{what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        for &p in &pids {
            // SAFETY: our own children.
            assert_eq!(unsafe { libc::kill(p, libc::SIGSTOP) }, 0);
        }
        until("both stopped slots let go", &|| {
            adm.summary().local_in_use == 0
        });
        assert_eq!(js.available(), 2, "their tokens are back");
        let c = adm
            .try_acquire(Kind::Local)
            .expect("stopped slots never block");
        for &p in &pids {
            // SAFETY: our own children.
            assert_eq!(unsafe { libc::kill(p, libc::SIGCONT) }, 0);
        }
        until("both count again", &|| adm.summary().local_in_use == 3);
        assert!(adm.try_acquire(Kind::Local).is_none(), "oversubscribed");
        drop(c);
        assert!(adm.try_acquire(Kind::Local).is_none(), "2 in use of 2");
        drop((a, b));
        assert_eq!(adm.summary().local_in_use, 0);
        assert_eq!(js.available(), 2, "every token is back");
        assert_eq!(lv.watched(), 0, "released slots are not watched");
        for k in &mut kids {
            k.kill().unwrap();
            k.wait().unwrap();
        }
    }

    /// A borrowed slot (on a grant, never counted) whose rustc was stopped and then binds
    /// another rustc (a second `Started`) stays uncounted, so the core-token budget is
    /// unchanged once it is released.
    #[cfg(unix)]
    #[test]
    fn rebinding_a_stopped_borrowed_slot_keeps_the_budget() {
        use crate::daemon::procwatch::Liveness;
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 2, Some(js.clone()));
        memory(&adm, 60 * GIB, 64 * GIB);
        let lv = Liveness::new(
            Duration::from_millis(20),
            Duration::from_millis(200),
            Duration::from_secs(600),
        );
        adm.set_liveness(lv.handle());
        let mut kids: Vec<std::process::Child> = (0..2)
            .map(|_| {
                std::process::Command::new("sleep")
                    .arg("30")
                    .spawn()
                    .unwrap()
            })
            .collect();
        let pids: Vec<crate::sys::Pid> = kids.iter().map(|k| k.id() as crate::sys::Pid).collect();
        let b = adm
            .borrow(&build(1), GIB, Use::Compile, None, &|| false, None, &|_| {})
            .expect("borrowed");
        assert!(b.bind_rustc(pids[0], GIB));
        assert_eq!(
            adm.summary().local_in_use,
            0,
            "a borrowed slot is not counted"
        );
        // SAFETY: our own child.
        assert_eq!(unsafe { libc::kill(pids[0], libc::SIGSTOP) }, 0);
        let t = Instant::now();
        while adm.summary().stopped != 1 {
            assert!(t.elapsed() < Duration::from_secs(30), "never stopped");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(b.bind_rustc(pids[1], GIB));
        assert_eq!(adm.summary().local_in_use, 0, "still not counted");
        drop(b);
        assert_eq!(adm.summary().local_in_use, 0, "nothing leaked");
        let both = (adm.try_acquire(Kind::Local), adm.try_acquire(Kind::Local));
        assert!(both.0.is_some() && both.1.is_some(), "both cores' tokens");
        drop(both);
        assert_eq!(js.available(), 2);
        for k in &mut kids {
            k.kill().unwrap();
            k.wait().unwrap();
        }
    }

    /// Swap 95% full with nothing being swapped out admits normally (macOS
    /// keeps swap occupied long after pressure ends); swap-outs above 256 pages/s hold the head
    /// beyond the progress floor, as the kernel's warn would.
    #[test]
    fn swap_occupancy_admits_swapout_rate_holds() {
        use crate::daemon::memory::MemInputs;
        use std::sync::atomic::AtomicU64;
        let count = Arc::new(AtomicU64::new(0));
        let ms = Arc::new(AtomicU64::new(0));
        let (c, m) = (count.clone(), ms.clone());
        let base = Instant::now();
        let sampler = Arc::new(MemSampler::with(
            256,
            Box::new(move || {
                Ok(MemInputs {
                    page: 1,
                    free: 60 * GIB,
                    physical: 64 * GIB,
                    // As macOS: elsewhere there is plenty.
                    uncompressed_pct: 90,
                    level: 1,
                    swap_total: 10 * GIB,
                    swap_used: 95 * GIB / 10,
                    swapouts: c.load(Ordering::SeqCst),
                    ..MemInputs::default()
                })
            }),
            Box::new(move || base + Duration::from_millis(m.load(Ordering::SeqCst))),
        ));
        let adm = pool(8, 8);
        let sp = sampler.clone();
        adm.set_memory(Arc::new(move || sp.sample()));
        let held: Vec<Ticket> = (0..5)
            .map(|i| adm.ticket_for(Kind::Local, build(i), GIB))
            .collect();
        assert!(
            held.iter().all(admitted),
            "swap 95% full, no swap-outs: all 5 admitted (the floor is 2)"
        );
        drop(held);
        // 10 s of 1000 swap-outs per second.
        for t in 1..=10 {
            ms.store(t * 1000, Ordering::SeqCst);
            count.fetch_add(1000, Ordering::SeqCst);
            sampler.sample().unwrap();
        }
        let held: Vec<Ticket> = (0..3)
            .map(|i| adm.ticket_for(Kind::Local, build(10 + i), GIB))
            .collect();
        assert_eq!(
            held.iter().filter(|t| admitted(t)).count(),
            2,
            "the floor only"
        );
        assert!(matches!(held[2].waiting_on(), WaitOn::Memory { .. }));
    }

    /// A pool of 1 held by its one admission, reading the time from a clock the test moves:
    /// (pool, the holder, the clock's offset).
    fn clocked_pool() -> (Arc<Admission>, SlotGuard, Arc<Mutex<Duration>>) {
        let adm = pool(1, 1);
        let base = Instant::now();
        let offset = Arc::new(Mutex::new(Duration::ZERO));
        let o = offset.clone();
        adm.set_clock(Arc::new(move || base + *o.lock().unwrap()));
        let g = adm.try_acquire(Kind::Local).unwrap();
        (adm, g, offset)
    }

    /// Drain `queued` one admission at a time; the names in admission order.
    fn drain_order(mut g: SlotGuard, mut queued: Vec<(&'static str, Ticket)>) -> Vec<&'static str> {
        let mut order = Vec::new();
        while !queued.is_empty() {
            let (name, next) = next_admitted(g, &mut queued);
            order.push(name);
            g = next;
        }
        order
    }

    /// Under overload every ticket is aged, and admission does not turn
    /// into FIFO: a build with one request outstanding goes in its turn, not after the
    /// backlog queued before it.
    #[test]
    fn aged_backlog_never_delays_a_single_request_build() {
        let (adm, g, offset) = clocked_pool();
        let mut queued: Vec<(&'static str, Ticket)> = Vec::new();
        const A: [&str; 12] = [
            "a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9", "a10", "a11", "a12",
        ];
        for name in A {
            queued.push((name, adm.ticket_for(Kind::Local, build(1), GIB)));
        }
        queued.push(("b1", adm.ticket_for(Kind::Local, build(2), GIB)));
        // Everything waited past 120 s.
        *offset.lock().unwrap() = AGED * 3;
        let order = drain_order(g, queued);
        let b = order.iter().position(|&n| n == "b1").unwrap();
        assert!(
            b < AGED_SHARE as usize,
            "b1 admitted {}th: {order:?}",
            b + 1
        );
        assert_eq!(order.len(), 13);
    }

    /// The oldest aged ticket gets at least every 4th admission, however
    /// many younger tickets come first by the other rules (here, a stream of single-request
    /// builds, which rule 2 would always put first).
    #[test]
    fn oldest_aged_ticket_gets_every_fourth_admission() {
        let (adm, g, offset) = clocked_pool();
        // One build's backlog (never a single-request build while x1..x3 drain).
        let mut queued: Vec<(&'static str, Ticket)> = ["x1", "x2", "x3", "x4", "x5"]
            .into_iter()
            .map(|n| (n, adm.ticket_for(Kind::Local, build(1), GIB)))
            .collect();
        *offset.lock().unwrap() = AGED;
        const S: [&str; 12] = [
            "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12",
        ];
        for (i, name) in S.into_iter().enumerate() {
            queued.push((name, adm.ticket_for(Kind::Local, build(10 + i as u32), GIB)));
        }
        let order = drain_order(g, queued);
        let at = |n: &str| order.iter().position(|&o| o == n).unwrap() + 1;
        // The holder was admission 1: the aged share falls on admissions 4, 8, 12 overall,
        // that is the 3rd, 7th and 11th here.
        assert_eq!((at("x1"), at("x2"), at("x3")), (3, 7, 11), "{order:?}");
        // Between them, the single-request builds in their order.
        assert_eq!(&order[..2], ["s1", "s2"]);
    }

    /// On a share turn the oldest aged ticket wins, local or remote; a
    /// remote one only while the remote cap is open (else the aged local one, though younger).
    #[test]
    fn aged_share_turn_between_remote_and_local() {
        let t0 = Instant::now();
        let now = t0 + AGED * 2;
        for remote_older in [true, false] {
            let mut q = Queues::default();
            let (lb, rb) = (
                q.build_index(&build(1), false),
                q.build_index(&build(2), true),
            );
            let (la, ra) = if remote_older {
                (t0 + Duration::from_secs(1), t0)
            } else {
                (t0, t0 + Duration::from_secs(1))
            };
            q.push(1, lb, Kind::Local, la, Use::Compile, 0);
            q.push(2, rb, Kind::Remote, ra, Use::Compile, 0);
            q.admits = AGED_SHARE - 1;
            let older = if remote_older { 2 } else { 1 };
            assert_eq!(q.head(true, now), Some(older), "cap open: the older");
            assert_eq!(q.head(false, now), Some(1), "cap full: the local one");
        }
    }

    /// An immediate admission (`try_acquire`) advances the share counter
    /// as a queued one does.
    #[test]
    fn try_acquire_advances_the_share_counter() {
        let adm = pool(2, 1);
        let before = adm.lock().q.admits;
        let g = adm.try_acquire(Kind::Local).unwrap();
        assert_eq!(adm.lock().q.admits, before + 1);
        drop(g);
    }

    #[test]
    fn exited_rustc_frees_its_memory_share() {
        let adm = pool(4, 4);
        memory(&adm, 13 * GIB / 2, 64 * GIB);
        let (a, b) = (adm.acquire(Kind::Local), adm.acquire(Kind::Local));
        // 6.5 − 2 − 1 < 4.
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        assert!(!admitted(&t));
        a.rustc_exited();
        assert!(admitted(&t), "6.5 − 1 − 1 ≥ 4");
        drop((a, b, t));
    }

    /// A pid with no start time (gone) is never bound: nothing could tell it from a later
    /// process with its number.
    #[cfg(unix)]
    #[test]
    fn gone_pid_never_bound() {
        let adm = pool(2, 2);
        let a = adm.acquire(Kind::Local);
        assert!(!a.bind_rustc(gone_pid(), GIB));
        assert!(adm.lock().held.values().all(|h| h.pid.is_none()));
        drop(a);
    }

    #[test]
    fn single_request_build_jumps_queue() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        let a: Vec<Ticket> = (0..10)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        let b = adm.ticket_for(Kind::Local, build(2), GIB);
        assert_eq!(b.position(), (1, 11, None), "next, though queued last");
        drop(held);
        assert!(admitted(&b), "B's one request first");
        assert!(a.iter().all(|t| !admitted(t)));
        assert_eq!(adm.waiting(), 10);
    }

    /// Release the slot `g` holds and return the ticket of `queued` admitted in its place.
    fn next_admitted(
        g: SlotGuard,
        queued: &mut Vec<(&'static str, Ticket)>,
    ) -> (&'static str, SlotGuard) {
        drop(g);
        let i = queued
            .iter()
            .position(|(_, t)| admitted(t))
            .expect("one admitted");
        let (name, t) = queued.remove(i);
        (name, t.wait(&|| false).unwrap())
    }

    /// Builds take turns, least recently admitted first. At the tail, once
    /// a3 is done, A has exactly one request left, which goes before B's two.
    #[test]
    fn round_robin_across_builds() {
        let adm = pool(1, 1);
        let mut g = adm.try_acquire(Kind::Local).unwrap();
        let mut queued = Vec::new();
        for name in ["a1", "a2", "a3", "a4"] {
            queued.push((name, adm.ticket_for(Kind::Local, build(1), GIB)));
        }
        for name in ["b1", "b2", "b3", "b4"] {
            queued.push((name, adm.ticket_for(Kind::Local, build(2), GIB)));
        }
        let mut order = Vec::new();
        while !queued.is_empty() {
            let (name, next) = next_admitted(g, &mut queued);
            order.push(name);
            g = next;
        }
        assert_eq!(order, ["a1", "b1", "a2", "b2", "a3", "a4", "b3", "b4"]);
    }

    /// Tickets put first take three of four admissions, those with the most work after them
    /// before the rest, and before boosted ones; every fourth goes by the usual order.
    #[test]
    fn tickets_put_first_leave_every_fourth_to_the_others() {
        let adm = pool(1, 1);
        let mut g = adm.try_acquire(Kind::Local).unwrap();
        let mut queued = Vec::new();
        for name in ["o1", "o2", "o3", "o4"] {
            queued.push((name, adm.ticket_for(Kind::Local, build(1), GIB)));
        }
        queued[1].1.booster().boost();
        for (name, rank) in [("p1", 0), ("p2", 0), ("p3", 9), ("p4", 0), ("p5", 0)] {
            let t = adm.ticket_for(Kind::Local, build(2), GIB);
            t.prefer(rank);
            queued.push((name, t));
        }
        assert_eq!(queued[6].1.position().0, 1, "p3");
        let mut order = Vec::new();
        while !queued.is_empty() {
            let (name, next) = next_admitted(g, &mut queued);
            order.push(name);
            g = next;
        }
        // One was admitted before: the third from here is a fourth one.
        assert_eq!(
            order,
            ["p3", "p1", "o2", "p2", "p4", "p5", "o1", "o3", "o4"]
        );
    }

    /// A folder put first while its compiles are queued already moves them up, and they go back
    /// when another is.
    #[test]
    fn queued_tickets_follow_a_change_of_what_goes_first() {
        let adm = pool(1, 1);
        let _held = adm.try_acquire(Kind::Local).unwrap();
        let ticket = |b, rank| adm.ticket_ranked(Kind::Local, build(b), GIB, Use::Compile, rank);
        let others: Vec<Ticket> = (0..8).map(|_| ticket(1, 0)).collect();
        let (short, long) = (ticket(2, 1), ticket(2, 9));
        assert!(short.position().0 > 2);
        adm.put_first(&|b| *b == build(2));
        assert_eq!((long.position().0, short.position().0), (1, 2));
        adm.put_first(&|b| *b == build(1));
        assert_eq!(others[0].position().0, 1);
        assert!(short.position().0 > 2);
        adm.put_first(&|_| false);
        let front = (others.iter().chain([&short, &long]))
            .filter(|t| t.position().0 <= 2)
            .count();
        assert_eq!(front, 2);
        assert!(adm.lock().q.preferred.is_empty());
    }

    /// 20 builds with 40 compiles queued each, and one put first with as many: it is done after
    /// about a third more than its own, not after all of them, and the others keep moving.
    #[test]
    fn a_build_put_first_is_done_long_before_the_others() {
        let run = |first: bool| {
            let adm = pool(1, 1);
            let mut g = adm.try_acquire(Kind::Local).unwrap();
            let mut queued = Vec::new();
            for b in 0..20 {
                for _ in 0..40 {
                    queued.push(("other", adm.ticket_for(Kind::Local, build(b), GIB)));
                }
            }
            for _ in 0..40 {
                let t = adm.ticket_for(Kind::Local, build(99), GIB);
                if first {
                    t.prefer(0);
                }
                queued.push(("first", t));
            }
            let (mut n, mut left, mut others) = (0, 40, 0);
            while left > 0 {
                let (name, next) = next_admitted(g, &mut queued);
                g = next;
                n += 1;
                match name {
                    "first" => left -= 1,
                    _ => others += 1,
                }
            }
            (n, others)
        };
        let (n, others) = run(true);
        assert!((50..=55).contains(&n), "{n}");
        assert!(others >= 12, "{others}");
        assert!(run(false).0 > 700);
    }

    #[test]
    fn boosted_still_first() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        let a: Vec<Ticket> = (0..3)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        let b = adm.ticket_for(Kind::Local, build(2), GIB);
        a[2].booster().boost();
        assert_eq!(a[2].position().0, 1);
        assert_eq!(b.position().0, 2);
        drop(held);
        assert!(
            admitted(&a[2]),
            "the boosted ticket before B's single request"
        );
        assert!(!admitted(&b));
    }

    /// 10,000 tickets over 100 builds drained one at a time take a bounded number of
    /// queue steps each (deque and set operations, each O(log n) at most): queueing, picking
    /// the head and unqueueing.
    #[test]
    fn queue_ops_linear() {
        let adm = pool(1, 1);
        let mut g = adm.try_acquire(Kind::Local).unwrap();
        let tickets: Vec<Ticket> = (0..10_000u32)
            .map(|i| adm.ticket_for(Kind::Local, build(i % 100), GIB))
            .collect();
        let before = adm.steps();
        let mut left: HashMap<u64, Ticket> = tickets.into_iter().map(|t| (t.id, t)).collect();
        while !left.is_empty() {
            drop(g);
            let id = adm
                .lock()
                .held
                .keys()
                .copied()
                .find(|id| left.contains_key(id))
                .expect("one admitted");
            g = left.remove(&id).unwrap().wait(&|| false).unwrap();
        }
        let steps = adm.steps() - before;
        assert!(steps <= 30_000, "{steps} steps");
        drop(g);
        assert_eq!(adm.waiting(), 0);
    }

    /// A queued ticket's place as its notice says it.
    fn notice_position(adm: &Admission, id: u64) -> u32 {
        match adm.try_wait_state(id) {
            Some(crate::notice::WaitState::Queued { position, .. }) => position,
            s => panic!("not queued: {s:?}"),
        }
    }

    /// Each ticket's place by a fresh simulation, without the cache.
    fn fresh_positions(adm: &Admission) -> HashMap<u64, u32> {
        let g = adm.lock();
        let order = g.q.order(POSITION_STEPS, (g.clock)());
        order
            .iter()
            .enumerate()
            .map(|(i, &t)| (t, i as u32 + 1))
            .collect()
    }

    /// Notices with the queue unchanged cost one simulation in all, not one
    /// each; a change is seen by the next notice, and what notices say is exactly what a
    /// fresh simulation says.
    #[test]
    fn notices_simulate_once_per_queue_change() {
        let adm = pool(1, 1);
        let g = adm.try_acquire(Kind::Local).unwrap();
        let mut tickets: Vec<Ticket> = (0..500u32)
            .map(|i| adm.ticket_for(Kind::Local, build(i % 50), GIB))
            .collect();
        let fresh = fresh_positions(&adm);
        let before = adm.orders();
        for t in &tickets {
            assert_eq!(notice_position(&adm, t.id), fresh[&t.id]);
        }
        assert_eq!(
            adm.orders() - before,
            1,
            "500 notices, no queue change: one simulation"
        );
        // A change (a new ticket, a boost, a ticket gone) is seen at once.
        tickets.push(adm.ticket_for(Kind::Local, build(7), GIB));
        let changed = |adm: &Admission, tickets: &[Ticket]| {
            let fresh = fresh_positions(adm);
            for t in tickets {
                assert_eq!(notice_position(adm, t.id), fresh[&t.id]);
            }
        };
        changed(&adm, &tickets);
        tickets[300].booster().boost();
        assert_eq!(notice_position(&adm, tickets[300].id), 1);
        changed(&adm, &tickets);
        tickets.remove(300);
        changed(&adm, &tickets);
        // `status` reads the same order.
        let q = adm.queued();
        let fresh = fresh_positions(&adm);
        for (i, t) in q.iter().enumerate() {
            assert_eq!(t.position, Some(i as u32 + 1));
        }
        assert_eq!(q.len(), fresh.len());
        drop((tickets, g));
    }

    /// The order changes with no queue change when a ticket turns aged; the
    /// cached order is not used past that instant.
    #[test]
    fn notice_order_follows_aging() {
        let (adm, g, offset) = clocked_pool();
        let xs: Vec<Ticket> = (0..5)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        *offset.lock().unwrap() = Duration::from_secs(10);
        let ss: Vec<Ticket> = (0..12)
            .map(|i| adm.ticket_for(Kind::Local, build(10 + i), GIB))
            .collect();
        // Not aged: the single-request builds first.
        assert_eq!(notice_position(&adm, xs[0].id), 13);
        assert_eq!(notice_position(&adm, ss[0].id), 1);
        // x1..x5 turn aged at 120 s: x1 takes the aged share (the 3rd admission from here).
        *offset.lock().unwrap() = AGED + Duration::from_secs(1);
        assert_eq!(notice_position(&adm, xs[0].id), 3);
        let fresh = fresh_positions(&adm);
        for t in xs.iter().chain(&ss) {
            assert_eq!(notice_position(&adm, t.id), fresh[&t.id]);
        }
        drop((xs, ss, g));
    }

    /// Bench (`--release --ignored --nocapture`): what queued tickets' notices
    /// cost at depth N on a 14-core pool with every slot held. `pos`: one notice; `burst`:
    /// every ticket's notice, the queue unchanged; `churn`: the same with a ticket queued every
    /// 10 notices.
    #[test]
    #[ignore = "benchmark"]
    fn bench_notice_position() {
        let mut out = Vec::new();
        for n in [3_000u32, 10_000] {
            let adm = pool(14, 14);
            memory(&adm, 512 * GIB, 1024 * GIB);
            let held: Vec<SlotGuard> = (0..14)
                .map(|_| adm.try_acquire(Kind::Local).unwrap())
                .collect();
            let builds = n / 14;
            let mut tickets: Vec<Ticket> = (0..n)
                .map(|i| adm.ticket_for(Kind::Local, build(i % builds), GIB))
                .collect();
            let mid = tickets[n as usize / 2].id;
            let reps = 20;
            let t = Instant::now();
            for _ in 0..reps {
                assert!(adm.try_wait_state(mid).is_some());
            }
            let pos = t.elapsed().as_secs_f64() / f64::from(reps);
            let ids: Vec<u64> = tickets.iter().map(|t| t.id).collect();
            let t = Instant::now();
            for &id in &ids {
                assert!(adm.try_wait_state(id).is_some());
            }
            let burst = t.elapsed().as_secs_f64();
            let t = Instant::now();
            for (i, &id) in ids.iter().enumerate() {
                if i % 10 == 9 {
                    tickets.push(adm.ticket_for(Kind::Local, build(i as u32 % builds), GIB));
                }
                assert!(adm.try_wait_state(id).is_some());
            }
            let churn = t.elapsed().as_secs_f64();
            out.push(format!(
                "pos{n}_us={:.1} burst{n}_ms={:.2} churn{n}_ms={:.1}",
                pos * 1e6,
                burst * 1e3,
                churn * 1e3
            ));
            drop((tickets, held));
        }
        println!("BENCH {}", out.join(" "));
    }

    /// The planner's estimate of a queued unit's wait: the queued
    /// tickets and one more (or a queued ticket's place), × the mean local compile, ÷ cores;
    /// the caller's mean until 5 compiles were timed.
    #[test]
    fn queue_wait_estimate() {
        let s = Duration::from_secs;
        let adm = pool(2, 1);
        let _a = adm.try_acquire(Kind::Local).unwrap();
        let _b = adm.try_acquire(Kind::Local).unwrap();
        assert_eq!(adm.queue_wait(None, None, Use::Compile), None);
        assert_eq!(adm.queue_wait(Some(s(4)), None, Use::Compile), Some(s(2)));
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        assert_eq!(adm.queue_wait(Some(s(4)), None, Use::Compile), Some(s(4)));
        assert_eq!(
            adm.queue_wait(Some(s(4)), Some(t.id()), Use::Compile),
            Some(s(2)),
            "first in line"
        );
        for _ in 0..5 {
            adm.record_compile(s(10));
        }
        assert_eq!(adm.queue_wait(Some(s(4)), None, Use::Compile), Some(s(10)));
    }

    /// A unit about to queue goes in its build's turn, not behind every other build's backlog.
    #[test]
    fn queue_wait_of_a_new_unit_counts_the_builds_turns() {
        let s = Duration::from_secs;
        let adm = pool(1, 1);
        let _held = adm.try_acquire(Kind::Local).unwrap();
        let _big: Vec<_> = (0..60)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        let _small: Vec<_> = (0..2)
            .map(|_| adm.ticket_for(Kind::Local, build(2), GIB))
            .collect();
        let new = adm.queue_wait_in(&build(2), Some(s(1)), None, Use::Compile, GIB);
        let t = adm.ticket_for(Kind::Local, build(2), GIB);
        let queued = adm.queue_wait(Some(s(1)), Some(t.id()), Use::Compile);
        assert_eq!((new, queued), (Some(s(6)), Some(s(6))));
        // The build with the backlog waits behind all of it.
        let big = adm.queue_wait_in(&build(1), Some(s(1)), None, Use::Compile, GIB);
        assert_eq!(big, Some(s(64)));
    }

    /// Fewer slots moving than cores (a memory floor, tokens held by codegen): the rate local
    /// compiles ended at lately says how long the queue takes, when that is longer than
    /// cores would. While the head waits on memory, at least as long as the queue stands still.
    #[test]
    fn queue_wait_follows_the_rate_compiles_end_at() {
        let s = Duration::from_secs;
        let (adm, _g, offset) = clocked_pool();
        let mut queued = Vec::new();
        for _ in 0..50 {
            queued.push(adm.ticket_for(Kind::Local, build(2), GIB));
        }
        // One compile of 2 s ending every 10 s: a fifth of the one slot.
        for _ in 0..6 {
            *offset.lock().unwrap() += s(10);
            adm.record_compile(s(2));
        }
        let wait = adm.queue_wait(None, None, Use::Compile).unwrap();
        let by_rate = s(51 * 50 / 6);
        assert!(
            wait.abs_diff(by_rate) < s(1),
            "{wait:?} against {by_rate:?}"
        );
        assert!(wait > s(51 * 2), "longer than cores alone say");
        let last = queued.last().unwrap().id();
        assert!(
            adm.queue_wait(None, Some(last), Use::Compile)
                .unwrap()
                .abs_diff(s(50 * 50 / 6))
                < s(1)
        );
        // A minute later with nothing ended: the rate is forgotten.
        *offset.lock().unwrap() += s(61);
        assert_eq!(adm.queue_wait(None, None, Use::Compile), Some(s(51 * 2)));
        adm.lock().mem_wait = Some((queued[0].id(), WaitOn::Tokens));
        adm.lock().last_admit = Some(Instant::now());
        assert_eq!(adm.queue_wait(None, None, Use::Compile), Some(s(51 * 2)));
        adm.lock().last_admit = Instant::now().checked_sub(s(300));
        let stands = adm.queue_wait(None, None, Use::Compile).unwrap();
        assert!(stands.abs_diff(s(300)) < s(5), "{stands:?}");
    }

    /// A ticket that has its slot waits no more, whatever is queued behind it.
    #[test]
    fn queue_wait_of_an_admitted_ticket_is_nothing() {
        let adm = pool(1, 1);
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        let next = adm.ticket_for(Kind::Local, build(1), GIB);
        let wait = |t: &Ticket| {
            let mean = Some(Duration::from_secs(4));
            adm.queue_wait(mean, Some(t.id()), Use::Compile)
        };
        assert!(admitted(&t));
        assert_eq!(wait(&t), Some(Duration::ZERO));
        assert_eq!(wait(&next), Some(Duration::from_secs(4)));
    }

    /// Tokens lent to threads come back long before a compile ends: the first tickets wait only
    /// for those, the ones behind them for compiles.
    #[test]
    fn queue_wait_counts_on_the_tokens_lent_to_threads() {
        let s = Duration::from_secs;
        let adm = pool(4, 1);
        let held: Vec<_> = (0..2)
            .map(|_| adm.try_acquire(Kind::Local).unwrap())
            .collect();
        let _lent: Vec<_> = (0..2)
            .map(|_| adm.lend_token(held[0].id, true).unwrap())
            .collect();
        let queued: Vec<_> = (0..3)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        let wait = |i: usize| adm.queue_wait(Some(s(8)), Some(queued[i].id()), Use::Compile);
        assert_eq!(wait(0), Some(LENT_BACK));
        assert_eq!(wait(1), Some(LENT_BACK));
        assert_eq!(wait(2), Some(s(2)), "one compile of the four slots");
        // No token helps a queue that waits on memory.
        adm.lock().mem_wait = Some((queued[0].id(), WaitOn::Tokens));
        adm.lock().last_admit = Some(Instant::now());
        assert_eq!(wait(0), Some(s(2)));
    }

    /// Tokens lent to threads that end late (other programs have the cores) are not counted on
    /// once a ticket has waited a while: the queue then takes as long as compiles do, and at
    /// least as long as it stood still.
    #[test]
    fn queue_wait_does_not_count_on_lent_tokens_that_are_late() {
        let s = Duration::from_secs;
        let adm = pool(4, 1);
        let base = Instant::now();
        let offset = Arc::new(Mutex::new(Duration::ZERO));
        let o = offset.clone();
        adm.set_clock(Arc::new(move || base + *o.lock().unwrap()));
        let held: Vec<_> = (0..2)
            .map(|_| adm.try_acquire(Kind::Local).unwrap())
            .collect();
        let _lent: Vec<_> = (0..2)
            .map(|_| adm.lend_token(held[0].id, true).unwrap())
            .collect();
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        let wait = || adm.queue_wait(Some(s(8)), Some(t.id()), Use::Compile);
        adm.lock().last_admit = Some(base);
        assert_eq!(wait(), Some(LENT_BACK));
        *offset.lock().unwrap() = s(5);
        assert_eq!(wait(), Some(s(2)), "one compile of the four slots");
        // Nothing admitted for longer than that, though tickets wait.
        *offset.lock().unwrap() = s(60);
        adm.lock().last_admit = base.checked_sub(s(30));
        let stands = wait().unwrap();
        assert!(stands >= s(30) && stands < s(60), "{stands:?}");
    }

    /// With tickets queued, the queue turns over at the slots admitted now, not at every
    /// core: fewer while memory or tokens hold the rest back, never fewer than the memory
    /// gate's floor.
    #[test]
    fn queue_wait_counts_the_slots_admitted_now() {
        let s = Duration::from_secs;
        let adm = pool(18, 1);
        let held: Vec<_> = (0..18)
            .map(|_| adm.try_acquire(Kind::Local).unwrap())
            .collect();
        let _queued: Vec<_> = (0..35)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        // 36th in line, 3 s a compile.
        assert_eq!(
            adm.queue_wait(Some(s(3)), None, Use::Compile),
            Some(s(6)),
            "all 18"
        );
        adm.lock().local = 3;
        assert_eq!(
            adm.queue_wait(Some(s(3)), None, Use::Compile),
            Some(s(36)),
            "3 admitted"
        );
        adm.lock().local = 0;
        assert_eq!(
            adm.queue_wait(Some(s(3)), None, Use::Compile),
            Some(s(54)),
            "the floor, 2"
        );
        adm.lock().local = 18;
        drop(held);
        assert_eq!(turning_slots(3, 2, 18, false), 18, "nothing queued");
        assert_eq!(turning_slots(1, 2, 1, true), 1, "floor above the cores");
    }

    /// A head of work held on memory holds no compile back past the compile floor: a
    /// compile's wait counts that floor's slots turning; work's own wait every slot admitted.
    #[test]
    fn queue_wait_under_a_held_head_of_the_other_use() {
        let s = Duration::from_secs;
        let adm = pool(18, 1);
        let _held: Vec<_> = (0..18)
            .map(|_| adm.try_acquire(Kind::Local).unwrap())
            .collect();
        let work = adm.ticket_using(Kind::Local, build(1), GIB, Use::Work);
        let _queued: Vec<_> = (0..35)
            .map(|_| adm.ticket_for(Kind::Local, build(1), GIB))
            .collect();
        adm.lock().mem_wait = Some((work.id(), WaitOn::Tokens));
        adm.lock().last_admit = Some(Instant::now());
        // 37th in line, 3 s a compile, the compile floor's 2 slots turning.
        assert_eq!(
            adm.queue_wait(Some(s(3)), None, Use::Compile),
            Some(Duration::from_millis(55_500))
        );
        assert_eq!(
            adm.queue_wait(Some(s(3)), None, Use::Work),
            Some(Duration::from_secs_f64(37.0 * 3.0 / 18.0))
        );
        assert_eq!(
            adm.queue_wait(Some(s(3)), Some(work.id()), Use::Compile),
            Some(Duration::from_secs_f64(3.0 / 18.0)),
            "the ticket's own use"
        );
    }

    /// Within a build, the ticket with the most work after it goes first; equal ranks and
    /// unknown ones (0, last) go in the order they came.
    #[test]
    fn a_builds_tickets_go_by_the_work_after_them() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        let t = |rank| adm.ticket_ranked(Kind::Local, build(1), GIB, Use::Compile, rank);
        let (unknown, short, long, short_too) = (t(0), t(5_000), t(60_000), t(5_000));
        assert_eq!(long.position().0, 1);
        assert_eq!(short.position().0, 2);
        assert_eq!(short_too.position().0, 3);
        assert_eq!(unknown.position().0, 4);
        drop(held);
        assert!(admitted(&long));
        assert!(!admitted(&short));
    }

    #[test]
    fn position_and_eta() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        for _ in 0..5 {
            adm.record_compile(Duration::from_secs(10));
        }
        let mut tickets = Vec::new();
        for b in 1..=3 {
            for _ in 0..3 {
                tickets.push(adm.ticket_for(Kind::Local, build(b), GIB));
            }
        }
        let last = tickets.last().unwrap();
        assert_eq!(last.position(), (9, 9, Some(90)));
        assert_eq!(tickets[0].position(), (1, 9, Some(10)));
        drop(held);
        assert!(admitted(&tickets[0]));
        assert_eq!(tickets[8].position(), (8, 8, Some(80)));
        // Without 5 compiles timed, no eta.
        let fresh = pool(1, 1);
        let _h = fresh.try_acquire(Kind::Local).unwrap();
        let t = fresh.ticket_for(Kind::Local, build(1), GIB);
        assert_eq!(t.position(), (1, 1, None));
        // `queued` lists them in that order, labelled.
        tickets[8].set_label("c3");
        let q = adm.queued();
        assert_eq!(q.len(), 8);
        assert_eq!(q[7].label, "c3");
        assert_eq!(q[7].position, Some(8));
        assert_eq!(q[7].waiting_on, WaitOn::Tokens);
    }

    /// A capped request takes a local token only while fewer than its cap hold one, whatever
    /// is queued; a release lets the next one in.
    #[test]
    fn capped_acquire_respects_the_cap() {
        let adm = pool(4, 1);
        let b = build(1);
        let a = adm.try_acquire_capped(&b, GIB, 2).expect("first");
        let _c = adm.try_acquire_capped(&b, GIB, 2).expect("second");
        assert!(adm.try_acquire_capped(&b, GIB, 2).is_none(), "the cap");
        assert!(adm.try_acquire_capped(&b, GIB, 0).is_none(), "cap 0 never");
        assert_eq!(adm.local_in_use(), 2);
        // Plain requests still get the rest.
        let _d = adm.try_acquire(Kind::Local).expect("uncapped");
        drop(a);
        assert!(
            adm.try_acquire_capped(&b, GIB, 3).is_some(),
            "under the cap again"
        );
    }

    /// Admitted work's tokens (a build script's, with its extras) are not compiles: a capped
    /// compile still gets a token while fewer than the cap's compiles run here.
    #[test]
    fn capped_acquire_does_not_count_admitted_work() {
        let adm = pool(8, 1);
        let b = build(1);
        let work: Vec<SlotGuard> = (0..5)
            .map(|_| {
                adm.try_acquire_using(Kind::Local, &b, GIB, Use::Work)
                    .unwrap()
            })
            .collect();
        assert_eq!(adm.local_in_use(), 5);
        let a = adm.try_acquire_capped(&b, GIB, 2).expect("first compile");
        let _c = adm.try_acquire_capped(&b, GIB, 2).expect("second compile");
        assert!(adm.try_acquire_capped(&b, GIB, 2).is_none(), "the cap");
        drop(work);
        drop(a);
        assert!(adm.try_acquire_capped(&b, GIB, 2).is_some());
    }

    /// A build's fair share of the pool is the pool ÷ the builds with compiles or work queued
    /// or admitted: all of it with one (or none) active.
    #[test]
    fn fair_share_divides_the_pool_among_active_builds() {
        let adm = pool(18, 18);
        assert_eq!(adm.fair_share(), 18);
        let a = adm
            .try_acquire_using(Kind::Local, &build(1), GIB, Use::Work)
            .unwrap();
        assert_eq!(adm.fair_share(), 18, "its own build alone");
        let b = adm.try_acquire_for(Kind::Local, &build(2), GIB).unwrap();
        let c = adm.try_acquire_for(Kind::Local, &build(3), GIB).unwrap();
        assert_eq!(adm.fair_share(), 6);
        drop((b, c));
        assert_eq!(adm.fair_share(), 18);
        drop(a);
    }

    /// A request past its deadline stays queued while the queue moves, and leaves once nothing
    /// was admitted for the stuck time.
    #[test]
    fn an_overdue_request_stays_while_the_queue_moves() {
        let adm = pool(1, 1);
        adm.set_stuck_after(Duration::from_millis(1500));
        let mut held = adm.acquire(Kind::Local);
        let t = adm.ticket_for(Kind::Local, build(1), GIB);
        let deadline = Instant::now() + Duration::from_millis(100);
        let waiter = std::thread::spawn(move || {
            let r = t.wait_until(&|| false, Some(deadline));
            (r.map(drop), Instant::now())
        });
        let (mut moved, began) = (Instant::now(), Instant::now());
        while began.elapsed() < Duration::from_secs(3) {
            // A boosted one goes first, so the overdue one is never admitted.
            let next = adm.ticket_for(Kind::Local, build(2), GIB);
            next.booster().boost();
            drop(held);
            held = next.wait(&|| false).unwrap();
            moved = Instant::now();
            std::thread::sleep(Duration::from_millis(50));
        }
        let (r, left) = waiter.join().unwrap();
        assert_eq!(r, Err(Gone::TimedOut));
        assert!(left.duration_since(moved) >= Duration::from_millis(1400));
        drop(held);
    }

    /// A request past its deadline that waits on memory stays, though nothing was admitted for
    /// the stuck time: outside admission it would take the memory there isn't. It leaves once no
    /// slot changed hands for much longer.
    #[test]
    fn an_overdue_request_that_waits_on_memory_stays() {
        let adm = pool(4, 4);
        let mem = memory(&adm, 64 * GIB, 64 * GIB);
        adm.set_stuck_after(Duration::from_millis(100));
        adm.set_timing(Duration::from_millis(20), KILL_GRACE);
        let held: Vec<SlotGuard> = (0..2).map(|_| adm.acquire(Kind::Local)).collect();
        mem.lock().unwrap().available = 0;
        let began = Instant::now();
        let queued = adm.ticket_for(Kind::Local, build(1), GIB);
        let borrower = {
            let adm = adm.clone();
            std::thread::spawn(move || {
                let (none, now) = (|| false, Some(Instant::now()));
                let r = adm.borrow(&build(2), GIB, Use::Compile, None, &none, now, &|_| {});
                (r.map(drop), Instant::now())
            })
        };
        let r = queued.wait_until(&|| false, Some(Instant::now()));
        let left = Instant::now();
        assert!(matches!(r, Err(Gone::TimedOut)), "{r:?}");
        let (r, borrower_left) = borrower.join().unwrap();
        assert_eq!(r, Err(Gone::TimedOut));
        let stuck = Duration::from_millis(100) * SHORT_OF_MEMORY - Duration::from_millis(50);
        for at in [left, borrower_left] {
            assert!(at.duration_since(began) >= stuck, "{:?}", at - began);
        }
        // Memory frees: it has its slot, long past the deadline.
        let queued = adm.ticket_for(Kind::Local, build(1), GIB);
        let freed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            mem.lock().unwrap().available = 64 * GIB;
        });
        adm.set_stuck_after(Duration::from_secs(60));
        assert!(queued.wait_until(&|| false, Some(began)).is_ok());
        freed.join().unwrap();
        drop(held);
    }

    /// Taken by [`Ticket::try_admitted`], a ticket past its deadline is overdue no more.
    #[test]
    fn try_admitted_leaves_the_overdue() {
        let adm = pool(1, 1);
        adm.set_stuck_after(Duration::ZERO);
        let held = adm.acquire(Kind::Local);
        let mut t = adm.ticket_for(Kind::Local, build(1), GIB);
        let now = Instant::now();
        adm.lock().last_release = Some(now);
        assert!(
            adm.lock()
                .overdue_turn(t.id, GIB, Use::Compile, now)
                .is_err()
        );
        drop(held);
        assert!(t.try_admitted().is_some());
        assert!(adm.lock().overdue.is_empty());
    }

    /// A release wakes only the parked tickets that could take a slot here.
    #[test]
    fn a_release_wakes_no_ticket_that_waits_for_a_peer() {
        let adm = pool(1, 1);
        let held = adm.acquire(Kind::Local);
        let [capped, rule] = [true, false].map(|r| adm.parked_ticket(GIB, r));
        drop(held);
        let woken = |t: &Ticket| adm.lock().waiters[&t.id].woken;
        assert!(woken(&capped) && !woken(&rule));
        adm.cancel_build(1);
        assert!(woken(&rule), "its cargo may have died");
    }

    /// A borrow waiting on memory looks again as a slot is released, not at the next sample.
    #[test]
    fn a_release_wakes_a_waiting_borrow() {
        let adm = pool(4, 4);
        adm.set_timing(Duration::from_secs(600), KILL_GRACE);
        memory(&adm, 8 * GIB, 64 * GIB);
        let held: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), 3 * GIB / 2);
                t.wait(&|| false).unwrap()
            })
            .collect();
        let (tx, rx) = mpsc::channel();
        let (a, waits) = (adm.clone(), tx.clone());
        let borrower = std::thread::spawn(move || {
            let on_wait = |_| waits.send(false).unwrap();
            let b = build(9);
            let r = a.borrow(&b, 2 * GIB, Use::Compile, None, &|| false, None, &on_wait);
            tx.send(r.is_ok()).unwrap();
        });
        assert!(!rx.recv().unwrap(), "held back");
        drop(held);
        let mut got = false;
        while !got {
            got = rx.recv_timeout(Duration::from_secs(60)).expect("woken");
        }
        borrower.join().unwrap();
    }

    /// Whatever the memory, a compile that a lone test waits on goes in: nothing else runs, and
    /// the test can't end before it. The next one waits while it runs.
    #[test]
    fn a_borrow_its_waiting_lender_alone_runs_for_goes_in_under_critical_pressure() {
        let adm = pool(8, 8);
        let mem = memory(&adm, 60 * GIB, 64 * GIB);
        let test = adm.ticket_using(Kind::Local, build(1), GIB, Use::Work);
        let test = test.wait(&|| false).unwrap();
        let _extra = adm.try_acquire_extra(&build(1), test.id()).unwrap();
        mem.lock().unwrap().pressure = Pressure::Critical;
        let borrow = || {
            let (b, now) = (build(1), Some(Instant::now()));
            let lender = Some(test.id());
            adm.borrow(&b, GIB, Use::Compile, lender, &|| true, now, &|_| {})
        };
        let first = borrow().expect("nothing else runs");
        assert!(matches!(borrow(), Err(Gone::GaveUp)));
        first.rustc_exited();
        assert!(borrow().is_ok());
    }

    /// A second loan for a slot replaces the first, whose tokens go back.
    #[cfg(unix)]
    #[test]
    fn a_second_loan_replaces_the_first() {
        let td = tempfile::tempdir().unwrap();
        let (adm, _lv) = watched_pool(td.path(), 4);
        let js = adm.jobserver().unwrap();
        let slot = adm.acquire(Kind::Local);
        for id in [100, 101] {
            let extra = adm.try_acquire_extra(&build(1), slot.id()).unwrap();
            let loan = js.loan(id, 1).unwrap();
            slot.lend_with(loan, vec![extra], Rank::fixed(1));
        }
        drop(slot);
        assert_eq!(adm.summary().local_in_use, 0);
    }

    /// `adm`'s clock, moved on by what the test sets.
    fn moving_clock(adm: &Admission) -> Arc<Mutex<Duration>> {
        let (base, offset) = (Instant::now(), Arc::new(Mutex::new(Duration::ZERO)));
        let o = offset.clone();
        adm.set_clock(Arc::new(move || base + *o.lock().unwrap()));
        offset
    }

    /// A compile that needs more memory than there is, once aged, is first in line until it goes
    /// in, whatever else is queued: its every fourth turn may each time fall where nothing has
    /// room, and the place that frees next would go to another.
    #[test]
    fn an_aged_compile_has_the_next_memory_there_is() {
        let adm = pool(8, 8);
        memory(&adm, 7 * GIB, 64 * GIB);
        let offset = moving_clock(&adm);
        let ask = |i, need| adm.ticket_for(Kind::Local, build(i), need);
        let mut running: Vec<SlotGuard> = (1..=2)
            .map(|i| ask(i, 3 * GIB / 2).wait(&|| false).unwrap())
            .collect();
        let oldest = ask(3, 5 * GIB);
        let sibling = ask(3, 5 * GIB);
        *offset.lock().unwrap() = AGED;
        // Each round a small compile goes in past the head, a build of one compile comes that
        // needs more than there is, and one of the two that run ends.
        let mut later = Vec::new();
        let mut rounds = 0;
        while !admitted(&oldest) {
            assert!(rounds < 8, "never went in");
            later.push(ask(10 + rounds, 5 * GIB));
            let at_turn = || adm.lock().q.admits % AGED_SHARE == AGED_SHARE - 1;
            let small = ask(100 + rounds, TRIFLE);
            assert!(admitted(&small));
            drop(small);
            // The place comes free when it is another's turn.
            while at_turn() {
                assert!(admitted(&ask(200 + rounds, TRIFLE)));
            }
            running.remove(0);
            if let Some(i) = later.iter().position(admitted) {
                running.push(later.remove(i).wait(&|| false).unwrap());
            }
            rounds += 1;
        }
        assert!(rounds <= 4, "{rounds}");
        assert!(!admitted(&sibling), "one place, one compile");
    }

    /// The same where its drive runs low: those for other drives, which pass it, use up no turn of
    /// its, and it goes in before a newer one for that drive that the order puts first.
    #[test]
    fn an_aged_compile_has_the_next_place_on_its_drive() {
        let adm = pool(8, 8);
        memory(&adm, 64 * GIB, 64 * GIB);
        low_drive(&adm, 1);
        let offset = moving_clock(&adm);
        let ask = |n| adm.ticket_for(Kind::Local, build(n), 0);
        let mut running = Some(ask(1).wait(&|| false).unwrap());
        let oldest = ask(2);
        let sibling = ask(2);
        *offset.lock().unwrap() = AGED;
        let mut later = Vec::new();
        let at_turn = || adm.lock().q.admits % AGED_SHARE == AGED_SHARE - 1;
        let mut rounds = 0;
        while !admitted(&oldest) {
            assert!(rounds < 6, "never went in");
            later.push(ask(3 + rounds));
            while !at_turn() {
                assert!(admitted(&ask(11)));
            }
            // Its turn, and no room there: another drive's goes in.
            assert!(admitted(&ask(12)));
            assert!(!at_turn());
            running = None;
            if let Some(i) = later.iter().position(admitted) {
                running = Some(later.remove(i).wait(&|| false).unwrap());
            }
            rounds += 1;
        }
        assert_eq!(rounds, 1, "newer ones went first");
        assert!(!admitted(&sibling), "one place, one compile");
        drop(running);
    }

    /// What a compile is predicted to need counts in full while it is young. One that ran for a
    /// while and holds little counts for about as much again: two large ones that take ten
    /// minutes to grow would else keep every other compile out all that time.
    #[test]
    fn a_long_compile_counts_for_what_it_may_soon_take() {
        let adm = pool(18, 18);
        memory(&adm, 14 * GIB, 64 * GIB);
        let offset = moving_clock(&adm);
        let running: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), 11 * GIB);
                let g = t.wait(&|| false).unwrap();
                assert!(g.bind_rustc(std::process::id() as crate::sys::Pid, 11 * GIB));
                g
            })
            .collect();
        let queued: Vec<Ticket> = (3..20)
            .map(|i| adm.ticket_for(Kind::Local, build(i), GIB))
            .collect();
        let n = || queued.iter().filter(|t| admitted(t)).count();
        assert_eq!(n(), 0, "young");
        *offset.lock().unwrap() = SETTLED;
        let deadline = Instant::now() + Duration::from_secs(60);
        while n() < 6 {
            assert!(Instant::now() < deadline, "{} went in", n());
            std::thread::sleep(Duration::from_millis(20));
        }
        // 14 less the reserve and a GiB or so for each of the two.
        assert!(n() <= 9, "{}", n());
        drop(running);
    }

    /// A large one waits for what the running ones are yet to take: it would grow with them, and
    /// all of them swap. Small ones go in meanwhile.
    #[test]
    fn a_large_compile_counts_what_the_running_ones_will_take() {
        let adm = pool(18, 18);
        memory(&adm, 20 * GIB, 64 * GIB);
        let offset = moving_clock(&adm);
        let running: Vec<SlotGuard> = (1..=2)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), 11 * GIB);
                let g = t.wait(&|| false).unwrap();
                assert!(g.bind_rustc(std::process::id() as crate::sys::Pid, 11 * GIB));
                g
            })
            .collect();
        *offset.lock().unwrap() = SETTLED;
        let large = adm.ticket_for(Kind::Local, build(3), 6 * GIB);
        assert!(!admitted(&large));
        let small = adm.ticket_for(Kind::Local, build(4), GIB);
        assert!(admitted(&small));
        drop((running, small));
    }

    /// What the running ones have in swap is not to be had again.
    #[test]
    fn memory_of_running_compiles_in_swap_is_owed() {
        let adm = pool(18, 18);
        memory(&adm, 16 * GIB, 64 * GIB);
        adm.lock().held_by = |_| Some((3 * GIB, 0));
        let _running: Vec<SlotGuard> = (1..=6)
            .map(|i| {
                let t = adm.ticket_for(Kind::Local, build(i), 0);
                let g = t.wait(&|| false).unwrap();
                assert!(g.bind_rustc(std::process::id() as crate::sys::Pid, 2 * GIB));
                g
            })
            .collect();
        assert_eq!(adm.mem_headroom(), Some(12 * GIB));
        adm.lock().held_by = |_| Some((3 * GIB, 2 * GIB));
        assert_eq!(adm.mem_headroom(), Some(6 * GIB), "half of 12");
        let large = adm.ticket_for(Kind::Local, build(7), 3 * GIB);
        assert!(!admitted(&large), "all of it");
        let small = adm.ticket_for(Kind::Local, build(8), GIB);
        assert!(admitted(&small));
    }

    /// The memory gate's looks keep the most a running rustc was seen to hold.
    #[test]
    fn the_gate_sees_what_a_rustc_holds() {
        let adm = pool(8, 8);
        memory(&adm, 60 * GIB, 64 * GIB);
        let slot = adm.acquire(Kind::Local);
        assert_eq!(adm.rss_seen(slot.id()), 0);
        assert!(slot.bind_rustc(std::process::id() as crate::sys::Pid, GIB));
        let _held: Vec<SlotGuard> = (0..2).map(|_| adm.acquire(Kind::Local)).collect();
        assert!(adm.rss_seen(slot.id()) > 0);
        assert!(adm.sampler.compiles() > 0, "not idle");
    }

    /// A new cargo that got a dead one's pid while handlers of that one last is not dead.
    #[test]
    fn a_new_cargo_with_a_dead_ones_pid_is_not_dead() {
        let adm = pool(1, 1);
        let me = std::process::id();
        let old = adm.cargo(me);
        {
            let mut g = adm.lock();
            let c = g.cargos.get_mut(&me).unwrap();
            (c.start, c.dead) = (Some(1), true);
        }
        assert!(old.dead());
        let new = adm.cargo(me);
        assert!(!new.dead());
        drop(old);
        assert!(adm.lock().cargos[&me].watch.is_some());
        drop(new);
        assert!(adm.lock().cargos.is_empty());
    }

    /// A rustc that made its process group after it was bound (one the wrapper `exec`d) takes
    /// its linker with it when its cargo dies.
    #[cfg(unix)]
    #[test]
    fn a_dead_cargos_linker_goes_with_its_late_group() {
        let adm = pool(1, 1);
        adm.set_timing(MEM_RESAMPLE, Duration::from_millis(300));
        let cargo = Sleeper::new();
        let cpid = cargo.pid() as u32;
        let _guard = adm.cargo(cpid);
        let b = BuildId {
            cargo_pid: cpid,
            target_dir: PathBuf::from("/t/c"),
        };
        let slot = adm.ticket_for(Kind::Local, b, GIB);
        let slot = slot.wait(&|| false).unwrap();
        // Told to, it makes its group and starts a linker that ignores SIGTERM.
        let script = "$| = 1; <STDIN>; setpgrp(0, 0); my $p = fork; \
                      if (!$p) { $SIG{TERM} = 'IGNORE'; print \"$$\\n\"; sleep 600; exit } \
                      sleep 600;";
        let mut rustc = std::process::Command::new("perl")
            .args(["-e", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        assert!(slot.bind_rustc(rustc.id() as crate::sys::Pid, GIB));
        rustc.stdin.take().unwrap().write_all(b"\n").unwrap();
        let mut line = String::new();
        let out = rustc.stdout.take().unwrap();
        std::io::BufRead::read_line(&mut io::BufReader::new(out), &mut line).unwrap();
        let linker: crate::sys::Pid = line.trim().parse().unwrap();
        assert!(procwatch::start_time(linker).is_some());
        drop(cargo);
        rustc.wait().unwrap();
        let since = Instant::now();
        while procwatch::start_time(linker).is_some() {
            assert!(since.elapsed() < Duration::from_secs(30), "it runs on");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Requests past the same queue deadline leave for the fallback cap one per
    /// `mem_resample`, the smallest prediction first once one has left; one admitted meanwhile
    /// takes its slot instead.
    #[test]
    fn overdue_requests_leave_one_at_a_time() {
        let adm = pool(1, 1);
        let spacing = Duration::from_millis(150);
        adm.set_timing(spacing, KILL_GRACE);
        adm.set_stuck_after(Duration::ZERO);
        let held = adm.acquire(Kind::Local);
        let deadline = Instant::now() + Duration::from_millis(100);
        let (tx, rx) = mpsc::channel::<(u64, Instant)>();
        let mut threads = Vec::new();
        for i in [5u64, 3, 1, 4, 2] {
            let t = adm.ticket_for(Kind::Local, build(i as u32), i * GIB);
            let tx = tx.clone();
            threads.push(std::thread::spawn(move || {
                let r = t.wait_until(&|| false, Some(deadline));
                assert!(matches!(r, Err(Gone::TimedOut)), "{r:?}");
                tx.send((i, Instant::now())).unwrap();
            }));
        }
        // A borrow past the same deadline (held back by memory) takes its turn too.
        let mem = memory(&adm, 0, 64 * GIB);
        mem.lock().unwrap().pressure = Pressure::Critical;
        let borrower = {
            let adm = adm.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let r = adm.borrow(
                    &build(9),
                    6 * GIB,
                    Use::Compile,
                    None,
                    &|| false,
                    Some(deadline),
                    &|_| {},
                );
                assert!(matches!(r, Err(Gone::TimedOut)));
                tx.send((6, Instant::now())).unwrap();
            })
        };
        drop(tx);
        let left: Vec<(u64, Instant)> = rx.iter().collect();
        for t in threads {
            t.join().unwrap();
        }
        borrower.join().unwrap();
        assert_eq!(left.len(), 6);
        for w in left.windows(2) {
            let gap = w[1].1.saturating_duration_since(w[0].1);
            assert!(gap >= spacing - Duration::from_millis(20), "{left:?}");
        }
        let after_first: Vec<u64> = left[1..].iter().map(|l| l.0).collect();
        let mut sorted = after_first.clone();
        sorted.sort_unstable();
        assert_eq!(after_first, sorted, "the smallest prediction first");
        assert!(adm.lock().overdue.is_empty() && adm.lock().released.is_empty());
        // Overdue but admitted before its turn: the slot is its own.
        let deadline = Instant::now();
        let a = adm.ticket_for(Kind::Local, build(1), GIB);
        let b = adm.ticket_for(Kind::Local, build(2), 2 * GIB);
        let first = std::thread::spawn(move || a.wait_until(&|| false, Some(deadline)).map(drop));
        assert!(matches!(first.join().unwrap(), Err(Gone::TimedOut)));
        // The other's turn is far off, however slow this machine is.
        adm.set_timing(Duration::from_secs(600), KILL_GRACE);
        let second = std::thread::spawn(move || b.wait_until(&|| false, Some(deadline)));
        std::thread::sleep(spacing / 3);
        drop(held);
        let g = second
            .join()
            .unwrap()
            .expect("admitted before its turn came");
        drop(g);
        assert!(adm.lock().overdue.is_empty() && adm.lock().released.is_empty());
    }

    /// A parked ticket is never queued nor admitted; a release wakes it to look again.
    #[test]
    fn parked_ticket_is_woken_by_a_release() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        let t = adm.parked_ticket(GIB, true);
        assert_eq!(adm.waiting(), 0, "not queued");
        let a2 = adm.clone();
        let w = std::thread::spawn(move || t.wait_until(&|| a2.local_in_use() == 0, None).err());
        std::thread::sleep(Duration::from_millis(50));
        assert!(!w.is_finished());
        drop(held);
        assert_eq!(w.join().unwrap(), Some(Gone::GaveUp));
        assert_eq!(adm.local_in_use(), 0, "the parked ticket took nothing");
        assert!(adm.lock().parked.is_empty(), "gone with its ticket");
    }

    #[cfg(unix)]
    #[test]
    fn cancel_build_empties_its_queue() {
        let adm = pool(1, 1);
        let held = adm.try_acquire(Kind::Local).unwrap();
        let dead = BuildId {
            cargo_pid: 4242,
            target_dir: PathBuf::from("/t/x"),
        };
        let ts: Vec<Ticket> = (0..5)
            .map(|_| adm.ticket_for(Kind::Local, dead.clone(), GIB))
            .collect();
        let other = adm.ticket_for(Kind::Local, build(1), GIB);
        let waits: Vec<_> = ts
            .into_iter()
            .map(|t| std::thread::spawn(move || t.wait_or_cancel(&|| false).err()))
            .collect();
        assert_eq!(adm.waiting(), 6);
        adm.cancel_build(4242);
        assert_eq!(adm.waiting(), 1, "they left at once");
        for w in waits {
            assert_eq!(w.join().unwrap(), Some(Gone::Cancelled));
        }
        drop(held);
        assert!(admitted(&other));
    }

    /// A slot held until its rustc's pid exits, whatever its handler does meanwhile; then
    /// the jobserver is recounted.
    #[cfg(unix)]
    #[test]
    fn slot_held_until_rustc_exits() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 1, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(1, 1, Some(js.clone()));
        let g = adm.acquire(Kind::Local);
        let mut rustc = std::process::Command::new("sleep")
            .arg("0.5")
            .spawn()
            .unwrap();
        g.bind_rustc(rustc.id() as crate::sys::Pid, GIB);
        g.hold_until_exit(rustc.id() as crate::sys::Pid);
        assert_eq!(
            adm.summary().local_in_use,
            1,
            "held after its handler let go"
        );
        let t = adm.ticket(Kind::Local);
        assert!(!admitted(&t));
        let since = Instant::now();
        let next = t.wait(&|| false).unwrap();
        assert!(since.elapsed() >= Duration::from_millis(200));
        rustc.wait().unwrap();
        assert_eq!(adm.counters().1, 1, "recounted: it ended without an Exit");
        drop(next);
        assert_eq!(js.available(), 1, "every token back");
    }

    /// The rustc of one epoch killed together (a cargo's death) cost one
    /// jobserver rotation, not one each; a killed rustc of the epoch after still rotates, and
    /// every token comes back.
    #[cfg(unix)]
    #[test]
    fn deaths_in_one_epoch_rotate_once() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 4, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(4, 1, Some(js.clone()));
        let slots: Vec<SlotGuard> = (0..3).map(|_| adm.acquire(Kind::Local)).collect();
        for s in &slots {
            s.recount();
        }
        assert_eq!(adm.counters().1, 1, "one rotation for the three deaths");
        let later = adm.acquire(Kind::Local);
        later.recount();
        assert_eq!(adm.counters().1, 2, "a death in the new epoch rotates it");
        drop(slots);
        drop(later);
        assert_eq!(js.available(), 4, "every token back");
    }

    /// A token given back late to a retired epoch's FIFO (a codegen thread of a
    /// run that predates the rotation) wakes the pump but admits no run on that FIFO: the
    /// ticket is admitted on the current epoch's.
    #[cfg(unix)]
    #[test]
    fn pump_never_admits_on_a_retired_fifo() {
        let td = tempfile::tempdir().unwrap();
        let js = Jobserver::start(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap();
        let adm = Admission::new(2, 1, Some(js.clone()));
        let a = adm.acquire(Kind::Local);
        let old = a.auth.clone().unwrap();
        let path = old.strip_prefix("fifo:").unwrap();
        let fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .unwrap();
        // `a`'s codegen thread takes the other token: a ticket now waits on the pump.
        (&fifo).read_exact(&mut [0u8]).unwrap();
        let t = adm.ticket(Kind::Local);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!admitted(&t));
        // The epoch retires (its codegen token out); the codegen thread gives it back late,
        // to the old FIFO, which wakes the pump.
        js.rotate_now();
        (&fifo).write_all(b"+").unwrap();
        let s = t.wait(&|| false).unwrap();
        assert_ne!(
            s.auth.as_deref(),
            Some(old.as_str()),
            "on the current epoch"
        );
        drop((a, s));
    }

    /// A capped request goes past the queue and may be the one that starts a due epoch: the
    /// queue's head, whose pump waits at the old FIFO, gets a token of the new one.
    #[cfg(unix)]
    #[test]
    fn a_capped_acquire_in_a_new_epoch_wakes_the_pump() {
        let td = tempfile::tempdir().unwrap();
        let every = Duration::from_secs(2);
        let js = Jobserver::start(td.path(), 3, every, Duration::ZERO).unwrap();
        let adm = Admission::new(3, 1, Some(js.clone()));
        memory(&adm, 60 * GIB, 64 * GIB);
        let a = adm.acquire(Kind::Local);
        let path = js.path();
        let mut codegen = std::fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        // `a`'s codegen threads take the other tokens: a ticket now waits on the pump.
        codegen.read_exact(&mut [0u8; 2]).unwrap();
        let t = adm.ticket(Kind::Local);
        std::thread::sleep(every + Duration::from_millis(200));
        let capped = adm.try_acquire_capped(&build(1), GIB, 3).expect("a token");
        assert_ne!(js.path(), path, "a new epoch");
        let since = Instant::now();
        while !admitted(&t) {
            assert!(since.elapsed() < Duration::from_secs(30), "never admitted");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop((a, capped, t));
    }

    /// A cargo that dies: its queued tickets leave, its running rustc gets SIGTERM (its
    /// group, when it leads one), then SIGKILL after the grace.
    #[cfg(unix)]
    #[test]
    fn dead_cargo_cancels_and_kills() {
        let adm = pool(1, 1);
        adm.set_timing(MEM_RESAMPLE, Duration::from_millis(300));
        let mut cargo = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let cpid = cargo.id();
        let guards: Vec<CargoGuard> = (0..2).map(|_| adm.cargo(cpid)).collect();
        assert!(!guards[0].dead());
        let b = BuildId {
            cargo_pid: cpid,
            target_dir: PathBuf::from("/t/c"),
        };
        let slot = adm
            .ticket_for(Kind::Local, b.clone(), GIB)
            .wait(&|| false)
            .unwrap();
        // A rustc that ignores SIGTERM, in a group of its own.
        let mut rustc = std::process::Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        slot.bind_rustc(rustc.id() as crate::sys::Pid, GIB);
        let queued: Vec<Ticket> = (0..3)
            .map(|_| adm.ticket_for(Kind::Local, b.clone(), GIB))
            .collect();
        assert_eq!(adm.waiting(), 3);
        cargo.kill().unwrap();
        cargo.wait().unwrap();
        let since = Instant::now();
        while adm.waiting() > 0 {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(guards[1].dead());
        assert_eq!(adm.counters().2, 1);
        for t in queued {
            assert_eq!(t.wait_or_cancel(&|| false).err(), Some(Gone::Cancelled));
        }
        let st = rustc.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            st.signal(),
            Some(libc::SIGKILL),
            "SIGTERM ignored: killed after the grace"
        );
        // A new request of the dead cargo is cancelled as it comes.
        assert!(
            adm.ticket_for(Kind::Local, b.clone(), GIB)
                .wait_or_cancel(&|| false)
                .is_err()
        );
        drop(slot);
        drop(guards);
        assert!(adm.lock().cargos.is_empty());
    }

    /// A rustc whose slot is held past its handler (`hold_until_exit`, the
    /// handler's cargo guard gone) still dies with its cargo.
    #[cfg(unix)]
    #[test]
    fn held_rustc_dies_with_its_cargo() {
        let adm = pool(1, 1);
        adm.set_timing(MEM_RESAMPLE, Duration::from_millis(300));
        let mut cargo = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let cpid = cargo.id();
        let handler = adm.cargo(cpid);
        let b = BuildId {
            cargo_pid: cpid,
            target_dir: PathBuf::from("/t/held"),
        };
        let slot = adm.ticket_for(Kind::Local, b, GIB).wait(&|| false).unwrap();
        let mut rustc = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = rustc.id() as crate::sys::Pid;
        assert!(slot.bind_rustc(pid, GIB));
        // The handler ends without the wrapper's `Exit`: the slot follows the rustc.
        slot.hold_until_exit(pid);
        drop(handler);
        cargo.kill().unwrap();
        cargo.wait().unwrap();
        let st = rustc.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            st.signal(),
            Some(libc::SIGTERM),
            "signalled when its cargo died"
        );
        let since = Instant::now();
        while adm.summary().local_in_use > 0 || !adm.lock().cargos.is_empty() {
            assert!(
                since.elapsed() < Duration::from_secs(60),
                "slot and cargo let go"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A cargo that exits after its rustc did, before that rustc's held slot
    /// was let go (its exit not yet seen), ended normally: no death counted.
    #[cfg(unix)]
    #[test]
    fn cargo_exit_after_its_rustc_is_no_death() {
        let adm = pool(1, 1);
        let mut cargo = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let cpid = cargo.id();
        let handler = adm.cargo(cpid);
        let b = BuildId {
            cargo_pid: cpid,
            target_dir: PathBuf::from("/t/normal"),
        };
        let slot = adm.ticket_for(Kind::Local, b, GIB).wait(&|| false).unwrap();
        let mut rustc = std::process::Command::new("sleep")
            .arg("0.2")
            .spawn()
            .unwrap();
        assert!(slot.bind_rustc(rustc.id() as crate::sys::Pid, GIB));
        rustc.wait().unwrap();
        let deaths = adm.counters().2;
        cargo.kill().unwrap();
        cargo.wait().unwrap();
        let since = Instant::now();
        while !adm.cargo_dead(cpid) {
            assert!(since.elapsed() < Duration::from_secs(60), "its exit seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(adm.counters().2, deaths, "a normal end");
        drop((slot, handler));
    }

    /// A cargo dying with work here logs a line, through the limiter: many
    /// agents cancelling builds at once must not flood the log. The counter keeps the total.
    #[cfg(unix)]
    #[test]
    fn cargo_death_lines_are_rate_limited() {
        let adm = pool(1, 1);
        let _held = adm.try_acquire(Kind::Local).unwrap();
        let before = crate::log::suppressed("cargo_death");
        let deaths = adm.counters().2;
        let mut tickets = Vec::new();
        // No such processes: registered by hand, never watched, never signalled.
        for pid in [u32::MAX - 1, u32::MAX - 2] {
            adm.lock().cargos.insert(
                pid,
                Cargo {
                    start: None,
                    refs: 1,
                    watch: None,
                    dead: false,
                },
            );
            let b = BuildId {
                cargo_pid: pid,
                target_dir: PathBuf::from("/t/limited"),
            };
            tickets.push(adm.ticket_for(Kind::Local, b, GIB));
        }
        for pid in [u32::MAX - 1, u32::MAX - 2] {
            adm.cargo_died(pid);
        }
        assert_eq!(adm.counters().2, deaths + 2, "both counted");
        assert!(
            crate::log::suppressed("cargo_death") > before,
            "the second line within the limiter's period is suppressed"
        );
        drop(tickets);
    }

    /// A wait whose descriptor is unusable reports it (the pump then backs off
    /// instead of spinning on poll).
    #[cfg(unix)]
    #[test]
    fn pump_wait_reports_an_unusable_descriptor() {
        let (rx, _tx) = UnixStream::pair().unwrap();
        // Far above any descriptor this process has open: poll answers POLLNVAL for it.
        let bad: RawFd = 1 << 20;
        assert!(wait_readable(Some(bad), rx.as_raw_fd(), None).is_err());
        // A plain timeout is not an error.
        assert!(wait_readable(None, rx.as_raw_fd(), Some(Duration::from_millis(1))).is_ok());
    }

    /// The jobserver admission reports is the one it uses.
    #[cfg(unix)]
    #[test]
    fn admission_reports_the_jobserver_it_uses() {
        let td = tempfile::tempdir().unwrap();
        let js = Arc::new(
            Jobserver::create(td.path(), 2, Duration::from_secs(3600), Duration::ZERO).unwrap(),
        );
        let adm = Admission::new(2, 2, Some(js.clone()));
        assert!(adm.jobserver().is_some_and(|j| Arc::ptr_eq(&j, &js)));
        // Without a way to wake the pump it counts tokens instead, and says so.
        let nopump = Admission::with_nudge(2, 2, Some(js), Err(io::Error::other("no socketpair")));
        assert!(nopump.jobserver().is_none());
        assert!(pool(2, 2).jobserver().is_none());
    }

    /// A daemon started on a full disk can't make its FIFO and
    /// counts tokens. A jobserver made later is adopted, only while
    /// no slot is held (counted tokens and the FIFO's never mix), and then hands out tokens.
    #[cfg(unix)]
    #[test]
    fn jobserver_adopted_later_only_while_idle() {
        let td = tempfile::tempdir().unwrap();
        let adm = pool(3, 3);
        assert!(adm.could_adopt());
        let make = |tokens: usize| {
            Jobserver::start(td.path(), tokens, Duration::from_secs(3600), Duration::ZERO)
        };
        // Still none can be made: counted, and said why.
        assert_eq!(
            adm.adopt_jobserver(|_| Err("No space left on device".into())),
            Adopt::Failed("No space left on device".into())
        );
        assert!(adm.jobserver().is_none());
        // A slot held by count: not now, and nothing made.
        let counted = adm.try_acquire(Kind::Local).unwrap();
        assert_eq!(counted.jobserver_auth(), None);
        assert_eq!(
            adm.adopt_jobserver(|_| panic!("made while busy")),
            Adopt::NotNow
        );
        drop(counted);
        assert_eq!(adm.adopt_jobserver(make), Adopt::Adopted);
        let js = adm.jobserver().expect("adopted");
        assert_eq!(js.tokens(), 3, "the pool's size");
        assert!(!adm.could_adopt());
        let a = adm.try_acquire(Kind::Local).unwrap();
        assert_eq!(
            a.jobserver_auth(),
            Some(format!("fifo:{}", js.path().display()))
        );
        assert_eq!(adm.tokens_available(), Some(2));
        drop(a);
        assert_eq!(adm.tokens_available(), Some(3));
        // Once: a second one is never taken.
        assert_eq!(adm.adopt_jobserver(|_| panic!("made twice")), Adopt::NotNow);
        // Without a pump, never.
        let nopump = Admission::with_nudge(2, 2, None, Err(io::Error::other("no socketpair")));
        assert!(!nopump.could_adopt());
        assert_eq!(nopump.adopt_jobserver(|_| panic!("no pump")), Adopt::NotNow);
    }

    /// `cargo_deaths` counts only cargos that die with work here (queued, or
    /// admitted and not done). One that exits while its last handler is only storing outputs
    /// (its rustc exited) is a normal end. Nothing is signalled either way for an exited rustc.
    #[cfg(unix)]
    #[test]
    fn normal_cargo_exit_not_counted() {
        let adm = pool(2, 2);
        let mut cargo = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let cpid = cargo.id();
        let guard = adm.cargo(cpid);
        let b = BuildId {
            cargo_pid: cpid,
            target_dir: PathBuf::from("/t/n"),
        };
        let slot = adm.ticket_for(Kind::Local, b, GIB).wait(&|| false).unwrap();
        assert!(slot.bind_rustc(std::process::id() as crate::sys::Pid, GIB));
        slot.rustc_exited();
        cargo.kill().unwrap();
        cargo.wait().unwrap();
        let since = Instant::now();
        while !guard.dead() {
            assert!(since.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(adm.counters().2, 0, "a normal end");
        drop((slot, guard));
    }
}
