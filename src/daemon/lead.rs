//! A request that leads its flight: it compiles here (the wrapper runs rustc) or on a peer,
//! and the daemon stores the result for everyone.
//!
//! [`Handler::coordinate`] first makes single-flight span the machines:
//! the unit's owner decides who compiles it, and a peer's stored result is taken
//! instead of compiling. Then [`Handler::place`] decides where; [`Handler::lead_local`] and
//! [`Handler::lead_remote`] run the compile, each holding the flight's lease.

use crate::daemon::conn::Kept;
use crate::daemon::flight::{Flight, FlightLease, LeaderView, Outcome, Role};
use crate::daemon::handle::Handler;
use crate::daemon::hooks::HookPoint;
use crate::daemon::ingest::{self, FileStamp, Ran, Stamp, Unit, ingest, read_manifest};
use crate::daemon::memory::UnitClass;
use crate::daemon::procwatch::{Liveness, WatchId};
use crate::daemon::slots::{
    self, BuildId, Gone, Kind, SlotGuard, Ticket, Use, WaitOn, Waker, memory_state,
};
use crate::daemon::speculate::Candidate;
use crate::daemon::state::State;
use crate::daemon::stats::FallbackReason;
use crate::daemon::tune::Estimate;
use crate::key;
use crate::notice::WaitState;
use crate::protocol::{ClientMsg, ServerMsg, is_artifact_line};
use crate::remote::job_client::{self, RemoteResult, RemoteSink};
use crate::remote::linkid::LinkIdentity;
use crate::remote::peers::{
    self, Cross, Finish, Moves, Owner, PeerEvent, PeerHandle, Reservation, ToolchainState, Want,
    Wants, Watch,
};
use crate::remote::proto::{JoinRole, PeerMsg, PeerReply, Refusal, RemoteOutput};
use crate::remote::transport::ConnectError;
use crate::remote::uplink::{SMALL, Sending, Worth};
use crate::store::{PendingGuard, Store};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// rustc's exit code for compile errors: the only failure followers may share. Anything else
/// (signals reported as 128+n, ICEs) says nothing about their compile.
const COMPILE_ERROR: i32 = 1;

mod wait;

/// A remote compile whose session broke is given up once it runs this much (or half the
/// unit's time here, if more) past its estimate there.
const GIVE_UP_MIN: Duration = Duration::from_secs(2);

/// A leader's rustc under [`Liveness`]: watched until its `Exit`, or until the
/// handler ends. Once it exits, its `Exit` is due within `stopped_for`, or the leader is
/// demoted.
struct LeaderWatch<'a> {
    liveness: &'a Liveness,
    id: WatchId,
}

impl Drop for LeaderWatch<'_> {
    fn drop(&mut self) {
        self.liveness.cancel(self.id);
    }
}

/// What a follower re-elected leader brings from its wait; the default for a
/// request that leads from the start.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Succession {
    /// The time its request was queued already: by the leaders it followed while they
    /// queued for a slot (following a leader that compiles costs nothing).
    /// `queue_timeout` bounds its total queued time, not each re-election's.
    pub queued: Duration,
    /// Its wrapper relayed output of an earlier flight (a committed follower's rmeta line): it
    /// compiles here, under `RunLocal`, never on a peer, whose relayed output would repeat
    /// that line.
    pub relayed: bool,
}

/// Where a leader compiles.
#[derive(Debug)]
pub enum Placement {
    /// Here, under this slot.
    Local(SlotGuard),
    /// On this peer, one of whose serve slots is reserved, with what it must have there.
    Remote(PeerHandle, Reservation, Want),
    /// On this peer speculatively ([`crate::daemon::speculate`]), keeping this place in the
    /// local queue.
    Speculative(PeerHandle, Reservation, Want, Ticket),
    /// Nowhere: the wrapper went away, its cargo died, or the daemon drains (the wrapper was
    /// told).
    Gone,
    /// Not yet: the placement rules changed while it waited; placed again under the new ones.
    Again,
}

/// Where a unit may go among the peers ([`Handler::route`]): what each must have, and the link
/// identity a linking unit needs (`None` for one that doesn't link).
#[derive(Debug)]
struct Route {
    wants: Wants,
    link: Option<LinkIdentity>,
}

/// Classes kept in [`CompileTimes`] at most (beyond, the least recently recorded goes).
const COMPILE_TIMES_CAP: usize = 10_000;

/// How often what a peer lacked of a class that was too much to send halves.
const HEAVY_HALF_LIFE: Duration = Duration::from_secs(120);

/// The file [`CompileTimes`] is saved in, in the state dir (written aside as
/// `.compile-times.<pid>.tmp`).
pub const COMPILE_TIMES_FILE: &str = "compile-times";
const COMPILE_TIMES_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 10,
    format: 1,
    max_age: Duration::from_secs(365 * 86_400),
};

/// Recent compile times here per unit class, and the bytes its remote jobs moved (moving
/// averages, a quarter weight for the newest): the history the planner predicts a unit's
/// compile and transfer by. Opened from a file, it is saved there with the counters.
#[derive(Debug, Default)]
pub struct CompileTimes {
    path: Option<std::path::PathBuf>,
    inner: Mutex<HashMap<UnitClass, ClassCost>>,
    dirty: AtomicBool,
    /// Counts records: orders the classes by recency.
    seq: std::sync::atomic::AtomicU64,
    /// What a peer lacked of the units given back as too much to send, and when.
    heavy: Mutex<HashMap<UnitClass, (u64, Instant)>>,
    /// [`CompileTimes::average`] as last worked out, and when.
    average: Mutex<Option<(Duration, Instant)>>,
}

/// How long [`CompileTimes::average`] is kept: every waiting unit asks for it at each look for
/// a peer.
const AVERAGE_KEPT: Duration = Duration::from_secs(1);

/// One class's [`CompileTimes`].
#[derive(Debug, Default, Clone, Copy)]
struct ClassCost {
    /// When it was last recorded (a [`CompileTimes::seq`] value).
    used: u64,
    time: Option<Duration>,
    /// `time` is no compile here: a peer's, at its speed.
    from_peer: bool,
    bytes: Option<u64>,
    /// Its compile plus the longest chain of compiles built from it, in its last build.
    tail: Option<Duration>,
    /// The bytes of its remote jobs' outputs, brought back here.
    out: Option<u64>,
}

/// A class's [`ClassCost`] as saved: microseconds, bytes, microseconds, output bytes.
type SavedCost = (
    UnitClass,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
);

impl CompileTimes {
    /// The history saved at `path` (the least recently recorded class first); empty if there
    /// is none or it can't be read.
    pub fn open(path: &std::path::Path) -> CompileTimes {
        use crate::daemon::keep::load;
        // A file of an earlier version doesn't say which times are peers'.
        let (saved, from_peer) = load::<(Vec<SavedCost>, HashSet<u32>)>(path, COMPILE_TIMES_KIND)
            .or_else(|| Some((load(path, COMPILE_TIMES_KIND)?, HashSet::new())))
            .unwrap_or_default();
        let inner = (0u32..)
            .zip(saved)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(COMPILE_TIMES_CAP)
            .enumerate()
            .map(|(i, (at, (c, time, bytes, tail, out)))| {
                let time = time.map(Duration::from_micros);
                let tail = tail.map(Duration::from_micros);
                let cost = ClassCost {
                    used: u64::MAX / 2 - i as u64,
                    time,
                    from_peer: from_peer.contains(&at),
                    bytes,
                    tail,
                    out,
                };
                (c, cost)
            })
            .collect::<HashMap<_, _>>();
        CompileTimes {
            path: Some(path.to_path_buf()),
            inner: Mutex::new(inner),
            dirty: AtomicBool::new(false),
            seq: std::sync::atomic::AtomicU64::new(u64::MAX / 2 + 1),
            heavy: Mutex::default(),
            average: Mutex::default(),
        }
    }

    /// Save to the file it was opened from (written aside, renamed into place) if anything
    /// changed. Best effort.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let g = self.lock();
        let mut by_use: Vec<(&UnitClass, &ClassCost)> = g.iter().collect();
        by_use.sort_by_key(|(_, e)| e.used);
        // Behind the rest, where an earlier version reads past them.
        let from_peer: HashSet<u32> = (0u32..)
            .zip(&by_use)
            .filter(|(_, (_, e))| e.from_peer)
            .map(|(at, _)| at)
            .collect();
        let v: Vec<SavedCost> = by_use
            .into_iter()
            .map(|(c, e)| {
                let micros = |d: Option<Duration>| d.map(|d| d.as_micros() as u64);
                (c.clone(), micros(e.time), e.bytes, micros(e.tail), e.out)
            })
            .collect();
        drop(g);
        static WRITING: Mutex<()> = Mutex::new(());
        let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
        if crate::daemon::keep::save(path, COMPILE_TIMES_KIND, &(v, from_peer)).is_err() {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<UnitClass, ClassCost>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn entry(&self, c: &UnitClass, f: impl FnOnce(&mut ClassCost)) {
        let mut g = self.lock();
        if g.len() >= COMPILE_TIMES_CAP && !g.contains_key(c) {
            let oldest = (g.iter())
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                g.remove(&k);
            }
        }
        let e = g.entry(c.clone()).or_default();
        e.used = self.seq.fetch_add(1, Ordering::Relaxed);
        f(e);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// A compile of class `c` here took `d`.
    pub fn record(&self, c: &UnitClass, d: Duration) {
        self.entry(c, |e| {
            let old = e.time.filter(|_| !e.from_peer);
            e.time = Some(old.map_or(d, |old| (old * 3 + d) / 4));
            e.from_peer = false;
        });
    }

    /// A compile of class `c` on a peer would have taken `d` here, by the peer's speed: what
    /// the class is expected to take until it compiles here.
    pub fn record_from_peer(&self, c: &UnitClass, d: Duration) {
        if self.measured(c).is_some() {
            return;
        }
        self.entry(c, |e| {
            e.time = Some(e.time.map_or(d, |old| (old * 3 + d) / 4));
            e.from_peer = true;
        });
    }

    /// How long compiles of class `c` took here, if any did: what a peer's speed is measured
    /// against. (One worked out from a peer's speed would only confirm that speed.)
    pub fn measured(&self, c: &UnitClass) -> Option<Duration> {
        let g = self.lock();
        g.get(c).filter(|e| !e.from_peer).and_then(|e| e.time)
    }

    /// A remote job of class `c` moved `b` bytes, both ways. What it sent is mostly what the
    /// peer lacked just then, so the newest weighs half.
    pub fn record_bytes(&self, c: &UnitClass, b: u64) {
        self.entry(c, |e| {
            e.bytes = Some(e.bytes.map_or(b, |old| old / 2 + b / 2))
        });
        self.heavy().remove(c);
    }

    fn heavy(&self) -> std::sync::MutexGuard<'_, HashMap<UnitClass, (u64, Instant)>> {
        self.heavy.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A peer lacked `b` bytes of a unit of class `c`, which wasn't worth sending: what the class
    /// is expected to send for a while ([`HEAVY_HALF_LIFE`]), as other jobs and pushes bring
    /// the peer those inputs.
    pub fn too_heavy(&self, c: &UnitClass, b: u64) {
        let mut g = self.heavy();
        if g.len() >= COMPILE_TIMES_CAP {
            g.clear();
        }
        g.insert(c.clone(), (b, Instant::now()));
    }

    /// The bytes a remote job of class `c` is expected to move, if one was seen.
    pub fn moves(&self, c: &UnitClass) -> Option<Moves> {
        let heavy = self.heavy().get(c).copied().map(|(b, at)| {
            let age = at.elapsed().as_secs_f64() / HEAVY_HALF_LIFE.as_secs_f64();
            (b as f64 * 0.5f64.powf(age)) as u64
        });
        let down = self.out_bytes(c);
        let up = (self.bytes(c)).map(|b| b.saturating_sub(down.unwrap_or(0)));
        if heavy.is_none() && up.is_none() {
            return None;
        }
        Some(Moves {
            up: up.unwrap_or(0).max(heavy.unwrap_or(0)),
            down: down.unwrap_or(0),
        })
    }

    /// What a compile here takes on average over the classes seen, 3 s before any: how fast
    /// slots come free goes by it. At most [`AVERAGE_KEPT`] old.
    pub fn average(&self) -> Duration {
        let mut kept = self.average.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((d, at)) = *kept
            && at.elapsed() < AVERAGE_KEPT
        {
            return d;
        }
        let (n, sum) = (self.lock().values())
            .filter_map(|e| e.time)
            .fold((0u32, Duration::ZERO), |(n, sum), d| (n + 1, sum + d));
        let d = sum.checked_div(n).unwrap_or(Duration::from_secs(3));
        *kept = Some((d, Instant::now()));
        d
    }

    /// What a compile here takes mostly: the median over the classes seen, 3 s before any.
    pub fn typical(&self) -> Duration {
        let mut all: Vec<Duration> = self.lock().values().filter_map(|e| e.time).collect();
        let mid = all.len() / 2;
        if all.is_empty() {
            return Duration::from_secs(3);
        }
        *all.select_nth_unstable(mid).1
    }

    /// How long a compile of class `c` is expected to take here, if one was seen.
    pub fn expected(&self, c: &UnitClass) -> Option<Duration> {
        self.lock().get(c).and_then(|e| e.time)
    }

    /// A build ended with class `c`'s tail at `d` (the average with the one before).
    pub fn record_tail(&self, c: &UnitClass, d: Duration) {
        self.entry(c, |e| e.tail = Some(e.tail.map_or(d, |old| (old + d) / 2)));
    }

    /// Class `c`'s compile plus the longest chain of compiles built from it, as builds that
    /// had it ended.
    pub fn tail(&self, c: &UnitClass) -> Option<Duration> {
        self.lock().get(c).and_then(|e| e.tail)
    }

    /// How many bytes a remote job of class `c` is expected to move, if one was seen.
    pub fn bytes(&self, c: &UnitClass) -> Option<u64> {
        self.lock().get(c).and_then(|e| e.bytes)
    }

    /// A remote job of class `c` brought `b` bytes of outputs back.
    pub fn record_out_bytes(&self, c: &UnitClass, b: u64) {
        self.entry(c, |e| e.out = Some(e.out.map_or(b, |old| old / 2 + b / 2)));
    }

    /// How many bytes of outputs a remote job of class `c` is expected to bring back: as seen,
    /// else half of what its jobs move both ways.
    pub fn out_bytes(&self, c: &UnitClass) -> Option<u64> {
        let g = self.lock();
        let e = g.get(c)?;
        e.out.or(e.bytes.map(|b| b / 2))
    }
}

/// Classes kept in [`ClassNotes`] at most, of each kind (beyond, that kind starts over).
const CLASS_NOTES_CAP: usize = 10_000;

/// The file [`ClassNotes`] is saved in, in the state dir (written aside as
/// `.class-notes.<pid>.tmp`).
pub const CLASS_NOTES_FILE: &str = "class-notes";
const CLASS_NOTES_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 11,
    format: 7,
    max_age: Duration::from_secs(365 * 86_400),
};

/// The format before, of the same shape. Its classes that no peer compiles with this machine's
/// own paths ([`ClassNotes::own_env_failed`]) include those that failed for want of a file.
const CLASS_NOTES_BEFORE: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    format: 6,
    ..CLASS_NOTES_KIND
};

/// How long a class whose output on a peer named the peer's own paths stays here, and a
/// pre-key or a class kept here by any other note.
pub const SCRATCH_BOUND_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

/// What the planner learned per unit class besides compile times: what a compile of the
/// class read besides its package dir (the files outside `CARGO_MANIFEST_DIR` and the names of
/// the variables of its newest stored compile's manifest: a hint, when a compile has no
/// manifest of its own), the classes whose compile failed on a peer without its own manifest
/// and then succeeded here (with the class's hint that attempt had, and when), and the classes whose output
/// on a peer named the peer's own paths (an `env!("CARGO_MANIFEST_DIR")` kept as a string, say),
/// with when; those whose newest compile here named its own roots, with when; the pre-keys whose compile on a peer
/// failed its checks, or whose output here named its roots, with when; and the classes whose
/// link failed on a peer and then succeeded here, with when. Opened from a file, it is saved
/// there with the counters.
#[derive(Debug, Default)]
pub struct ClassNotes {
    path: Option<PathBuf>,
    inner: Mutex<ClassNotesInner>,
    dirty: AtomicBool,
}

#[derive(Debug, Default)]
struct ClassNotesInner {
    manifests: HashMap<UnitClass, crate::depinfo::DepInfo>,
    /// With how often it failed so.
    unshipped: HashMap<UnitClass, (Option<crate::Digest>, SystemTime, u32)>,
    scratch_bound: HashMap<UnitClass, SystemTime>,
    /// Classes whose newest compile here named its own roots in an output, with when.
    bound_here: HashMap<UnitClass, SystemTime>,
    local_prekeys: HashMap<crate::Digest, SystemTime>,
    /// Classes whose link failed on a peer, by its node id.
    link_failed: HashMap<(UnitClass, crate::remote::proto::NodeId), SystemTime>,
    /// Pre-keys whose output here named its own roots, with when.
    bound_prekeys: HashMap<crate::Digest, SystemTime>,
    /// Classes a peer could not compile with this machine's own paths in their variables
    /// ([`job_client::own_env`]), with when. Of a build script, its pre-key alone.
    own_env_failed: HashMap<(UnitClass, Option<crate::Digest>), SystemTime>,
    /// Those that failed so once, for a reason that may be another one (not saved).
    own_env_doubted: HashSet<(UnitClass, Option<crate::Digest>)>,
    /// Jobs whose errors on a peer were taken as the result (not saved).
    errors_taken: HashSet<crate::Digest>,
}

/// [`ClassNotes`] as saved: the hints, the classes that failed unshipped, the scratch-bound
/// classes, the pre-keys kept here, the classes whose link failed on a peer and the pre-keys
/// whose output named its roots, each with when (seconds since the epoch).
type SavedNotes = (
    Vec<(UnitClass, crate::depinfo::DepInfo)>,
    Vec<(UnitClass, Option<crate::Digest>, u64, u32)>,
    Vec<(UnitClass, u64)>,
    Vec<(crate::Digest, u64)>,
    Vec<((UnitClass, crate::remote::proto::NodeId), u64)>,
    Vec<(crate::Digest, u64)>,
);

/// What [`ClassNotes`] saves beside [`SavedNotes`]: the classes bound here, and those no peer
/// compiles with this machine's own paths in their variables, with when.
type SavedBound = (
    Vec<(UnitClass, u64)>,
    Vec<((UnitClass, Option<crate::Digest>), u64)>,
);

/// Whether class `c` names the compiles of one package's crate: not a build script's
/// (`build_script_build`, the class of every package's build script).
fn one_package(c: &UnitClass) -> bool {
    !c.krate.starts_with("build_script_")
}

/// Whether a note made at `t` still holds at `now`: less than [`SCRATCH_BOUND_FOR`] before.
fn recent(t: SystemTime, now: SystemTime) -> bool {
    now.duration_since(t)
        .map_or(true, |age| age < SCRATCH_BOUND_FOR)
}

/// How long a class that failed on a peer and compiled here, `times` so far, stays here: ten
/// minutes, each time six times as long, at most [`SCRATCH_BOUND_FOR`]. What failed may have been
/// that peer's, or that hour's.
fn stays_for(times: u32) -> Duration {
    let longer = 6u32.saturating_pow(times.saturating_sub(1));
    (Duration::from_secs(600).saturating_mul(longer)).min(SCRATCH_BOUND_FOR)
}

/// Whether a class that failed so, the last of `times` at `t`, stays here at `now`.
fn still_stays(t: SystemTime, times: u32, now: SystemTime) -> bool {
    now.duration_since(t)
        .map_or(true, |age| age < stays_for(times))
}

/// Insert into `map` (keyed by anything), which starts over once it holds
/// [`CLASS_NOTES_CAP`] other keys.
fn note_key<K: std::hash::Hash + Eq + Clone, V>(map: &mut HashMap<K, V>, k: &K, v: V) {
    if map.len() >= CLASS_NOTES_CAP && !map.contains_key(k) {
        map.clear();
    }
    map.insert(k.clone(), v);
}

/// Insert into `map`, which starts over once it holds [`CLASS_NOTES_CAP`] other classes.
fn note<V>(map: &mut HashMap<UnitClass, V>, c: &UnitClass, v: V) {
    note_key(map, c, v);
}

impl ClassNotes {
    /// The notes saved at `path`; empty if there are none or they can't be read.
    pub fn open(path: &Path) -> ClassNotes {
        let before = || {
            let (notes, (here, _)): (SavedNotes, SavedBound) =
                crate::daemon::keep::load(path, CLASS_NOTES_BEFORE)?;
            Some((notes, (here, Vec::new())))
        };
        let saved: (SavedNotes, SavedBound) = crate::daemon::keep::load(path, CLASS_NOTES_KIND)
            .or_else(before)
            .unwrap_or_default();
        let ((manifests, unshipped, bound, prekeys, link_failed, bound_prekeys), saved) = saved;
        let (here, own_env_failed) = saved;
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let inner = ClassNotesInner {
            manifests: manifests.into_iter().take(CLASS_NOTES_CAP).collect(),
            unshipped: (unshipped.into_iter().take(CLASS_NOTES_CAP))
                .map(|(c, h, s, n)| (c, (h, at(s), n)))
                .collect(),
            scratch_bound: (bound.into_iter().take(CLASS_NOTES_CAP))
                .map(|(c, s)| (c, at(s)))
                .collect(),
            bound_here: (here.into_iter().take(CLASS_NOTES_CAP))
                .map(|(c, s)| (c, at(s)))
                .collect(),
            local_prekeys: (prekeys.into_iter().take(CLASS_NOTES_CAP))
                .map(|(k, s)| (k, at(s)))
                .collect(),
            link_failed: (link_failed.into_iter().take(CLASS_NOTES_CAP))
                .map(|(c, s)| (c, at(s)))
                .collect(),
            bound_prekeys: (bound_prekeys.into_iter().take(CLASS_NOTES_CAP))
                .map(|(k, s)| (k, at(s)))
                .collect(),
            own_env_failed: (own_env_failed.into_iter().take(CLASS_NOTES_CAP))
                .map(|(c, s)| (c, at(s)))
                .collect(),
            own_env_doubted: Default::default(),
            errors_taken: Default::default(),
        };
        ClassNotes {
            path: Some(path.to_path_buf()),
            inner: Mutex::new(inner),
            dirty: AtomicBool::new(false),
        }
    }

    /// Save to the file it was opened from (written aside, renamed into place) if anything
    /// changed. Best effort.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let saved: (SavedNotes, SavedBound) = {
            let g = self.lock();
            let secs = |t: &SystemTime| {
                t.duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs())
            };
            let bound = (
                (g.bound_here.iter())
                    .map(|(c, t)| (c.clone(), secs(t)))
                    .collect(),
                (g.own_env_failed.iter())
                    .map(|(c, t)| (c.clone(), secs(t)))
                    .collect(),
            );
            let notes = (
                g.manifests
                    .iter()
                    .map(|(c, m)| (c.clone(), m.clone()))
                    .collect(),
                (g.unshipped.iter())
                    .map(|(c, (h, t, n))| (c.clone(), *h, secs(t), *n))
                    .collect(),
                (g.scratch_bound.iter())
                    .map(|(c, t)| (c.clone(), secs(t)))
                    .collect(),
                (g.local_prekeys.iter())
                    .map(|(k, t)| (*k, secs(t)))
                    .collect(),
                (g.link_failed.iter())
                    .map(|(c, t)| (c.clone(), secs(t)))
                    .collect(),
                (g.bound_prekeys.iter())
                    .map(|(k, t)| (*k, secs(t)))
                    .collect(),
            );
            (notes, bound)
        };
        static WRITING: Mutex<()> = Mutex::new(());
        let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
        if crate::daemon::keep::save(path, CLASS_NOTES_KIND, &saved).is_err() {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ClassNotesInner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn changed(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// A compile of class `c` was stored, with `hint` ([`hint_of`] its manifest).
    pub fn record_hint(&self, c: &UnitClass, hint: crate::depinfo::DepInfo) {
        let mut g = self.lock();
        if g.manifests.get(c) != Some(&hint) {
            note(&mut g.manifests, c, hint);
            self.changed();
        }
    }

    /// The hint of class `c` ([`ClassNotes::record_hint`]), if a compile of it was stored.
    pub fn hint(&self, c: &UnitClass) -> Option<crate::depinfo::DepInfo> {
        self.lock().manifests.get(c).cloned()
    }

    /// A compile of class `c` failed on a peer without its own manifest, with the class's hint
    /// `had` ([`hint_mark`]; `None`: it had none yet), then succeeded here at `now`. Not noted
    /// for a class of build scripts ([`one_package`]).
    pub fn failed_unshipped_here(
        &self,
        c: &UnitClass,
        had: Option<crate::Digest>,
        now: SystemTime,
    ) {
        if !one_package(c) {
            return;
        }
        let mut g = self.lock();
        let before = g.unshipped.get(c).filter(|&&(_, t, _)| recent(t, now));
        let times = before.map_or(0, |&(_, _, n)| n).saturating_add(1);
        note(&mut g.unshipped, c, (had, now, times));
        drop(g);
        self.changed();
    }

    /// Whether class `c` failed so ([`ClassNotes::failed_unshipped_here`]) less than
    /// [`stays_for`] before `now`.
    pub fn failed_unshipped(&self, c: &UnitClass, now: SystemTime) -> bool {
        let g = self.lock();
        one_package(c) && (g.unshipped.get(c)).is_some_and(|&(_, t, n)| still_stays(t, n, now))
    }

    /// Whether a compile of class `c` stays here at `now`: its class failed so, and nothing new
    /// would ship now (`has_manifest`: one for its own pre-key; else another hint of the class
    /// than the failed attempt's, as the compile here leaves when it read something that lacked).
    pub fn keep_local(&self, c: &UnitClass, has_manifest: bool, now: SystemTime) -> bool {
        let g = self.lock();
        !has_manifest
            && g.unshipped.get(c).is_some_and(|&(had, t, n)| {
                still_stays(t, n, now) && had == g.manifests.get(c).map(hint_mark)
            })
    }

    /// A compile of class `c` on a peer wrote the peer's own paths into its output at `now`.
    /// Not noted for a class of build scripts ([`one_package`]): its pre-key alone stays here.
    pub fn named_scratch(&self, c: &UnitClass, now: SystemTime) {
        if !one_package(c) {
            return;
        }
        note(&mut self.lock().scratch_bound, c, now);
        self.changed();
    }

    /// Whether class `c` stays here at `now`: its output on a peer named the peer's own paths
    /// less than [`SCRATCH_BOUND_FOR`] before. Never for a class of build scripts.
    pub fn scratch_bound(&self, c: &UnitClass, now: SystemTime) -> bool {
        one_package(c) && (self.lock().scratch_bound.get(c)).is_some_and(|&t| recent(t, now))
    }

    /// A compile of class `c` here ended at `now`, naming its own roots in an output or not
    /// (`bound`): a peer's would name its scratch dir there. Its newest compile says, as one
    /// flag or line can bind it. Not noted for a class of build scripts ([`one_package`]).
    pub fn compiled_here(&self, c: &UnitClass, bound: bool, now: SystemTime) {
        let mut g = self.lock();
        if bound && one_package(c) {
            note(&mut g.bound_here, c, now);
        } else if g.bound_here.remove(c).is_none() {
            return;
        }
        drop(g);
        self.changed();
    }

    /// Whether class `c` stays here at `now`: its newest compile here named its own roots
    /// ([`ClassNotes::compiled_here`]) less than [`SCRATCH_BOUND_FOR`] before.
    pub fn bound_here(&self, c: &UnitClass, now: SystemTime) -> bool {
        (self.lock().bound_here.get(c)).is_some_and(|&t| recent(t, now))
    }

    /// A compile of pre-key `k` is kept here from `now`: on a peer it failed the checks of its
    /// result (an output named the peer's paths, it read otherwise than here), or here it
    /// wrote its own roots into an output, which a peer's would name as its scratch dir.
    pub fn keep_prekey(&self, k: &crate::Digest, now: SystemTime) {
        note_key(&mut self.lock().local_prekeys, k, now);
        self.changed();
    }

    /// A peer could not compile class `c`, pre-key `k`, with this machine's own paths in its
    /// variables at `now`: it gets it without them, and where its output names them, not at all.
    pub fn own_env_failed(&self, c: &UnitClass, k: &crate::Digest, now: SystemTime) {
        let of = (c.clone(), (!one_package(c)).then_some(*k));
        note_key(&mut self.lock().own_env_failed, &of, now);
        self.changed();
    }

    /// [`ClassNotes::own_env_failed`] of a program, whose macros and includes see the peer's own
    /// paths, once that is so twice in a row: a source edited between the compile there and the
    /// one here fails there too, whatever its variables say.
    pub fn own_env_doubted(&self, c: &UnitClass, k: &crate::Digest, now: SystemTime) {
        let of = (c.clone(), (!one_package(c)).then_some(*k));
        if !self.lock().own_env_doubted.insert(of) {
            self.own_env_failed(c, k, now);
        }
    }

    /// A peer compiled class `c`, pre-key `k`, with this machine's own paths in its variables.
    pub fn own_env_fine(&self, c: &UnitClass, k: &crate::Digest) {
        let of = (c.clone(), (!one_package(c)).then_some(*k));
        self.lock().own_env_doubted.remove(&of);
    }

    /// Whether no peer failed at `now` to compile class `c`, pre-key `k`, with this machine's own
    /// paths in its variables ([`ClassNotes::own_env_failed`]).
    pub fn takes_own_env(&self, c: &UnitClass, k: &crate::Digest, now: SystemTime) -> bool {
        let of = (c.clone(), (!one_package(c)).then_some(*k));
        !(self.lock().own_env_failed.get(&of)).is_some_and(|&t| recent(t, now))
    }

    /// Whether class `c`, pre-key `k`, is known at `now` to name its roots in an output, here or
    /// on a peer, and no peer failed to compile it with this machine's own paths in its
    /// variables: a peer gets it so.
    pub fn wants_own_env(&self, c: &UnitClass, k: &crate::Digest, now: SystemTime) -> bool {
        let bound = self.scratch_bound(c, now) || self.bound_here(c, now);
        (bound || self.bound_to_roots(k, now)) && self.takes_own_env(c, k, now)
    }

    /// A linking compile of class `c` failed to link on a peer at `now`, then succeeded here:
    /// its link needs what only this machine has. Not noted for a class of build scripts
    /// ([`one_package`]).
    pub fn link_failed_there(
        &self,
        c: &UnitClass,
        peer: crate::remote::proto::NodeId,
        now: SystemTime,
    ) {
        if !one_package(c) {
            return;
        }
        note_key(&mut self.lock().link_failed, &(c.clone(), peer), now);
        self.changed();
    }

    /// Whether class `c`'s linking compiles keep off peer `peer` at `now`
    /// ([`ClassNotes::link_failed_there`] less than [`SCRATCH_BOUND_FOR`] before). Another peer
    /// may have what that one lacks.
    pub fn link_failed_on(
        &self,
        c: &UnitClass,
        peer: crate::remote::proto::NodeId,
        now: SystemTime,
    ) -> bool {
        let of = (c.clone(), peer);
        one_package(c) && (self.lock().link_failed.get(&of)).is_some_and(|&t| recent(t, now))
    }

    /// Whether job `j`'s errors on a peer are taken as the result: the first time it fails so
    /// in this daemon's life, and never again.
    pub fn first_error(&self, j: &crate::Digest) -> bool {
        let mut g = self.lock();
        if g.errors_taken.len() >= CLASS_NOTES_CAP {
            g.errors_taken.clear();
        }
        g.errors_taken.insert(*j)
    }

    /// Whether a compile of pre-key `k` stays here at `now` ([`ClassNotes::keep_prekey`] less
    /// than [`SCRATCH_BOUND_FOR`] before).
    pub fn prekey_kept(&self, k: &crate::Digest, now: SystemTime) -> bool {
        (self.lock().local_prekeys.get(k)).is_some_and(|&t| recent(t, now))
    }

    /// A compile of pre-key `k` wrote its own roots (its target dir or checkout) into an
    /// output at `now`: no other roots can take that output.
    pub fn roots_bound(&self, k: &crate::Digest, now: SystemTime) {
        let mut g = self.lock();
        let fresh = (g.bound_prekeys.get(k)).is_none_or(|&t| !recent(t, now));
        note_key(&mut g.bound_prekeys, k, now);
        drop(g);
        if fresh {
            self.changed();
        }
    }

    /// Whether pre-key `k`'s output names its roots at `now` ([`ClassNotes::roots_bound`] less
    /// than [`SCRATCH_BOUND_FOR`] before): requests of other roots compile it each on their
    /// own, never following one another.
    pub fn bound_to_roots(&self, k: &crate::Digest, now: SystemTime) -> bool {
        (self.lock().bound_prekeys.get(k)).is_some_and(|&t| recent(t, now))
    }
}

/// The flight key of a request whose pre-key's output names its roots: `key` with the
/// request's target dir and checkout, so requests of the same roots share one compile and
/// requests of other roots each run their own at once.
fn per_roots(key: &crate::Digest, roots: &crate::key::Roots) -> crate::Digest {
    let mut h = blake3::Hasher::new();
    h.update(b"mmrc flight per roots\0");
    h.update(key);
    for root in [&roots.target, &roots.src] {
        let b = root
            .as_deref()
            .map_or(&[][..], |p| p.as_os_str().as_encoded_bytes());
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    }
    *h.finalize().as_bytes()
}

/// The hint a compile of `unit` stored with `manifest` (normalized) leaves its class: the
/// manifest's files outside the unit's `CARGO_MANIFEST_DIR` (all of them without one), where
/// their `..` lead, and the names of its variables (values are not kept).
pub fn hint_of(manifest: &crate::depinfo::DepInfo, unit: &Unit) -> crate::depinfo::DepInfo {
    // Also as the manifest names it: under the real `CARGO_HOME` for an overlay's package.
    let package: Vec<PathBuf> = crate::envutil::lookup(&unit.env, "CARGO_MANIFEST_DIR")
        .and_then(|d| crate::remote::job_server::collapse(Path::new(d)))
        .into_iter()
        .flat_map(|d| {
            let real = (unit.roots.cargo_home.as_ref())
                .and_then(|(effective, real)| Some(real.join(d.strip_prefix(effective).ok()?)));
            std::iter::once(d).chain(real)
        })
        .collect();
    let outside = |f: &PathBuf| match f.to_str().and_then(|f| unit.roots.resolve(f)) {
        Some(p) if !package.is_empty() => {
            let p = crate::remote::job_server::collapse(&p).unwrap_or(p);
            !package.iter().any(|dir| p.starts_with(dir))
        }
        _ => true,
    };
    crate::depinfo::DepInfo {
        files: manifest
            .files
            .iter()
            .filter(|f| outside(f))
            .cloned()
            .collect(),
        env: manifest
            .env
            .iter()
            .map(|(k, _)| (k.clone(), None))
            .collect(),
    }
}

/// What tells hint `h` from another: its files and variable names, in any order.
fn hint_mark(h: &crate::depinfo::DepInfo) -> crate::Digest {
    let mut names: Vec<(bool, &[u8])> = (h.files.iter())
        .map(|f| (true, f.as_os_str().as_encoded_bytes()))
        .chain(h.env.iter().map(|(k, _)| (false, k.as_bytes())))
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut d = blake3::Hasher::new();
    for (file, name) in names {
        d.update(&[u8::from(file)]);
        d.update(&(name.len() as u64).to_le_bytes());
        d.update(name);
    }
    *d.finalize().as_bytes()
}

/// What `unit` read when it last compiled in its target dir: its own `.d` there (cargo keeps
/// it beside the outputs), normalized; `None` without one.
fn own_last_read(unit: &Unit) -> Option<crate::depinfo::DepInfo> {
    let abs = ingest::read_abs_manifest(&unit.args).ok()??;
    ingest::normalize_manifest(&abs, &unit.roots)
}

/// Hints `a` and `b` as one: every file and variable name of either, once.
fn merged_hint(
    a: Option<crate::depinfo::DepInfo>,
    b: Option<crate::depinfo::DepInfo>,
) -> Option<crate::depinfo::DepInfo> {
    let (mut a, b) = match (a, b) {
        (Some(a), Some(b)) => (a, b),
        (a, b) => return a.or(b),
    };
    for f in b.files {
        if !a.files.contains(&f) {
            a.files.push(f);
        }
    }
    for (k, v) in b.env {
        if !a.env.iter().any(|(n, _)| *n == k) {
            a.env.push((k, v));
        }
    }
    Some(a)
}

/// A queued leader's alternative to a local slot ([`Handler::slot_or`]).
struct Alternative<'a, T> {
    /// Looks for it: up front, and at each wake of the ticket.
    take: &'a dyn Fn() -> Option<T>,
    /// Set once the unit holds a place in the local queue.
    queued: &'a std::cell::Cell<bool>,
    /// Set once its wait here is past the queue's safety net: then any peer with room takes
    /// it, whatever the estimates.
    overdue: &'a std::cell::Cell<bool>,
    /// Not found: arrange the next wake through `waker`; false if only a local token or a peer
    /// that connects can end the wait.
    rearm: &'a dyn Fn(&Waker) -> bool,
}

/// Whether a unit is worth sending to a peer, and the figures that said so.
struct Weighed {
    send: bool,
    /// On its build's critical path.
    critical: bool,
    text: String,
}

/// `Kept` with `word` and `detail`.
fn kept(word: &'static str, detail: impl Into<String>) -> Kept {
    Kept {
        word,
        detail: detail.into(),
    }
}

/// Why a unit for `target` that no connected peer can take stays: `bound`, what of this host's
/// goes into it.
fn goes_nowhere(target: &str, bound: Option<&job_client::NotEligible>) -> Kept {
    match bound {
        Some(why) => kept(
            "stays here",
            format!("for {target}, no peer may compile {}", why.0),
        ),
        None => kept(
            "no toolchain",
            "no connected peer can have its toolchain and target",
        ),
    }
}

/// `d` in seconds to a tenth (`2.4 s`), `?` if not known.
fn secs(d: Option<Duration>) -> String {
    d.map_or_else(|| "?".into(), |d| format!("{:.1} s", d.as_secs_f64()))
}

/// What [`Handler::slot_or`] got.
enum Taken<T> {
    Slot(SlotGuard),
    /// The alternative, and the unit's place in the local queue if it held one.
    Alt(T, Option<Ticket>),
    /// The wrapper or its cargo went away, or the daemon drains (the wrapper was told).
    Gone,
}

/// `names` quoted and comma-separated: `"a", "b"`.
fn quoted(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("{n:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A unit that can't start here now goes to a peer only if it is expected to finish there
/// before it would here plus its slack (one on its build's critical path too: its slack is
/// small, so it goes only where it finishes sooner): its wait for a local token plus its compile here plus how much later it could finish
/// without its build ending later, against its time there (`there`: the peer's overhead for
/// the bytes it moves plus its compile at the peer's speed, [`PeerHandle::finish`]). Without
/// an expected compile or a measured peer it may go.
fn worth_sending(
    expected: Option<Duration>,
    wait: Option<Duration>,
    slack: Option<Duration>,
    there: Option<Duration>,
) -> bool {
    match (expected, there) {
        (Some(e), Some(t)) => e + wait.unwrap_or_default() + slack.unwrap_or_default() > t,
        _ => true,
    }
}

/// Whether a unit on its build's critical path (`critical`) stays here whatever a peer
/// offers: only while it can start here now (`starts_now`); one that would wait is compared
/// like any other ([`worth_sending`]).
fn critical_stays(critical: bool, starts_now: bool) -> bool {
    critical && starts_now
}

/// What a speculative copy on a peer was expected to cost when it was sent.
#[derive(Clone, Copy, Debug)]
struct CopyEstimate {
    /// Its compile here.
    here: Duration,
    /// Its time there, from sending it to its outputs here ([`PeerHandle::finish`]).
    placed: Duration,
    /// Its compile there, at the peer's speed.
    compile: Duration,
    /// Bringing its outputs back ([`PeerHandle::pull_time`]).
    pull: Duration,
}

/// How long a speculative copy `e` is expected to take from now until its outputs are here,
/// `sent` after it was sent: once its rustc exited there, its outputs' way back; while it
/// compiles there (for `ready`), the rest of its compile there plus that; before that, its
/// estimate from placement less `sent`, at least its compile there plus its way back.
fn copy_left(e: &CopyEstimate, sent: Duration, ready: Option<Duration>, exited: bool) -> Duration {
    if exited {
        return e.pull;
    }
    match ready {
        Some(r) => e.compile.saturating_sub(r) + e.pull,
        None => e.placed.saturating_sub(sent).max(e.compile + e.pull),
    }
}

/// Unit `krate`'s estimate of kind `e` was `raw` before its correction, and it took `actual`:
/// the correction learns from it ([`crate::daemon::tune::Tuning::observe`]).
fn observed(st: &State, krate: &str, e: Estimate, raw: Duration, actual: Duration) {
    tracing::debug!(
        "{krate}: {} estimate {:?} (uncorrected {raw:?}), took {actual:?}",
        e.as_str(),
        st.tuning.correct(e, raw)
    );
    st.tuning.observe(e, raw, actual);
}

/// How often a unit kept off this machine is placed again after its peer was lost or broke off;
/// then it compiles here.
const LOST_MAX: u32 = 3;

/// How often a unit a peer refused, couldn't take in time or was lost with is placed again, on
/// any machine; then it compiles here.
const BACK_MAX: u32 = 3;

/// A remote lead that didn't come to its end, for [`Handler::lead`] to place again.
#[derive(Default)]
pub struct Retry {
    /// The flight, still led.
    lease: Option<FlightLease>,
    /// Peers lost so far.
    lost: u32,
}

/// The nice value compiles run at here, with the linkers they start, a peer's too: below the
/// test binaries and programs beside them, whose clocks run while they wait for a core.
pub(crate) const COMPILE_NICE: libc::c_int = 5;

/// The nice value a compile off its build's critical path runs at here.
const SLACK_NICE: libc::c_int = 10;

/// Whether `build` is of a checkout in folder `dir` (canonical).
fn build_in(state: &State, build: &BuildId, dir: &Path) -> bool {
    let cargo = build.cargo_pid;
    cargo != 0
        && (state.farm.progress)
            .checkout(cargo, None, || crate::farm::progress::cwd_of(cargo))
            .is_some_and(|c| crate::placement::rule::canonical(&c, &c).starts_with(dir))
}

/// Whether `build` goes first: it is of the folder that does (`dir`, `mmrc priority`), by its
/// checkout, else its cargo's working dir, so registry crates count from the first one on; or
/// it is this daemon's own next mmrc.
fn first_build(state: &State, build: &BuildId, dir: Option<&Path>) -> bool {
    dir.is_some_and(|d| build_in(state, build, d))
        || crate::farm::upgrade_exchange::builds_us(build.cargo_pid)
}

/// The folder whose builds go first changed or its time is up: the compiles queued already
/// follow ([`crate::daemon::slots::Admission::put_first`]).
pub fn first_dir_changed(state: &State) {
    let dir = state.placement.first_dir();
    let first = |b: &BuildId| first_build(state, b, dir.as_deref());
    state.admission.put_first(&first);
}

/// Lower the priority of client `peer` (a wrapper about to run rustc, which inherits it) to
/// `nice`, while it is still the process it was (same start time).
pub(super) fn lower_priority(peer: &crate::daemon::procwatch::Peer, nice: libc::c_int) {
    if peer.pid <= 1
        || peer.start.is_none()
        || crate::daemon::procwatch::start_time(peer.pid) != peer.start
    {
        return;
    }
    crate::sys::lower_priority(peer.pid, nice);
}

impl Handler<'_> {
    /// Requests with the same newest-manifest view (no manifest yet: the pre-key) share a
    /// flight: the first leads, the rest follow.
    pub(super) fn join_or_follow(
        &mut self,
        flight_key: crate::Digest,
        unit: &Unit,
        store: &Arc<Store>,
    ) -> anyhow::Result<()> {
        let flight_key = if (self.state.class_notes).bound_to_roots(&unit.prekey, SystemTime::now())
        {
            per_roots(&flight_key, &unit.roots)
        } else {
            flight_key
        };
        let left = self.admit.left.take();
        let roots = unit.roots.clone();
        self.state.opts.hooks.fire(HookPoint::BeforeJoin);
        match (self.state.flights).join_but(flight_key, roots, left.as_ref()) {
            Role::Leader(lease) => {
                if lease.after_result()
                    && let Some(found) = self.stored_here(unit, store)
                {
                    return self.lead_with_entry(unit, store, lease, found);
                }
                if left.is_some() {
                    // It waited already, so its ticket goes first.
                    lease.flight().reelected();
                }
                let succession = Succession {
                    queued: self.admit.queued,
                    relayed: false,
                };
                self.coordinate(unit, store, lease, succession)
            }
            Role::Follower(flight) => {
                if self.goes_first() {
                    flight.prefer();
                }
                self.follow(unit, &flight, flight_key, store)
            }
        }
    }

    /// A local leader after the local store missed:
    /// 1. if a peer owns the pre-key, `Join` its flight table:
    ///    - `Lead`: compile (step 2); when our flight ends, `Release{stored}` tells the owner
    ///      (a dropped lease publishes `Abandoned`, a demoted one `Stalled`: `stored: false`);
    ///    - `Wait`: an identical compile runs there; wait for its `Finished` and take the
    ///      result from its holder ([`Handler::wait_on_owner`]);
    ///    - `NotOwner`, or the session lost: place it without coordination;
    /// 2. after `Lead`, or for a pre-key this node owns: take a connected peer's stored result
    ///    if one has it ([`Handler::fetch_from_peers`]), else place and compile.
    ///
    /// An owner that is a member but down costs a local compile at once, never a wait. No
    /// timer: each wait ends on an answer, a `Finished`, or the session's loss. A re-elected
    /// leader whose wrapper relayed output (`succession.relayed`) compiles here.
    pub(super) fn coordinate(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        succession: Succession,
    ) -> anyhow::Result<()> {
        let st = self.state;
        if succession.relayed {
            return self.lead(unit, store, lease, succession);
        }
        let owner = match st.peers.owner(&unit.prekey) {
            Owner::Me => None,
            // A request to it would fail at once.
            Owner::Down(_) => return self.lead(unit, store, lease, succession),
            Owner::Peer(h) => Some(h),
        };
        if let Some(owner) = owner {
            let (prekey, key) = (unit.prekey, *lease.key());
            // The answer is immediate; heartbeats flow meanwhile all the same.
            self.conn.waiting(true);
            let joined = owner.request_then_watch(|id| PeerMsg::Join { id, prekey, key });
            self.conn.waiting(false);
            match joined {
                Ok((
                    PeerReply::Joined {
                        id,
                        role: JoinRole::Lead,
                    },
                    _,
                )) => release_on_finish(lease.flight(), &owner, id, store),
                Ok((
                    PeerReply::Joined {
                        role: JoinRole::Wait,
                        ..
                    },
                    watch,
                )) => return self.wait_on_owner(unit, store, lease, &owner, watch, succession),
                // `NotOwner` (its view differs), the session lost, or a confused answer.
                _ => return self.lead(unit, store, lease, succession),
            }
        }
        if let Some(found) = self.fetch_from_peers(unit, store) {
            return self.lead_with_entry(unit, store, lease, found);
        }
        self.lead(unit, store, lease, succession)
    }

    /// `Joined{Wait}`: the owner runs an identical compile (its own, or another node's
    /// stand-in). The wrapper is told `Queued` and its notices say so; this waits for the
    /// `Finished`, the session's loss, or the wrapper's. A holder's result is taken (fetched
    /// from that peer, or looked up here again when it is this node); anything else is placed
    /// and compiled. Counted in `remote_waits`.
    fn wait_on_owner(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        owner: &PeerHandle,
        watch: Watch,
        succession: Succession,
    ) -> anyhow::Result<()> {
        let st = self.state;
        st.stats.remote_waits.fetch_add(1, Ordering::Relaxed);
        self.conn.send(&ServerMsg::Queued)?;
        let peer = owner.host().to_string();
        self.conn.wait_on(Some(Arc::new(move || {
            Some(crate::notice::WaitState::PeerFlight { peer: peer.clone() })
        })));
        // This flight's followers here wait on the owner's compile too: their notices name
        // it, as a remote leader's.
        lease.flight().set_leader_peer(Some(owner.host()));
        self.conn.waiting(true);
        let waker = watch.waker();
        self.conn.on_dead(Some(Arc::new(move || waker.wake())));
        // Waiting, a drain hands this request back (and wakes the wait through `on_dead`).
        let got = if self.conn.drainable(true) {
            watch.wait_or(&|| self.conn.dead())
        } else {
            None
        };
        drop(watch);
        self.conn.on_dead(None);
        self.conn.waiting(false);
        // The wait on the owner is over (once its result is fetched, if it has one): a restore
        // or a compile here follows, with notices of its own (a wait for a slot), never this
        // one's.
        let over = |this: &Self| {
            lease.flight().set_leader_peer(None);
            this.conn.wait_on(None);
        };
        if !self.conn.drainable(false) || self.conn.dead() {
            // Gone, or handed back: the lease drops, and this flight's followers elect a
            // leader.
            over(self);
            return Ok(());
        }
        let holder = match got {
            Some(Ok(PeerReply::Finished { holder, .. })) => holder,
            _ => None,
        };
        let found = match holder {
            Some(node) if node == st.node => self.stored_here(unit, store),
            Some(node) => st
                .peers
                .connected()
                .into_iter()
                .find(|h| h.node() == node)
                .and_then(|h| self.fetch_with(&[h], unit, store)),
            None => None,
        };
        over(self);
        if let Some(found) = found {
            return self.lead_with_entry(unit, store, lease, found);
        }
        self.lead(unit, store, lease, succession)
    }

    /// A unit of the `cache-first` mode that missed here ([`crate::incremental`]): a
    /// connected peer's stored result if one has it, else an incremental compile here with
    /// its state in `dir`, never sent to a peer and never stored.
    pub(super) fn cache_first_miss(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        dir: PathBuf,
    ) -> anyhow::Result<()> {
        let st = self.state;
        if let Some(found) = self.fetch_from_peers(unit, store) {
            if self.restore_and_replay(unit, store, &found.entry, found.remote)? {
                st.stats.cache_first_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            if self.conn.dead() {
                return Ok(());
            }
        }
        st.stats.cache_first_misses.fetch_add(1, Ordering::Relaxed);
        self.run_incremental(dir)
    }

    /// The first stored result a connected peer has for `unit` (fetched into `store`), looked
    /// up on every connected peer at once.
    fn fetch_from_peers(&self, unit: &Unit, store: &Arc<Store>) -> Option<Fetched> {
        let peers = self.state.peers.connected();
        self.fetch_with(&peers, unit, store)
    }

    /// The first of `peers` to have a stored result for `unit`: pulled into `store` and stored
    /// there ([`peers::fetch`]). `None` too if `store` takes nothing new. Several peers are
    /// asked for their manifests at once ([`first_answer`]); only the first to answer with
    /// any is asked for the entry and pulled from (the next one if that misses), so one copy
    /// of the outputs travels, and a slow peer's answer is never waited for once another's
    /// result is taken. A result whose pull would take longer than compiling here is left
    /// ([`Handler::worth_pulling`]). The wait is legitimate (heartbeats flow); it ends on each
    /// answer taken or its session's loss.
    fn fetch_with(&self, peers: &[PeerHandle], unit: &Unit, store: &Arc<Store>) -> Option<Fetched> {
        let st = self.state;
        if peers.is_empty() || !st.stores.store_has_room(store) {
            return None;
        }
        // A follower's floor for the result's inputs: taken before its key is computed.
        let stamp = self.stamp(unit);
        self.conn.waiting(true);
        let found = match peers {
            [h] => peers::fetch(h, unit, &st.hc, store, &|bytes, here_ms| {
                self.worth_pulling(h, bytes, here_ms)
            })
            .ok()
            .flatten(),
            _ => {
                let prekey = unit.prekey;
                first_answer(
                    peers,
                    move |h: &PeerHandle| h.lookup(&prekey).ok().filter(|m| !m.is_empty()),
                    |h, manifests| {
                        peers::fetch_listed(h, manifests, unit, &st.hc, store, &|bytes, here_ms| {
                            self.worth_pulling(h, bytes, here_ms)
                        })
                        .ok()
                        .flatten()
                    },
                )
            }
        };
        self.conn.waiting(false);
        let (key, entry) = found?;
        st.stores.after_store_write(store);
        Some(Fetched {
            key,
            entry_key: key,
            entry,
            stamp,
            remote: true,
        })
    }

    /// Whether to pull `bytes` of a stored result from `h` when its unit's compile takes
    /// `here_ms` here ([`pull_wins`]): always, unless that compile may run here and could start
    /// now.
    fn worth_pulling(&self, h: &PeerHandle, bytes: u64, here_ms: u64) -> bool {
        let rules = &self.admit.rules;
        let kept_off = rules.wait || rules.local.cap().is_some();
        let worth = kept_off
            || self.state.opts.hooks.always_send()
            || pull_wins(h.pull_time(bytes), here_ms)
            || !self.starts_now();
        if !worth {
            tracing::debug!(
                "{}: stored on {}, but {bytes} bytes take longer than the {here_ms} ms here",
                self.admit.krate,
                h.host()
            );
        }
        worth
    }

    /// This node's own stored result for `unit` (a `Finished` that named this node).
    fn stored_here(&self, unit: &Unit, store: &Arc<Store>) -> Option<Fetched> {
        let st = self.state;
        let stamp = self.stamp(unit);
        for m in store.manifests(&unit.prekey) {
            let Ok(key) = key::full_key(&unit.prekey, &m, &unit.env, &st.hc, &unit.roots) else {
                continue;
            };
            if let Some(entry) = crate::daemon::handle::lookup(store, &key, &unit.roots) {
                let entry_key = if entry.dir_bound {
                    key::bound_key(&key, &unit.roots)
                } else {
                    key
                };
                return Some(Fetched {
                    key,
                    entry_key,
                    entry,
                    stamp,
                    remote: false,
                });
            }
        }
        None
    }

    /// Lead with a stored result (`found`) instead of a compile: the flight finishes with it
    /// (its followers restore it from `store`, verified against this view), and the wrapper
    /// gets it replayed like a hit. If it can't be restored for this request, the unit compiles
    /// here uncached (the stored result stays for everyone else).
    fn lead_with_entry(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        found: Fetched,
    ) -> anyhow::Result<()> {
        let st = self.state;
        let flight = lease.flight();
        flight.set_leader_view(LeaderView {
            manifest: found.entry.manifest.clone(),
            key: found.key,
            store_root: st.stores.store_root(unit.roots.target.as_deref()),
            started: found.stamp.clone(),
        });
        // Its followers get the result's output with it, as from a compile (this request's
        // roots are the flight's): its diagnostics and artifact lines, which cargo needs.
        let stdout = unit.roots.denormalize_bytes(&found.entry.stdout);
        if !stdout.is_empty() {
            flight.push_stdout(stdout);
        }
        let stderr = unit.roots.denormalize_bytes(&found.entry.stderr);
        for line in stderr.split_inclusive(|&c| c == b'\n') {
            flight.push_stderr(line.to_vec());
        }
        lease.finish(Outcome::Success {
            entry_key: found.entry_key,
        });
        if self.restore_and_replay(unit, store, &found.entry, found.remote)? {
            return Ok(());
        }
        if self.conn.dead() {
            return Ok(());
        }
        st.stats.local_uncached.fetch_add(1, Ordering::Relaxed);
        self.conn.wait_on(None);
        self.run_without_cache(None)
    }

    /// Lead the flight: where [`Handler::place`] says (also a follower re-elected, as its
    /// `succession` allows). A unit that comes back from a peer without a result is placed
    /// again, and queued ahead of those that came after it.
    pub(super) fn lead(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        succession: Succession,
    ) -> anyhow::Result<()> {
        let flight = lease.flight().clone();
        let mut lease = lease;
        let mut retry = Retry::default();
        let mut placed = self.place(unit, &flight, succession)?;
        loop {
            while matches!(placed, Placement::Again) {
                let st = self.state;
                self.admit.rules_at = st.placement.generation();
                // Not kept while no folder had a rule.
                self.admit.dirs = crate::placement::live::dirs_of(
                    st,
                    &unit.args.cwd,
                    unit.roots.target.as_deref(),
                    unit.roots.src.as_deref(),
                );
                (self.admit.rules, self.admit.rules_bad) =
                    st.placement.rules_for(st, &unit.env, &self.admit.dirs);
                placed = self.place(unit, &flight, succession)?;
            }
            // Re-elected, it may have waited for its slot while the demoted leader went
            // on and stored the unit: that result, not a compile. A request that
            // leads from the start looked in the store just before.
            if !matches!(placed, Placement::Gone)
                && flight.is_reelected()
                && let Some(found) = self.stored_here(unit, store)
            {
                drop(placed);
                return self.lead_with_entry(unit, store, lease, found);
            }
            let (peer, r, want, ticket) = match placed {
                Placement::Local(slot) => return self.lead_local(unit, store, lease, slot),
                Placement::Remote(peer, r, want) => (peer, r, want, None),
                Placement::Speculative(peer, r, want, ticket) => {
                    st_speculative(self.state, &peer);
                    (peer, r, want, Some(ticket))
                }
                // The lease drops: its followers elect a new leader.
                Placement::Gone | Placement::Again => return Ok(()),
            };
            self.lead_remote(unit, store, lease, peer, r, &want, ticket, &mut retry)?;
            let Some(l) = retry.lease.take() else {
                return Ok(());
            };
            lease = l;
            placed = Placement::Again;
        }
    }

    /// Where the leader of `flight` compiles:
    /// 1. a unit that may not go to a peer takes a local slot, as [`Handler::slot_guard`];
    /// 2. a measured peer with room where it is expected to finish sooner than here
    ///    ([`Handler::pick_faster_peer`]; not for a unit on its build's critical path that can
    ///    start here now);
    /// 3. a free local token: here (the peers are asked about the unit's toolchain first, so
    ///    their answers are in once local tokens run out);
    /// 4. a peer with room ([`Handler::pick_peer`]);
    /// 5. otherwise it queues for a local token, telling the wrapper `Queued`. Its ticket is
    ///    woken, with no timer, by a token, by a peer's `Load` showing room, or by a
    ///    toolchain answer; each wake looks at the peers again, and one that finds room takes
    ///    it. A unit no connected peer could ever take (another link identity, no toolchain)
    ///    waits for a local token, or for another peer to connect.
    ///
    /// Where the unit may go ([`Handler::route`]) is worked out up front, and again whenever a
    /// peer connected since.
    /// A re-elected leader whose wrapper relayed output already stays here, and queues for
    /// what is left of its request's queue budget (`succession`). While the daemon drains,
    /// nothing is placed: the wrapper is told `GiveUp(Restarting)` and resubmits to the next
    /// daemon.
    pub(super) fn place(
        &self,
        unit: &Unit,
        flight: &Arc<Flight>,
        succession: Succession,
    ) -> io::Result<Placement> {
        let placed = self.place_somewhere(unit, flight, succession);
        self.admit.holding.release();
        placed
    }

    fn place_somewhere(
        &self,
        unit: &Unit,
        flight: &Arc<Flight>,
        succession: Succession,
    ) -> io::Result<Placement> {
        if self.conn.draining() {
            self.conn.give_back();
            return Ok(Placement::Gone);
        }
        let mut queued = succession.queued;
        let here_only = succession.relayed || self.admit.borrowed;
        let came_up = self.state.peers.came_up();
        // A borrowed slot never waits for one, so no peer is ever asked.
        let remote = if succession.relayed {
            Err(kept("started here", "it printed output here already"))
        } else if self.admit.borrowed {
            Err(kept(
                "on a grant",
                "it runs on the tokens of the build script or test that started it",
            ))
        } else {
            self.tell_placement();
            self.tell_versions();
            self.route(unit)
        };
        self.conn.kept(remote.as_ref().err().cloned());
        if !here_only && let Some(p) = self.under_rule(unit, flight, queued)? {
            return Ok(p);
        }
        if here_only {
            return Ok(
                match self.slot_or::<()>(Some(flight), self.critical(), None, Some(queued))? {
                    Taken::Slot(g) => Placement::Local(g),
                    Taken::Alt((), _) | Taken::Gone => Placement::Gone,
                },
            );
        }
        if let Ok(route) = &remote {
            // A toolchain answer takes a round trip (a sync, minutes): asked now, it is in by
            // the time this machine's slots run out.
            self.ask_toolchains(&route.wants);
            if let Some(cap) = self.admit.rules.local.cap()
                && self.could_go_soon(route)
            {
                match self.place_capped(flight, route, cap, queued)? {
                    Ok(p) => return Ok(p),
                    // No chosen peer can take it any more: placed as any request.
                    Err(waited) => queued += waited,
                }
            }
            if let Some((h, r, want)) = self.pick_faster_peer(route) {
                return Ok(Placement::Remote(h, r, want));
            }
        }
        let st = self.state;
        let in_queue = std::cell::Cell::new(false);
        let overdue = std::cell::Cell::new(false);
        let entered = (st.speculation).enter(Candidate::new(None, None, None, None, false));
        // Where it may go, and how often a peer had connected when that was worked out.
        let routed = std::cell::RefCell::new((came_up, remote));
        let asked_at = std::cell::Cell::new(None);
        let take = || {
            let now = st.peers.came_up();
            if routed.borrow().0 != now {
                let again = self.route(unit);
                self.conn.kept(again.as_ref().err().cloned());
                *routed.borrow_mut() = (now, again);
            }
            let routed = routed.borrow();
            let route = routed.1.as_ref().ok()?;
            if let Some((h, r, want)) = self.pick_peer(route, overdue.get()) {
                return Some((h, r, want, false));
            }
            if !in_queue.get() {
                return None;
            }
            let (h, r, want) = self.pick_speculative(route, entered.id)?;
            Some((h, r, want, true))
        };
        let rearm = |w: &Waker| {
            let routed = routed.borrow();
            // Once for each time peers came up, not at every look.
            if asked_at.replace(Some(routed.0)) != Some(routed.0) {
                st.peers.on_connect(w.clone(), routed.0);
            }
            if !(routed.1.as_ref()).is_ok_and(|r| self.could_go(r)) {
                return false;
            }
            st.opts.hooks.count("capacity_wait");
            st.peers.on_capacity(w.clone());
            true
        };
        let alt = Alternative {
            take: &take,
            queued: &in_queue,
            overdue: &overdue,
            rearm: &rearm,
        };
        // One that came back from a peer keeps its precedence.
        let first = self.critical() || self.admit.came_back.get() > 0;
        let placed = match self.slot_or(Some(flight), first, Some(alt), Some(queued))? {
            Taken::Slot(g) => Placement::Local(g),
            Taken::Alt((h, r, want, true), Some(t)) => Placement::Speculative(h, r, want, t),
            Taken::Alt((h, r, want, _), _) => Placement::Remote(h, r, want),
            Taken::Gone => Placement::Gone,
        };
        drop(entered);
        Ok(placed)
    }

    /// `Some` if `unit` could go to a peer at all, with what each peer must have and the link
    /// identity it needs there (`None` for a unit that doesn't link): some peer is connected,
    /// the unit is eligible (a built-in target, no custom linker, no dynamic library for a
    /// macOS peer, no `..` a symlink redirects, ...), its class isn't kept here, its store has
    /// room for the result, and some peer could have what it needs: this machine's toolchain on
    /// a peer of its host for a unit that targets the host (with this machine's link identity
    /// for one that links), the target's toolchain identity on a peer of any host for one that
    /// may cross hosts ([`job_client::cross_eligible`]).
    fn route(&self, unit: &Unit) -> Result<Route, Kept> {
        let st = self.state;
        if !st.peers.connected().iter().any(|h| self.chosen(h)) {
            return Err(kept("no peer", "no chosen peer is connected"));
        }
        if let Err(why) = job_client::eligible(unit, &unit.tc) {
            tracing::debug!("{}: stays here: {why:?}", self.admit.krate);
            return Err(kept("stays here", format!("no peer may compile {}", why.0)));
        }
        let store = (st.stores.store_for(unit.roots.target.as_deref()))
            .map_err(|_| kept("no store", "its store cannot be opened"))?;
        if !st.stores.store_has_room(&store) {
            return Err(kept("store full", "its store has no room for the result"));
        }
        if let Some(why) = self.kept_local(unit, &store) {
            return Err(kept("kept here", why));
        }
        let native = job_client::targets_host(unit, &unit.tc).then(|| unit.tc.clone());
        // Worked out only for a peer that can't take the unit with this machine's toolchain.
        let mine = Wants {
            native: native.clone(),
            cross: None,
            links: false,
            bitcode: unit.args.bitcode_only(),
        };
        let others =
            (st.peers.connected().iter()).any(|h| self.chosen(h) && h.want(&mine).is_none());
        let mut bound = None;
        // One for another target that loads macros goes to a peer of this host only.
        let eligible = || match job_client::cross_eligible(unit, &unit.tc, false) {
            Err(why) if native.is_none() => job_client::cross_eligible(unit, &unit.tc, true)
                .map(|t| (t, true))
                .map_err(|_| why),
            r => r.map(|t| (t, false)),
        };
        let cross = match others.then(eligible) {
            None => None,
            Some(Ok((target, macros))) => {
                match crate::toolchain::target_identity(&unit.tc, &target, &st.hc) {
                    Ok(Some(identity)) => Some(Arc::new(Cross {
                        tc: unit.tc.clone(),
                        clippy: unit.tools.len() > 1,
                        target,
                        identity,
                        any_style: job_client::crosses_path_style(unit).is_ok(),
                        macros,
                    })),
                    _ => None,
                }
            }
            Some(Err(why)) => {
                tracing::debug!("{}: no peer of another host: {why}", self.admit.krate);
                bound = Some(why);
                None
            }
        };
        if native.is_none() && cross.is_none() {
            return Err(goes_nowhere(
                &job_client::unit_target(unit, &unit.tc),
                bound.as_ref(),
            ));
        }
        // A linking job runs the toolchain's linker pieces, which its fingerprint leaves out.
        let wants = Wants {
            native: mine.native,
            cross,
            links: unit.args.links_executable()
                && crate::key::runs_link_tools(&unit.args.argv, &unit.tc.host),
            bitcode: mine.bitcode,
        };
        // rust-lld comes with the toolchain: no link identity of this machine's.
        if !unit.args.links_executable() || crate::key::links_with_own_lld(&unit.args, &unit.tc) {
            return Ok(Route { wants, link: None });
        }
        // Which files there have those names is no part of a link identity.
        if crate::key::links_default_libs(&unit.args, &unit.env, &unit.tc, &st.link) {
            return Err(kept(
                "links here",
                "it names a library that only the linker's own folders hold",
            ));
        }
        st.opts.hooks.count("link_identity");
        let link = crate::remote::platform::unit_link_identity(
            crate::remote::platform::current(),
            &unit.args,
            &unit.env,
        )
        .ok_or_else(|| kept("links here", "its linker cannot be matched on a peer"))?;
        Ok(Route {
            wants,
            link: Some(link),
        })
    }

    /// `unit`'s class wrote a peer's own paths into its output there lately
    /// ([`ClassNotes::scratch_bound`]), or it failed on a peer without its own manifest and then
    /// compiled here, and nothing new would ship now (no manifest for this pre-key; no newer
    /// hint of the class's files than the attempt had). `Some(why)` if so.
    fn kept_local(&self, unit: &Unit, store: &Store) -> Option<&'static str> {
        let notes = &self.state.class_notes;
        let own = std::cell::LazyCell::new(|| !self.own_env(unit).is_empty());
        let now = SystemTime::now();
        let why = if notes.prekey_kept(&unit.prekey, now)
            && !(notes.bound_to_roots(&unit.prekey, now) && *own)
        {
            "this same compile failed its checks on a peer, or put its own paths in its output here"
        } else {
            let c = self.admit.class.as_ref()?;
            if unit.args.links_executable() && self.link_failed_everywhere() {
                "its link failed on a peer"
            } else if notes.scratch_bound(c, now) && !*own {
                "its output on a peer named the peer's paths"
            } else if notes.bound_here(c, now) && !*own {
                "its last compile here put its own paths in its output"
            } else if notes.failed_unshipped(c, now)
                && notes.keep_local(c, !store.manifests(&unit.prekey).is_empty(), now)
            {
                "it failed on a peer and nothing new would ship"
            } else {
                return None;
            }
        };
        tracing::debug!("{}: stays here: {why}", self.admit.krate);
        Some(why)
    }

    /// The variables `unit` keeps on a peer as they are here: a program's always, by another name
    /// ([`crate::remote::alias`]); a library's once its output is known to name its roots. Empty
    /// for any other unit, and for one no peer can compile so.
    fn own_env(&self, unit: &Unit) -> Vec<String> {
        let st = self.state;
        let program = crate::remote::alias::takes(&unit.args);
        let wants = (self.admit.class.as_ref()).is_some_and(|c| {
            let (notes, now) = (&st.class_notes, SystemTime::now());
            match program {
                true => notes.takes_own_env(c, &unit.prekey, now),
                false => notes.wants_own_env(c, &unit.prekey, now),
            }
        });
        if wants {
            job_client::own_env(unit, &st.hc)
        } else {
            Vec::new()
        }
    }

    /// Ask every connected peer whether it has what a unit that needs `wants` must have there
    /// (never blocking: a peer not asked yet starts a check, and with consent a sync; a
    /// toolchain answer wakes the queue).
    fn ask_toolchains(&self, wants: &Wants) {
        for h in self.state.peers.connected() {
            if let Some(want) = h.want(wants) {
                h.ensure(&want);
            }
        }
    }

    /// How much later than now this request's unit could finish without its build ending
    /// later ([`crate::daemon::critical`]); `None` while its class's tail or its build's end is
    /// unknown.
    fn slack(&self) -> Option<Duration> {
        let st = self.state;
        let tail = st.compile_times.tail(self.admit.class.as_ref()?)?;
        st.critical.slack(self.admit.critical_build?, tail)
    }

    /// Whether this request's unit is on its build's critical path
    /// ([`crate::daemon::critical::Critical::is_critical`]), its slack known.
    fn critical(&self) -> bool {
        let st = self.state;
        let tail = (self.admit.class.as_ref()).and_then(|c| st.compile_times.tail(c));
        match (tail, self.slack()) {
            (Some(t), Some(s)) => crate::daemon::critical::Critical::is_critical(s, t),
            _ => false,
        }
    }

    /// How long `unit` is expected to compile here: its class's history, corrected
    /// ([`crate::daemon::tune`]).
    fn expected(&self) -> Option<Duration> {
        (self.state.tuning).corrected(Estimate::Compile, self.raw_expected())
    }

    /// How long `unit` is expected to compile here from its class's history alone. A peer's
    /// time for it is told from this one, as the peer's speed was measured against it: what
    /// slows this machine now (other programs have its cores) slows no peer.
    fn raw_expected(&self) -> Option<Duration> {
        let c = self.admit.class.as_ref()?;
        self.state.compile_times.expected(c)
    }

    /// The bytes `unit` is expected to move on a peer: its class's history, else what a remote
    /// job moves lately ([`crate::daemon::tune::Tuning::bytes_prior`]).
    fn expected_moves(&self) -> Moves {
        let class = (self.admit.class.as_ref()).and_then(|c| self.state.compile_times.moves(c));
        class.unwrap_or_else(|| Moves {
            up: self.state.tuning.bytes_prior(),
            down: 0,
        })
    }

    /// What `unit` is expected to take on peer `h`, moving `moves`, behind the uploads that go
    /// before it ([`PeerHandle::expect`]), and what sending it is worth; no time until its
    /// compile here is known and the peer was measured.
    fn expect_on(&self, h: &PeerHandle, moves: Moves) -> (Option<Finish>, Worth) {
        let typical = || self.state.compile_times.typical();
        let worth = Worth {
            critical: self.critical() || self.goes_first(),
            saves: self.expected().unwrap_or_else(typical).as_secs_f64(),
        };
        let ahead = h.uplink().ahead(worth, moves.up);
        let f = (self.raw_expected()).and_then(|e| h.expect(e, moves, ahead));
        (f, worth)
    }

    /// How long `unit` is expected to take on peer `h` ([`Handler::expect_on`]), its wait for a
    /// slot there included ([`PeerHandle::slot_wait`]: what of it the unit doesn't spend sending
    /// its inputs), with what else counts against going there.
    fn there(&self, h: &PeerHandle) -> Option<Duration> {
        let f = self.expect_on(h, self.expected_moves()).0?;
        let wait = h.slot_wait(self.state.compile_times.average(), false);
        Some(f.total() + wait.saturating_sub(f.sending))
    }

    /// [`Handler::there`] with a slot free there.
    fn there_at_once(&self, h: &PeerHandle) -> Option<Duration> {
        Some(self.expect_on(h, self.expected_moves()).0?.total())
    }

    /// Whether the way out to peer `h` can take `unit` next: it has next to nothing to send, or
    /// few enough uploads are before it ([`crate::remote::uplink`]). If not, `unit` stays in the
    /// queue here, and what it is worth counts against the others waiting for the link.
    fn link_takes(&self, h: &PeerHandle) -> bool {
        if self.state.opts.hooks.always_send() {
            return true;
        }
        let moves = self.expected_moves();
        let (_, worth) = self.expect_on(h, moves);
        let ok = (self.admit.wants_link).place(&h.uplink(), worth, moves.up);
        self.admit.link_busy.set(!ok);
        ok
    }

    /// Whether `route`'s unit waits here for a full peer rather than go to `h`, which has room:
    /// it would be done clearly sooner there, its wait for a slot included
    /// ([`crate::remote::peers::Peers::best_full`]). A slot here still takes it if one comes
    /// first.
    fn waits_for_full(&self, route: &Route, h: &PeerHandle) -> bool {
        let st = self.state;
        let holding = &self.admit.holding;
        let full = || {
            if st.opts.hooks.always_send() {
                return None;
            }
            let room = self.there(h)?;
            let (full, done, wait) = st.peers.best_full(
                &route.wants,
                route.link.as_ref(),
                self.admit.predicted,
                &|h| self.may_get(h),
                &|h| self.there_at_once(h),
                st.compile_times.average(),
                holding,
            )?;
            let better = crate::remote::peers::worth_waiting_for(done, room);
            tracing::debug!(
                "{}: {} {room:?}, {} (full) {done:?} with a wait of {wait:?}: {}",
                self.admit.krate,
                h.host(),
                full.host(),
                if better { "wait" } else { "go" }
            );
            better.then_some((full, wait))
        };
        match full() {
            Some((full, wait)) => holding.wait_for(&full, wait),
            None => {
                holding.release();
                false
            }
        }
    }

    /// How long `unit` is expected to wait in the local queue for a slot, corrected; and
    /// before the correction.
    fn queue_wait(&self) -> (Option<Duration>, Option<Duration>) {
        let raw = (self.state.admission).queue_wait_in(
            &self.admit.build,
            self.raw_expected(),
            self.admit.ticket.get(),
            self.admit.used,
            self.admit.predicted,
        );
        (self.state.tuning.corrected(Estimate::QueueWait, raw), raw)
    }

    /// What a speculative copy of this request's unit on `peer` is expected to cost, once its
    /// compile here is known and the peer was measured.
    fn copy_estimate(&self, peer: &PeerHandle) -> Option<CopyEstimate> {
        let here = self.expected()?;
        let placed = self.there(peer)?;
        let out = (self.admit.class.as_ref())
            .and_then(|c| self.state.compile_times.out_bytes(c))
            .unwrap_or(0);
        Some(CopyEstimate {
            here,
            placed,
            compile: self
                .raw_expected()?
                .mul_f64(peer.costs().speed(Instant::now())),
            pull: peer.pull_time(out),
        })
    }

    /// A peer for a unit that may go where `route` says now, reserved, with what it must have
    /// there: every connected peer is asked about that first, then
    /// [`crate::remote::peers::Peers::pick_among`] takes the best `Ready` one with room that
    /// links alike, if the unit is worth sending there.
    fn pick_peer(&self, route: &Route, overdue: bool) -> Option<(PeerHandle, Reservation, Want)> {
        self.ask_toolchains(&route.wants);
        if !self.has_room_back() {
            self.conn.kept(Some(kept(
                "disk low",
                "its results come back to a drive that is nearly full",
            )));
            return None;
        }
        // Only a unit without a local token looks here: one queued, or about to be. A peer
        // with room gets a probe now and then whatever the planner says, so its overhead is
        // measured again. Judged before the peer's slot is reserved.
        // Capped (`local_compiles`): compiling here is what the user ruled out, so a peer
        // takes it whatever the estimates say. Overdue (past the queue's safety net): a peer
        // with room takes it before it runs here outside admission.
        let capped = self.admit.rules.local.cap().is_some();
        // Then the link: a unit none can take yet waits here, where a slot may free first.
        self.admit.link_busy.set(false);
        // It waits for a full peer: it goes to no other.
        let waits = std::cell::Cell::new(false);
        let worth = |h: &PeerHandle| {
            if overdue {
                true
            } else if waits.get() {
                false
            } else if capped || self.worth_sending_to(h) {
                waits.set(self.waits_for_full(route, h));
                !waits.get() && self.link_takes(h)
            } else {
                h.uplink().quiet(self.expected_moves().up) && h.try_probe()
            }
        };
        let picked = self.state.peers.pick_among(
            &route.wants,
            route.link.as_ref(),
            self.admit.predicted,
            &|h| self.may_get(h),
            &|h| self.there(h),
            &worth,
        );
        match &picked {
            Some((h, _, _)) if overdue => tracing::info!(
                "{} waited past the queue's safety net here: sent to {}",
                self.admit.krate,
                h.host()
            ),
            Some(_) => {}
            None => self.conn.kept(Some(self.why_not_sent(route))),
        }
        picked
    }

    /// Why no peer took `route`'s unit just now: what kept each from having room, or the best
    /// one would finish it later than here, or the link to it is busy.
    fn why_not_sent(&self, route: &Route) -> Kept {
        let st = self.state;
        if !st.peers.sending() {
            return kept("sending off", "this machine sends no work to peers now");
        }
        let best = st.peers.best_among(
            &route.wants,
            route.link.as_ref(),
            self.admit.predicted,
            &|h| self.may_get(h),
            &|h| self.there(h),
        );
        let Some((h, _)) = best else {
            let why = st.peers.no_room(
                &route.wants,
                route.link.as_ref(),
                self.admit.predicted,
                &|h| self.may_get(h),
            );
            let word = why.first().map_or("no room", |(_, w)| w.word());
            let each: Vec<String> = why.iter().map(|(h, w)| format!("{h}: {w}")).collect();
            return kept(
                word,
                if each.is_empty() {
                    "a peer had room just now".to_string()
                } else {
                    each.join("; ")
                },
            );
        };
        let w = self.weigh(&h);
        if let Some(full) = self.admit.holding.host() {
            return kept(
                "sooner on a full one",
                format!(
                    "{} has room, but {full} would finish it sooner once a slot is free there",
                    h.host()
                ),
            );
        }
        if self.admit.link_busy.get() {
            let up = self.expected_moves().up;
            let (_, sending) = h.uplink().busy();
            return kept(
                "link busy",
                format!(
                    "{} units send to {} before it, about {:.1} MB to send",
                    sending,
                    h.host(),
                    up as f64 / 1e6
                ),
            );
        }
        let critical = if w.critical {
            ", on the critical path"
        } else {
            ""
        };
        kept("slower there", format!("{}{critical}", w.text))
    }

    /// A peer with free slots for `route`'s unit, waiting here as speculation candidate `id`,
    /// with no prediction that it pays off for its build ([`crate::daemon::speculate`]): never
    /// over a metered or degraded way, and only while the unit ranks among as many candidates
    /// as the peers have free slots. Each look updates the candidate: whether a peer with
    /// room could take it now, and how much sooner it would finish there.
    fn pick_speculative(&self, route: &Route, id: u64) -> Option<(PeerHandle, Reservation, Want)> {
        let st = self.state;
        if self.admit.rules.local.cap().is_some() || !self.has_room_back() {
            return None;
        }
        // A copy takes a slot that is free, or none.
        let ok = |h: &PeerHandle| self.may_get(h) && h.speculation_allowed() && h.slot_open();
        let best = st.peers.best_among(
            &route.wants,
            route.link.as_ref(),
            self.admit.predicted,
            &ok,
            &|h| self.there(h),
        );
        let there = best.as_ref().and_then(|(h, _)| self.there(h));
        let tail = (self.admit.class.as_ref()).and_then(|c| st.compile_times.tail(c));
        let (wait, _) = self.queue_wait();
        let c = Candidate::new(self.expected(), wait, there, tail, best.is_some());
        st.speculation.update(id, c);
        let free: usize = (st.peers.connected().iter())
            .filter(|h| ok(h))
            .map(|h| h.free_slots() as usize)
            .sum();
        let any = st.opts.hooks.speculate_any();
        if free == 0 || best.is_none() || !st.speculation.may_go(id, free, any) {
            return None;
        }
        let waits = std::cell::Cell::new(false);
        st.peers.pick_among(
            &route.wants,
            route.link.as_ref(),
            self.admit.predicted,
            &ok,
            &|h| self.there(h),
            &|h| {
                waits.set(waits.get() || self.waits_for_full(route, h));
                !waits.get() && self.link_takes(h)
            },
        )
    }

    /// A peer with room where `route`'s unit is expected to finish sooner than here even with
    /// a free local token: its compile here (from its class's history) against its time there
    /// ([`PeerHandle::finish`], once the peer was measured).
    /// A unit on its build's critical path stays here if it can start here now
    /// ([`critical_stays`]).
    fn pick_faster_peer(&self, route: &Route) -> Option<(PeerHandle, Reservation, Want)> {
        let expected = self.expected()?;
        let starts_now = self.starts_now();
        if critical_stays(self.critical(), starts_now) || !self.has_room_back() {
            return None;
        }
        let waits = std::cell::Cell::new(false);
        let faster = |h: &PeerHandle| {
            let there = self.there(h);
            let sooner = there.is_some_and(|t| t < expected);
            // Kept from it with a slot free here, it would start here, not wait.
            if sooner && !starts_now && !waits.get() {
                waits.set(self.waits_for_full(route, h));
            }
            let worth = sooner && !waits.get() && self.link_takes(h);
            tracing::debug!(
                "{} to {}: here {expected:?}, there {there:?}: {}",
                self.admit.krate,
                h.host(),
                if worth { "faster there" } else { "here" }
            );
            worth
        };
        self.state.peers.pick_among(
            &route.wants,
            route.link.as_ref(),
            self.admit.predicted,
            &|h| self.may_get(h),
            &|h| self.there(h),
            &faster,
        )
    }

    /// Whether this request's unit could start here now: a token free, none queued ahead, and
    /// the memory gate open for its prediction.
    fn starts_now(&self) -> bool {
        (self.state.admission).build_can_start(
            &self.admit.build,
            self.admit.predicted,
            self.admit.used,
        )
    }

    /// Whether the unit may go to a peer for all that the drive its results come back to has
    /// free ([`slots::Admission::may_send`]).
    fn has_room_back(&self) -> bool {
        let rules = &self.admit.rules;
        let only_there = rules.wait || rules.local.cap().is_some();
        (self.state.admission).may_send(&self.admit.build, only_there)
    }

    /// [`worth_sending`] this request's unit to peer `h`, queued here (always, with
    /// [`Hooks::always_send`]).
    ///
    /// [`Hooks::always_send`]: crate::daemon::hooks::Hooks::always_send
    fn worth_sending_to(&self, h: &PeerHandle) -> bool {
        let hooks = &self.state.opts.hooks;
        if let Some(seed) = hooks.overhead_seed()
            && h.overhead(None).is_none()
        {
            h.record_overhead(seed);
        }
        if hooks.always_send() {
            return true;
        }
        let w = self.weigh(h);
        tracing::debug!(
            "{}: {} (longest pending {:?}){}: {}",
            self.admit.krate,
            w.text,
            self.admit
                .critical_build
                .and_then(|b| self.state.critical.longest(b)),
            if w.critical { ", critical" } else { "" },
            if w.send { "send" } else { "keep" }
        );
        w.send
    }

    /// [`worth_sending`] this request's unit to peer `h`, with the figures it was judged on.
    fn weigh(&self, h: &PeerHandle) -> Weighed {
        let expected = self.expected();
        let (wait, _) = self.queue_wait();
        let there = self.there(h);
        let slack = self.slack();
        let critical = self.critical();
        let send = !critical_stays(critical, false) && worth_sending(expected, wait, slack, there);
        Weighed {
            send,
            critical,
            text: format!(
                "here {} + wait {} + slack {} vs {} {}",
                secs(expected),
                secs(wait),
                secs(slack),
                h.host(),
                secs(there),
            ),
        }
    }

    /// Whether some connected peer could ever take a unit that may go where `route` says: it
    /// links alike, and its answer about what it must have is not "unavailable". Room and
    /// memory come and go; these don't, short of a new session. Whether it is worth sending
    /// does not count: the estimates move, and a peer with room gets a probe now and then.
    fn could_go(&self, route: &Route) -> bool {
        self.state
            .peers
            .could_take(&route.wants, route.link.as_ref(), &|h, _| self.may_get(h))
    }

    /// [`Handler::could_go`], for a capped request deciding whether to wait for a peer: a
    /// chosen peer syncing the toolchain (minutes), or idle without the memory the unit is
    /// predicted to need, doesn't count, so the unit compiles here instead of waiting.
    fn could_go_soon(&self, route: &Route) -> bool {
        self.state
            .peers
            .could_take(&route.wants, route.link.as_ref(), &|h, want| {
                self.chosen(h)
                    && h.want_state(want) != Some(ToolchainState::Syncing)
                    && !h.short_of_memory(self.admit.predicted)
            })
    }

    /// The names placement's `send_to` knows peer `host` by: its configured host, the name it
    /// reports, its labels.
    fn peer_names(&self, host: &str) -> Vec<String> {
        let mut names = vec![host.to_string()];
        names.extend(self.state.farm.peer_names(host));
        names
    }

    /// Whether this request's placement lets peer `h` receive its compile.
    fn chosen(&self, h: &PeerHandle) -> bool {
        (self.admit.rules).picks(&h.member(), &|| self.peer_names(h.host()))
    }

    /// Whether this request's build goes first ([`first_build`]).
    pub(super) fn goes_first(&self) -> bool {
        let dir = self.state.placement.first_dir();
        first_build(self.state, &self.admit.build, dir.as_deref())
    }

    /// Whether peer `h` may be given this compile: chosen by the rules, no link of its class
    /// failed there lately, and it didn't come back from there on this session.
    fn may_get(&self, h: &PeerHandle) -> bool {
        self.chosen(h)
            && !self.link_failed_on(h)
            && !(self.admit.back_from.borrow().iter()).any(|b| b.same_session(h))
    }

    fn link_failed_on(&self, h: &PeerHandle) -> bool {
        (self.admit.class.as_ref()).is_some_and(|c| {
            (self.state.class_notes).link_failed_on(c, h.node(), SystemTime::now())
        })
    }

    /// Whether links of this class failed on every chosen peer there is now.
    fn link_failed_everywhere(&self) -> bool {
        let up = self.state.peers.connected();
        let mut chosen = up.iter().filter(|h| self.chosen(h)).peekable();
        chosen.peek().is_some() && chosen.all(|h| self.link_failed_on(h))
    }

    /// Say once per build which peers run an mmrc this one can't work with, and what to
    /// upgrade: their compiles stay here until then.
    fn tell_versions(&self) {
        let st = self.state;
        if !st.cfg().notices_on() {
            return;
        }
        let refused = st.peers.refused();
        if refused.is_empty() || !st.first_telling(self.admit.build.cargo_pid, "versions") {
            return;
        }
        for (host, age) in refused {
            let text = match age {
                crate::protocol::Age::Older => format!(
                    "{host} runs an older mmrc and takes no compiles until it is upgraded \
                     (mmrc farm upgrade {})",
                    crate::farm::book::code_in(&host)
                ),
                crate::protocol::Age::Newer => format!(
                    "{host} runs a newer mmrc and takes no compiles until this machine is \
                     upgraded (cargo install --locked mmrc)"
                ),
                crate::protocol::Age::Same => format!(
                    "{host} runs another mmrc build and takes no compiles until both run the \
                     same one"
                ),
            };
            self.conn.tell(WaitState::Placement { text }, 0);
        }
    }

    /// Say once per build what is off about its placement: a bad `MMRC_LOCAL_COMPILES`, a
    /// `send_to` name that is no member, or no chosen peer connected.
    fn tell_placement(&self) {
        let st = self.state;
        let rules = &self.admit.rules;
        let cfg = st.cfg();
        if !cfg.notices_on() || (rules.is_default() && self.admit.rules_bad.is_none()) {
            return;
        }
        let pid = self.admit.build.cargo_pid;
        let tell = |what: &str, text: String| {
            if st.first_telling(pid, what) {
                self.conn.tell(WaitState::Placement { text }, 0);
            }
        };
        if let Some(v) = &self.admit.rules_bad {
            tell(
                "placement_bad_local",
                format!(
                    "{}={v:?} is not \"all\" or a count. Using local_compiles = {}. Nothing \
                     else changes",
                    crate::placement::LOCAL_ENV,
                    rules.local
                ),
            );
        }
        if rules.send_to.is_some() {
            let hosts: Vec<String> = st.membership.peers().into_iter().map(|p| p.host).collect();
            let known: Vec<Vec<String>> = hosts.iter().map(|h| self.peer_names(h)).collect();
            let unknown = rules.unknown(&known);
            if !unknown.is_empty() {
                tell(
                    "placement_unknown",
                    format!(
                        "send_to names no peer {} (peers: {}); those are skipped",
                        quoted(&unknown),
                        if hosts.is_empty() {
                            "none".into()
                        } else {
                            hosts.join(", ")
                        }
                    ),
                );
            }
        }
        if (rules.local.cap().is_some() || rules.send_to.is_some()) && !rules.wait {
            let up = st.peers.connected();
            if !up.iter().any(|h| self.chosen(h)) {
                tell(
                    "placement_none",
                    "no chosen peer is connected. This build compiles here. `mmrc farm \
                     status` shows the peers"
                        .into(),
                );
            }
        }
    }

    /// A capped request (`local_compiles` = `cap`) whose unit a chosen peer could take: a
    /// local token while fewer than `cap` local compiles hold one, else a chosen peer, else
    /// it waits for either without queueing for a local token (its notices say so). `Err`
    /// with the time waited when no chosen peer could take it any more: then it is placed as
    /// any request. `queued`: how long its request has waited already.
    fn place_capped(
        &self,
        flight: &Flight,
        route: &Route,
        cap: u32,
        queued: Duration,
    ) -> io::Result<Result<Placement, Duration>> {
        enum Got {
            Slot(SlotGuard),
            Peer(PeerHandle, Reservation, Want),
            /// No chosen peer can take it.
            Open,
        }
        let st = self.state;
        let adm = &st.admission;
        let build = &self.admit.build;
        let local = || adm.try_acquire_capped(build, self.admit.predicted, cap);
        if self.conn.draining() {
            self.conn.give_back();
            return Ok(Ok(Placement::Gone));
        }
        if let Some(g) = local() {
            return Ok(Ok(Placement::Local(g)));
        }
        if let Some((h, r, want)) = self.pick_peer(route, false) {
            return Ok(Ok(Placement::Remote(h, r, want)));
        }
        let start = Instant::now();
        let deadline = start + st.opts.queue_timeout.saturating_sub(queued);
        let ticket = adm.parked_ticket(self.admit.predicted, true);
        let waker = ticket.waker();
        let on_dead = waker.clone();
        self.conn.on_dead(Some(Arc::new(move || on_dead.wake())));
        self.conn.send(&ServerMsg::Queued)?;
        flight.leader_queued(true);
        self.conn.waiting(true);
        let peers = match &self.admit.rules.send_to {
            Some(list) => list.join(", "),
            None => "a peer".to_string(),
        };
        let state = WaitState::PeerWait { peers };
        self.conn
            .wait_on(Some(Arc::new(move || Some(state.clone()))));
        let got = Mutex::new(None);
        let give_up = || {
            if self.conn.dead() || adm.cargo_dead(build.cargo_pid) {
                return true;
            }
            let found = if let Some(g) = local() {
                Got::Slot(g)
            } else if let Some((h, r, want)) = self.pick_peer(route, false) {
                Got::Peer(h, r, want)
            } else if !self.could_go_soon(route) {
                Got::Open
            } else {
                st.opts.hooks.count("capacity_wait");
                st.peers.on_capacity(waker.clone());
                return false;
            };
            *got.lock().unwrap_or_else(|e| e.into_inner()) = Some(found);
            true
        };
        let r = if self.conn.drainable(true) {
            ticket.wait_until(&give_up, Some(deadline))
        } else {
            Err(Gone::GaveUp)
        };
        flight.leader_queued(false);
        self.conn.on_dead(None);
        self.conn.wait_on(None);
        self.conn.waiting(false);
        let alive = self.conn.drainable(false) && !self.conn.dead();
        let got = got.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok(match (r, got) {
            (_, Some(Got::Slot(g))) if alive => Ok(Placement::Local(g)),
            (_, Some(Got::Peer(h, r, want))) if alive => Ok(Placement::Remote(h, r, want)),
            (_, Some(Got::Open)) if alive => Err(start.elapsed()),
            (Err(Gone::TimedOut), _) if alive => {
                tracing::warn!(
                    "{} waited for {:?} for a chosen peer: sent to the fallback cap",
                    self.admit.krate,
                    st.opts.queue_timeout
                );
                let _ = self.conn.send_final(&ServerMsg::GiveUp(
                    crate::protocol::GiveUpReason::QueueTimeout,
                ));
                Ok(Placement::Gone)
            }
            _ => {
                if alive && adm.cargo_dead(build.cargo_pid) {
                    self.cargo_gone();
                }
                Ok(Placement::Gone)
            }
        })
    }

    /// A slot (one implicit token) for a compile, telling the wrapper it is `Queued` if it has
    /// to wait (heartbeats keep going): [`Handler::slot_or`] with no alternative. `None` if the
    /// wrapper went away, its cargo died or the daemon drains (see there).
    pub(super) fn slot_guard(&self, flight: Option<&Flight>) -> io::Result<Option<SlotGuard>> {
        // What is over in a moment goes first: its build waits for it.
        let first = self.admit.first || self.admit.predicted <= slots::TRIFLE;
        Ok(match self.slot_or::<()>(flight, first, None, None)? {
            Taken::Slot(g) => Some(g),
            Taken::Alt((), _) | Taken::Gone => None,
        })
    }

    /// A local slot, or `alt`'s alternative to it, whichever comes first. Queued per build,
    /// predicted to need what the request's class needs, and raised once `flight` has a
    /// follower; `boost` raises it at once (a leader back from a peer keeps its precedence).
    /// Waiting, the wrapper is told `Queued` (heartbeats keep going); `alt` is looked for up
    /// front and at each wake of the ticket, which its `rearm` arranges (no timer). `Gone` if
    /// the wrapper went away meanwhile (it leaves the queue then), if its cargo died (it was
    /// told `GiveUp(CargoGone)`), or if the daemon is draining: the wrapper was told
    /// `GiveUp(Restarting)` and resubmits to the next daemon. Past `queue_timeout`, less the
    /// time its request was `queued` already, it goes to the cap (`GiveUp(QueueTimeout)`,
    /// The safety net). `queued` is `Some` for the leader of `flight`: while it
    /// waits, the flight's queue clock runs, which its followers are charged; `None` for any
    /// other request (a rerun's `flight` only raises its ticket).
    fn slot_or<T>(
        &self,
        flight: Option<&Flight>,
        boost: bool,
        alt: Option<Alternative<'_, T>>,
        queued: Option<Duration>,
    ) -> io::Result<Taken<T>> {
        if self.conn.draining() {
            self.conn.give_back();
            return Ok(Taken::Gone);
        }
        let st = self.state;
        let adm = &st.admission;
        let budget = st
            .opts
            .queue_timeout
            .saturating_sub(queued.unwrap_or_default());
        let deadline = Instant::now() + budget;
        // Its followers are charged while it waits.
        let clock = flight.filter(|_| queued.is_some());
        let (build, predicted) = (&self.admit.build, self.admit.predicted);
        if adm.cargo_dead(build.cargo_pid) {
            self.cargo_gone();
            return Ok(Taken::Gone);
        }
        if self.admit.borrowed {
            // Under admitted work's grant: never queued behind its own ancestor.
            // Held back by memory: a legitimate wait, as in the queue, with
            // the queue's safety net and drain hand-back.
            let waiting = std::cell::Cell::new(false);
            let g = if self.conn.drainable(true) {
                adm.borrow(
                    build,
                    predicted,
                    self.admit.used,
                    self.admit.lender,
                    &|| self.conn.dead(),
                    Some(deadline),
                    &|on: WaitOn| {
                        if !waiting.get() {
                            let _ = self.conn.send(&ServerMsg::Queued);
                            self.conn.waiting(true);
                            waiting.set(true);
                            if let Some(f) = clock {
                                f.leader_queued(true);
                            }
                        }
                        // Notices say what holds it back, as last sampled.
                        let state = match on {
                            WaitOn::Memory { need, headroom, .. } => memory_state(need, headroom),
                            WaitOn::Drive { free, running } => slots::drive_state(free, running),
                            WaitOn::Tokens => return,
                        };
                        self.conn
                            .wait_on(Some(Arc::new(move || Some(state.clone()))));
                    },
                )
            } else {
                Err(Gone::GaveUp)
            };
            if waiting.get() {
                self.conn.wait_on(None);
                self.conn.waiting(false);
                if let Some(f) = clock {
                    f.leader_queued(false);
                }
            }
            let alive = self.conn.drainable(false);
            return Ok(self.waited(g, alive, None));
        }
        if let Some(g) = adm.try_acquire_using(Kind::Local, build, predicted, self.admit.used) {
            return Ok(Taken::Slot(g));
        }
        if let Some(t) = alt.as_ref().and_then(|a| (a.take)()) {
            return Ok(Taken::Alt(t, None));
        }
        let queued_at = Instant::now();
        let tail = (self.admit.class.as_ref()).and_then(|c| st.compile_times.tail(c));
        let rank = tail.map_or(0, |t| {
            u64::try_from(t.as_millis()).unwrap_or(u64::MAX).max(1)
        });
        let mut ticket =
            adm.ticket_ranked(Kind::Local, build.clone(), predicted, self.admit.used, rank);
        ticket.set_label(&self.admit.krate);
        self.admit.ticket.set(Some(ticket.id()));
        if let Some(a) = &alt {
            a.queued.set(true);
        }
        if boost {
            ticket.booster().boost();
        }
        if self.goes_first() {
            ticket.prefer(rank);
        }
        if let Some(f) = flight {
            f.set_booster(ticket.booster());
        }
        // At its place in the queue; one admitted already didn't wait.
        let raw_wait = (self.queue_wait().1).filter(|w| !w.is_zero());
        self.conn.send(&ServerMsg::Queued)?;
        tracing::debug!(krate = %self.admit.krate, "queued for a slot");
        if let Some(f) = clock {
            f.leader_queued(true);
        }
        self.conn.waiting(true);
        self.conn.wait_on(Some(Arc::new(ticket.wait_state())));
        let waker = ticket.waker();
        let on_dead = waker.clone();
        self.conn.on_dead(Some(Arc::new(move || on_dead.wake())));
        let taken = Mutex::new(None);
        // Each wake (and the check up front) looks for the alternative; not finding it, it
        // arranges the next wake (a wake is used up).
        let give_up = || {
            if self.conn.dead() {
                return true;
            }
            let Some(a) = &alt else {
                return false;
            };
            if Instant::now() >= deadline {
                a.overdue.set(true);
            }
            match (a.take)() {
                Some(t) => {
                    *taken.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                    true
                }
                None => {
                    (a.rearm)(&waker);
                    false
                }
            }
        };
        // Queued: a drain hands this request back (and wakes the ticket through `on_dead`).
        let g = if self.conn.drainable(true) {
            ticket.wait_keeping(&give_up, Some(deadline))
        } else {
            Err(Gone::GaveUp)
        };
        if let Some(f) = clock {
            f.leader_queued(false);
        }
        self.conn.on_dead(None);
        self.conn.wait_on(None);
        self.conn.waiting(false);
        let alive = self.conn.drainable(false) && !self.conn.dead();
        self.admit.ticket.set(None);
        tracing::debug!(krate = %self.admit.krate, admitted = g.is_ok(), alive, "left the queue");
        if let (Ok(_), Some(raw)) = (&g, raw_wait) {
            let waited = queued_at.elapsed();
            observed(st, &self.admit.krate, Estimate::QueueWait, raw, waited);
        }
        let taken = taken.into_inner().unwrap_or_else(|e| e.into_inner());
        Ok(match self.waited(g, alive, taken) {
            Taken::Alt(t, _) => Taken::Alt(t, Some(ticket)),
            other => other,
        })
    }

    /// The end of a wait for a slot (queued, or borrowed and held back by memory): the slot if
    /// the connection is still `alive` (not drained); the alternative `taken` if that ended the
    /// wait; else tell the wrapper why not, if it is still there to hear it.
    fn waited<T>(&self, g: Result<SlotGuard, Gone>, alive: bool, taken: Option<T>) -> Taken<T> {
        match g {
            Ok(g) if alive => Taken::Slot(g),
            Err(Gone::GaveUp) if alive => taken.map_or(Taken::Gone, |t| Taken::Alt(t, None)),
            Err(Gone::Cancelled) if alive => {
                self.cargo_gone();
                Taken::Gone
            }
            Err(Gone::TimedOut) if alive => {
                tracing::warn!(
                    "{} waited for {:?}: sent to the fallback cap",
                    self.admit.krate,
                    self.state.opts.queue_timeout
                );
                let _ = self.conn.send_final(&ServerMsg::GiveUp(
                    crate::protocol::GiveUpReason::QueueTimeout,
                ));
                Taken::Gone
            }
            _ => Taken::Gone,
        }
    }

    /// This connection's view of the leader's manifest: the full key it computes from the `.d`
    /// its rustc wrote (a `.d` older than `started` is a previous build's), for followers to
    /// compare against.
    fn own_view(&self, unit: &Unit, store_root: &Path, started: &Stamp) -> Option<LeaderView> {
        let roots = &unit.roots;
        let manifest = read_manifest(&unit.args, roots, started)?;
        if ingest::mentions_target(&manifest, &ingest::needles(roots)) {
            // Describes only these roots: nobody else can verify against it.
            return None;
        }
        let key = key::full_key(&unit.prekey, &manifest, &unit.env, &self.state.hc, roots).ok()?;
        Some(LeaderView {
            manifest,
            key,
            store_root: store_root.to_path_buf(),
            started: started.clone(),
        })
    }

    /// The outcome of a compile started at `started` whose result was not stored.
    fn unstored(&self, unit: &Unit, started: &Stamp) -> Outcome {
        let sources = ingest::sources(&unit.args, started);
        let externs = unit.args.externs.iter().filter_map(|e| e.path.as_deref());
        let edited = ingest::any_changed_since(&sources, started)
            || externs
                .into_iter()
                .any(|f| ingest::extern_changed_since(f, started))
            || self.prekey_now(unit).is_some_and(|k| k != unit.prekey);
        Outcome::Unstored { edited }
    }

    /// `unit`'s pre-key from its sources as they are now (`None`: it can't be keyed).
    pub(super) fn prekey_now(&self, unit: &Unit) -> Option<crate::Digest> {
        let st = self.state;
        key::prekey(
            &unit.tc,
            &unit.args,
            &unit.env,
            &st.cfg().env_extra,
            unit.tools.len() > 1,
            &st.hc,
            &st.link,
        )
        .ok()
    }

    /// A compile's [`Stamp`]: taken in the unit's target dir and, when that is on another
    /// device, in `<dir>/stamps` too ([`Stamp::and_in`]); without a target dir, in
    /// `<dir>/stamps`.
    fn stamp(&self, unit: &Unit) -> Stamp {
        let stamps = self.state.paths.dir.join("stamps");
        match &unit.roots.target {
            Some(t) => Stamp::begin(t).and_in(&stamps),
            None => Stamp::begin(&stamps),
        }
    }

    /// The wrapper compiles under `slot` (`RunLocal{cache: true}`), and the result is stored
    /// for everyone.
    pub fn lead_local(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        slot: SlotGuard,
    ) -> anyhow::Result<()> {
        self.compile_here(unit, store, lease, slot, &[]).map(drop)
    }

    /// [`Handler::lead_local`], giving rustc's exit code (`None`: the wrapper went away first).
    /// `published`: the stderr lines a remote leader that fell back here gave the flight and
    /// the wrapper already (through its rmeta's): this rustc's own, while they repeat those in
    /// order, are not given the flight again.
    fn compile_here(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        slot: SlotGuard,
        published: &[Vec<u8>],
    ) -> anyhow::Result<Option<i32>> {
        let st = self.state;
        let flight = lease.flight().clone();
        let mut slot = self.run_slot(slot);
        // rustc's codegen threads draw on the FIFO the slot's token came from.
        let mut jobserver = slot.jobserver_auth();
        // This daemon's own next mmrc is one large crate, and until it is in, the farm may not
        // have this machine: it keeps its priority and its cargo's codegen threads, instead of
        // the ones the pool has left (one, on a busy machine: 12 minutes in place of 3).
        let ours = crate::farm::upgrade_exchange::builds_us(self.admit.build.cargo_pid);
        if ours {
            jobserver = None;
        }
        // Floor for the compile's start: inputs changed at or after it may differ from what
        // rustc read. Taken right before `RunLocal`, in the unit's target dir.
        let stamp = self.stamp(unit);
        // A remote leader that fell back here published its peer's rmeta already (what this
        // rustc writes too, with one thread: `crate::dev`): not again, so nobody prints its line
        // twice.
        let rmeta_published = flight.rmeta().is_some();
        // Off its build's critical path: the compiles on it come first.
        if let Some(p) = self.peer.as_ref().filter(|_| !ours) {
            let slack = self.slack().is_some() && !self.critical();
            lower_priority(p, if slack { SLACK_NICE } else { COMPILE_NICE });
        }
        let began = Instant::now();
        self.conn.send_final(&ServerMsg::RunLocal {
            cache: true,
            jobserver,
        })?;
        st.stats.local_cached.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(target_dir = ?unit.roots.target, "leader: compiles");
        let store_root = st.stores.store_root(unit.roots.target.as_deref());
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        // How many of `published` this rustc has repeated so far; `None` once it differs.
        let mut repeated = Some(0);
        let key = *lease.key();
        let watching = |pid| LeaderWatch {
            liveness: &st.liveness,
            id: st.liveness.watch(pid, Arc::downgrade(&flight), key),
        };
        // Its wrapper until it says `Started`: stopped before that (its build's Ctrl-Z), it is
        // demoted too, or followers in other builds would wait until that build goes on.
        let mut watch = (self.peer.as_ref())
            .filter(|p| p.start.is_some())
            .map(|p| watching(p.pid));
        let mut rustc_watched = false;
        let mut threaded = false;
        loop {
            // EOF or garbage before `Exit`: the lease drops, its followers elect a new leader
            // (and a slot whose rustc runs on waits for it: `RunSlot`).
            let msg = self.conn.read()?;
            self.run_frame(&mut slot, &msg);
            match msg {
                ClientMsg::Started { threaded: t, .. } => {
                    threaded = t;
                    tracing::debug!(
                        target_dir = ?unit.roots.target,
                        rustc = ?slot.rustc(),
                        "leader: Started"
                    );
                    // Its rustc (vetted, bound to the slot) is watched for being stopped and
                    // for CPU progress: a stalled one is demoted. What liveness
                    // samples is also what followers' notices say.
                    if !rustc_watched {
                        drop(watch.take());
                        watch = slot.rustc().map(watching);
                        rustc_watched = watch.is_some();
                    }
                }
                ClientMsg::Stdout(b) => {
                    stdout.extend_from_slice(&b);
                    flight.push_stdout(b);
                }
                ClientMsg::Stderr(line) => {
                    stderr.extend_from_slice(&line);
                    // The peer published it already: kept for the entry only.
                    let again = repeated.is_some_and(|n| published.get(n) == Some(&line));
                    repeated = repeated.filter(|_| again).map(|n| n + 1);
                    if is_artifact_line(&line).is_some_and(|(_, emit)| emit == "dep-info")
                        && !flight.has_leader_view()
                        && let Some(v) = self.own_view(unit, &store_root, &stamp)
                    {
                        // The `.d` is written: followers verify against it now, not at the
                        // rmeta.
                        flight.publish_view(v);
                    }
                    if let Some((p, emit)) = is_artifact_line(&line)
                        && emit == "metadata"
                    {
                        if rmeta_published {
                            // Kept for the entry once, above (its hits replay it); the
                            // flight and the wrapper had it from the peer.
                            continue;
                        }
                        // rustc wrote the `.d` before the rmeta: publish our view first
                        // (unless it was published with the `.d`).
                        if !flight.has_leader_view()
                            && let Some(v) = self.own_view(unit, &store_root, &stamp)
                        {
                            if threaded {
                                flight.publish_view(v);
                            } else {
                                flight.set_leader_view(v);
                            }
                        }
                        let rmeta = unit.args.cwd.join(p);
                        if crate::daemon::prefetch::feeds_others(&unit.args) {
                            let cargo = self.admit.build.cargo_pid;
                            st.prefetch.rmeta_written(cargo, store, &rmeta);
                        }
                        // Followers get one only this compile can write with the rest, at its
                        // end: should it be lost, theirs would not be written again.
                        if !threaded {
                            flight.set_rmeta(rmeta, crate::key::srcs_of(&unit.args.argv));
                            tracing::debug!(
                                target_dir = ?unit.roots.target,
                                "leader: rmeta published"
                            );
                        }
                    }
                    if again {
                        continue;
                    }
                    flight.push_stderr(line);
                }
                ClientMsg::Exit { code, .. } => {
                    tracing::debug!(target_dir = ?unit.roots.target, code, "leader: Exit");
                    // rustc is gone: its codegen tokens are back (or lost, and refilled in a new
                    // epoch). Its implicit token stays with the slot through ingest, which
                    // liveness doesn't judge (`stall` does).
                    drop(watch.take());
                    self.conn.set_beating(true);
                    // Exited first: listing and stamping the outputs can hang on a sick volume,
                    // and followers must still see this leader as stuck then.
                    let rustc = began.elapsed();
                    if code == 0 {
                        flight.set_leader_compile(rustc);
                    }
                    flight.leader_exited(code);
                    let outputs = ingest::all_outputs(&unit.args, &stamp);
                    let stamps = ingest::fingerprint(&outputs);
                    flight.set_leader_outputs(stamps.clone());
                    if code == 0
                        && let Some(c) = &self.admit.class
                    {
                        if let Some(raw) = st.compile_times.expected(c) {
                            observed(st, &self.admit.krate, Estimate::Compile, raw, rustc);
                        }
                        st.compile_times.record(c, rustc);
                    }
                    let outcome = if code == 0 {
                        st.opts.hooks.fire(HookPoint::BeforeIngest);
                        let progress = || flight.leader_progress();
                        let ingested = if st.stores.store_has_room(store) {
                            let ran = Ran {
                                remote: None,
                                rustc,
                            };
                            let r = ingest(
                                st, store, unit, &stamp, &stamps, &stdout, &stderr, &progress, ran,
                            );
                            st.stores.after_store_write(store);
                            r
                        } else {
                            // Volume below the free-space floor: being evicted; store nothing.
                            st.stats.store_no_room.fetch_add(1, Ordering::Relaxed);
                            Ok(None)
                        };
                        match ingested {
                            Ok(Some(ing)) => {
                                if let Some(c) = &self.admit.class {
                                    st.class_notes.record_hint(c, hint_of(&ing.manifest, unit));
                                }
                                if crate::daemon::prefetch::feeds_others(&unit.args) {
                                    st.prefetch.finished(
                                        self.admit.build.cargo_pid,
                                        store,
                                        &ing.entry_key,
                                        &unit.roots,
                                    );
                                }
                                // Its output names its own roots: a peer's would name the
                                // peer's scratch dir there.
                                let now = SystemTime::now();
                                if let Some(c) = &self.admit.class {
                                    st.class_notes.compiled_here(c, ing.outputs_bound, now);
                                }
                                if ing.outputs_bound {
                                    st.bound_crate(unit, ing.cause.clone());
                                    st.class_notes.keep_prekey(&unit.prekey, now);
                                    st.class_notes.roots_bound(&unit.prekey, now);
                                }
                                flight.set_leader_view(LeaderView {
                                    manifest: ing.manifest,
                                    key: ing.key,
                                    store_root: store_root.clone(),
                                    started: stamp.clone(),
                                });
                                Outcome::Success {
                                    entry_key: ing.entry_key,
                                }
                            }
                            // Racy edit or store trouble: the outputs are only in our dir.
                            Ok(None) => self.unstored(unit, &stamp),
                            Err(e) => {
                                crate::log::limited("ingest", |n| {
                                    tracing::error!("ingest: {e:#}{}", crate::log::more(n))
                                });
                                Outcome::Unstored { edited: false }
                            }
                        }
                    } else if code == COMPILE_ERROR {
                        // Followers that weren't given the rmeta verify against the `.d`
                        // this rustc wrote (if any) before taking this failure as theirs.
                        if let Some(v) = self.own_view(unit, &store_root, &stamp) {
                            flight.set_leader_view(v);
                        }
                        Outcome::Failed { code }
                    } else if st.admission.cargo_dead(self.admit.build.cargo_pid) {
                        // Its cargo died and the daemon stopped its rustc: a fault of this
                        // request, not of the compile.
                        Outcome::Abandoned
                    } else {
                        // Crashed (an ICE, a stack overflow) or killed (OOM): nothing to share,
                        // and it may well crash the same way again.
                        Outcome::Crashed { code }
                    };
                    // Retired and published in one step: from here a request finds the
                    // stored entry or leads anew; it cannot follow this flight.
                    lease.finish(outcome);
                    drop(slot);
                    st.opts.hooks.fire(HookPoint::AfterRetire);
                    let _ = self.conn.send_final(&ServerMsg::IngestAck);
                    return Ok(Some(code));
                }
                ClientMsg::Request(_)
                | ClientMsg::Control(_)
                | ClientMsg::Peer(_)
                | ClientMsg::Admit(_)
                | ClientMsg::ScriptLookup { .. }
                | ClientMsg::ScriptStore { .. }
                | ClientMsg::Run(_)
                | ClientMsg::Stdin(_) => {
                    anyhow::bail!("unexpected frame from a leader")
                }
            }
        }
    }
}

impl Handler<'_> {
    /// The unit compiles on `peer` (one of whose serve slots `r` holds): the wrapper is told
    /// `Remote{host}` and waits (heartbeats flowing) while the job runs. Its rmeta, once the
    /// peer streams it, goes to the leader's rmeta path, the flight and the wrapper; all other
    /// output waits for the end. On success the outputs are restored from the local store into
    /// the target dir and stored as a remote entry; on any failure the unit compiles here, the
    /// failure counted under its one reason. `LocalOnly` compiles here too, not counted as a
    /// fallback. A peer that was busy or lost, or lacks too much to send, says nothing of the
    /// unit: the lease goes back in `retry` and the unit is placed again, on any machine
    /// ([`BACK_MAX`] times; under a rule or a cap that keeps compiles off this machine, after a
    /// busy peer, as often as it takes).
    #[allow(clippy::too_many_arguments)]
    pub fn lead_remote(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        peer: PeerHandle,
        r: Reservation,
        want: &Want,
        queued: Option<Ticket>,
        retry: &mut Retry,
    ) -> anyhow::Result<()> {
        let speculative = queued.is_some();
        let st = self.state;
        let _away = st.admission.sending(&self.admit.build);
        let flight = lease.flight().clone();
        self.conn.send(&ServerMsg::Remote {
            host: peer.host().to_string(),
        })?;
        self.conn.waiting(true);
        // Notices while it runs there (and followers' name the peer).
        let received = self.remote_notices(peer.host());
        flight.set_leader_peer(Some(peer.host()));
        if !st.opts.hooks.no_ahead() {
            (st.prefetch).working(
                self.admit.build.cargo_pid,
                &peer,
                crate::daemon::prefetch::links_for_ahead(&unit.args),
            );
        }
        // A remote lead's start floor, as a local one's.
        let stamp = self.stamp(unit);
        let began = Instant::now();
        let estimate = if speculative {
            self.copy_estimate(&peer)
        } else {
            None
        };
        let moves = self.expected_moves();
        let (finish, worth) = self.expect_on(&peer, moves);
        let raw_finish = finish.map(|f| f.time);
        let raw_link = finish.zip(self.raw_expected()).map(|(f, e)| {
            f.time
                .saturating_sub(e.mul_f64(peer.costs().speed(Instant::now())))
        });
        let sending = Sending::enter(
            &peer.uplink(),
            worth,
            moves.up,
            peer.per_byte(),
            peer.node(),
        );
        r.sending(moves.up > SMALL);
        let slot_wait = peer.slot_wait(st.compile_times.average(), true);
        // Under a rule or a cap it goes there however long that takes.
        let kept_off = self.admit.rules.wait || self.admit.rules.local.cap().is_some();
        let mut sink = RemoteLead {
            st,
            cargo_pid: self.admit.build.cargo_pid,
            conn: &self.conn,
            flight: &flight,
            unit,
            store_root: st.stores.store_root(unit.roots.target.as_deref()),
            stamp: stamp.clone(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            rmeta_line: None,
            sent: 0,
            wrote_rmeta: None,
            guessed: None,
            class_hint: None,
            job: None,
            hint_left_out: false,
            own_env: false,
            failed: None,
            ready: None,
            exited: None,
            moved: 0,
            plain: 0,
            received,
            bringing: None,
            reservation: Some(r),
            timing: None,
            route: None,
            queued,
            local_slot: None,
            peer: &peer,
            estimate,
            sent_at: began,
            plain_out: 0,
            sending,
            waited: Duration::ZERO,
            slot_wait,
            queued_there: Duration::ZERO,
            looked: began,
            broke: false,
            not_worth: false,
            unsettled: job_client::hides_macros(&unit.args)
                && !(self.admit.class.as_ref()).is_some_and(|c| st.class_notes.hint(c).is_some()),
            bound: kept_off || st.opts.hooks.always_send(),
            here: self
                .expected()
                .unwrap_or_else(|| st.compile_times.typical()),
            usual: self
                .raw_expected()
                .unwrap_or_else(|| st.compile_times.typical()),
            moves,
            lacked: None,
            build: self.admit.build.clone(),
            predicted: self.admit.predicted,
        };
        // The outputs' blobs stay held until their entry is stored.
        let mut held = store.pending(&[]);
        let result = self.run_on_peer(unit, store, &mut held, &peer, want, &mut sink);
        let result = match result {
            RemoteResult::Cancelled if sink.not_worth => RemoteResult::NotWorth,
            r => r,
        };
        // A speculative copy that finished first is the result: its place in the local
        // queue goes.
        let local_slot = sink.local_slot.take();
        drop(sink.queued.take());
        if let (Some(b), Some(route)) = (sink.bringing, sink.route) {
            let given_up = matches!(result, RemoteResult::Cancelled) && local_slot.is_some();
            if given_up || matches!(result, RemoteResult::Success { .. }) {
                peer.came_back(route, b.got, b.since.elapsed(), given_up);
            }
        }
        if speculative {
            let counter = match (&result, &local_slot) {
                (RemoteResult::Success { .. }, _) => &st.stats.speculative_won,
                _ => &st.stats.speculative_lost,
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        // The remote wait is over. Compiled there: its closing line has the final byte count;
        // else the wrapper's says it did not finish.
        if let RemoteResult::Success { .. } = &result {
            if let Some(c) = self.admit.class.as_ref().filter(|_| sink.own_env) {
                st.class_notes.own_env_fine(c, &unit.prekey);
            }
            self.conn.close_wait(crate::notice::WaitState::Remote {
                peer: peer.host().to_string(),
                bytes_received: sink.received.load(Ordering::Relaxed),
            });
        } else {
            self.conn.wait_on(None);
        }
        flight.set_leader_peer(None);
        drop(sink.reservation.take());
        let result = match result {
            RemoteResult::Success { outputs } => {
                let timed = sink.ready.zip(sink.exited).map(|(r, e)| e - r);
                // Its compile on this machine's terms: its class's time here, else its time
                // there at the peer's speed, else its time there.
                let local = timed.map(|compile| {
                    (self.admit.class.as_ref())
                        .and_then(|c| st.compile_times.expected(c))
                        .or_else(|| peer.costs().as_here(compile, Instant::now()))
                        .unwrap_or(compile)
                });
                if let Some(compile) = timed {
                    let class = self.admit.class.as_ref();
                    let times = &st.compile_times;
                    let krate = &self.admit.krate;
                    // Its wait for a slot there is no cost of the link or the peer's compiles.
                    let took = began.elapsed().saturating_sub(sink.queued_there);
                    // One whose session broke took the wait for a new one too: neither its time
                    // nor its compile there tells what the next job takes.
                    if !sink.broke
                        && let Some(raw) = raw_finish
                    {
                        observed(st, krate, Estimate::PeerFinish, raw, took);
                    }
                    if !sink.broke
                        && let Some(raw) = raw_link
                    {
                        let link = took.saturating_sub(compile);
                        observed(st, krate, Estimate::LinkCost, raw, link);
                    }
                    st.tuning.observe_bytes(sink.plain);
                    let phases = sink.timing.as_ref().map(|t| &t.phases);
                    peer.record_job(
                        crate::remote::peers::JobSample {
                            overhead: took.saturating_sub(compile + sink.waited),
                            bytes: sink.moved,
                            compile,
                            here: class.and_then(|c| times.measured(c)),
                            moving: (sink.sending.speed()).zip(phases.map(|p| p.shipped)).map(
                                |(rate, sent)| (sent, Duration::from_secs_f64(sent as f64 / rate)),
                            ),
                            packed: phases.map(|p| (p.shipped_plain, p.shipped)),
                            broke: sink.broke,
                        },
                        sink.route,
                    );
                    if let Some(c) = class {
                        times.record_bytes(c, sink.plain);
                        times.record_out_bytes(c, sink.plain_out);
                        // Times here only: a class never compiled here gets the peer's time
                        // at its measured speed.
                        if !sink.broke
                            && times.measured(c).is_none()
                            && let Some(here) = peer.costs().as_here(compile, Instant::now())
                        {
                            times.record_from_peer(c, here);
                        }
                    }
                }
                let streamed = sink.wrote_rmeta.clone();
                let progress = || self.conn.progress();
                let restoring = Instant::now();
                match restore_outputs(
                    store,
                    &st.hc,
                    unit,
                    &outputs,
                    streamed.as_deref(),
                    &progress,
                ) {
                    Ok(paths) => {
                        let mut timing = sink.timing.take();
                        if let Some(t) = &mut timing {
                            t.restore = restoring.elapsed();
                        }
                        let (sending, receiving) = (timing.as_ref())
                            .map(|t| (t.phases.sending, t.phases.receive))
                            .unwrap_or_default();
                        let saved = local.map_or(0, |l| {
                            crate::daemon::saved::remote(l, sending, receiving, began.elapsed())
                        });
                        let (stdout, mut stderr) = (sink.stdout, sink.stderr);
                        // Sent already, with the rmeta.
                        let rest = stderr.split_off(sink.sent.min(stderr.len()));
                        return self.remote_done(
                            unit,
                            store,
                            lease,
                            &peer,
                            &stamp,
                            RemoteOut {
                                paths,
                                blobs: (outputs.iter())
                                    .map(|o| (PathBuf::from(&o.path), o.digest))
                                    .collect(),
                                stdout,
                                sent: stderr,
                                rest,
                                rustc: local,
                                saved,
                                timing,
                            },
                        );
                    }
                    Err(e) => RemoteResult::Failed(
                        FallbackReason::Transfer,
                        format!("restoring the peer's outputs: {e:#}"),
                    ),
                }
            }
            other => other,
        };
        // Not stored: nothing to hold for.
        drop(held);
        // The same job failing so again compiles here: a rerun of an unchanged unit after its
        // errors came from a peer gets this machine's own.
        if let RemoteResult::Failed(FallbackReason::Exit, _) = &result
            && let Some(code) = sink.compile_error()
            && sink.job.is_none_or(|j| st.class_notes.first_error(&j))
        {
            let (stdout, mut stderr, sent) = (
                std::mem::take(&mut sink.stdout),
                std::mem::take(&mut sink.stderr),
                sink.sent,
            );
            drop(sink);
            let rest = stderr.split_off(sent.min(stderr.len()));
            return self.remote_failed(lease, &peer, &stdout, rest, code);
        }
        if let (Some(b), Some(c)) = (sink.lacked, &self.admit.class)
            && (matches!(result, RemoteResult::NotWorth) || local_slot.is_some())
        {
            st.compile_times.too_heavy(c, b);
        }
        let first_error = sink.first_error();
        let (guessed, class_hint) = (sink.guessed, sink.class_hint);
        let own_env = sink.own_env;
        let link_failed = sink.link_failed();
        // What the wrapper and the flight have of its output already.
        let published = sink.stderr[..sink.sent.min(sink.stderr.len())].to_vec();
        let nothing_out = published.is_empty() && sink.wrote_rmeta.is_none();
        drop(sink);
        let lost = matches!(
            &result,
            RemoteResult::Failed(
                FallbackReason::Connect | FallbackReason::Silence | FallbackReason::Transfer,
                _
            )
        );
        match &result {
            RemoteResult::Failed(FallbackReason::Connect, _) => peer.no_job_session(),
            _ if lost => peer.lost_job(),
            _ => {}
        }
        let waits = matches!(result, RemoteResult::Busy) || (lost && retry.lost < LOST_MAX);
        if kept_off && nothing_out && local_slot.is_none() && waits {
            if lost {
                retry.lost += 1;
                peer.record(PeerEvent::Fallback);
            } else {
                st.stats.remote_busy.fetch_add(1, Ordering::Relaxed);
                peer.refused_busy();
            }
            tracing::debug!(
                "{}: {} on {}: placed again, as it is kept off this machine",
                self.admit.krate,
                result.word(),
                peer.host()
            );
            self.conn.waiting(false);
            retry.lease = Some(lease);
            return Ok(());
        }
        // Nothing of it is out yet and nothing was learned of the unit: any machine may take
        // it, this one as soon as it has a slot, another as soon as it has room. Not the same
        // peer again while its session lasts, unless it was only busy.
        let word = result.word();
        let again = nothing_out
            && local_slot.is_none()
            && !kept_off
            && self.admit.came_back.get() < BACK_MAX
            && (lost || matches!(result, RemoteResult::Busy | RemoteResult::NotWorth));
        if again && !matches!(result, RemoteResult::Busy) {
            self.admit.back_from.borrow_mut().push(peer.clone());
        }
        // A compile that failed on the peer without this unit's own manifest, if
        // it then succeeds here, read something the guess didn't ship.
        let mut unshipped = None;
        let own_env_failed = own_env
            && matches!(
                &result,
                RemoteResult::Failed(FallbackReason::Exit | FallbackReason::Scan, _)
            );
        match result {
            // A speculative copy that lost (the local copy took its slot, the peer needed its
            // slot back, or it failed): the local copy is the result.
            RemoteResult::Failed(reason, text) if speculative => {
                tracing::debug!(
                    "{}: speculative copy on {} ended ({}): {text}",
                    self.admit.krate,
                    peer.host(),
                    reason.as_str()
                );
            }
            RemoteResult::Failed(reason, mut text) => {
                // Where this machine's rustc would succeed, the peer's error says what differs.
                if reason == FallbackReason::Exit {
                    if let Some(e) = first_error {
                        text = format!("{text}: {e}");
                    }
                    unshipped = guessed.map(|_| class_hint);
                }
                // Its result failed the checks there: the same unit would fail them again.
                if reason == FallbackReason::Scan {
                    st.class_notes.keep_prekey(&unit.prekey, SystemTime::now());
                }
                // Its output names the peer's own paths (a path compiled in as a string, such as
                // `env!("CARGO_MANIFEST_DIR")`): it would every time.
                if reason == FallbackReason::Scan
                    && text.ends_with(crate::remote::job_server::NAMES_SCRATCH)
                    && let Some(c) = &self.admit.class
                {
                    st.class_notes.named_scratch(c, SystemTime::now());
                    // So it does with this machine's own paths in its variables too.
                    if own_env {
                        (st.class_notes).own_env_failed(c, &unit.prekey, SystemTime::now());
                    }
                }
                st.stats.remote_fallback(reason);
                peer.record(PeerEvent::Fallback);
                let told = job_client::told_reason(reason, &text);
                self.peer_fell_back(peer.host(), told, began.elapsed());
                crate::log::limited_for("remote_fallback", reason.as_str(), |n| {
                    tracing::warn!(
                        "a remote compile on {} failed ({}), {}: {text}{}",
                        peer.host(),
                        reason.as_str(),
                        if again {
                            "placed again"
                        } else {
                            "compiling here"
                        },
                        crate::log::more(n)
                    )
                });
            }
            RemoteResult::Busy => {
                st.stats.remote_busy.fetch_add(1, Ordering::Relaxed);
                peer.refused_busy();
            }
            RemoteResult::NotWorth => {
                st.stats.remote_not_worth.fetch_add(1, Ordering::Relaxed);
            }
            // The local copy of a speculative job took its slot, or a job still sending was
            // taken back: it compiles here.
            RemoteResult::Cancelled if local_slot.is_some() => {
                tracing::debug!(
                    "{}: compiles here, its copy on {} cancelled",
                    self.admit.krate,
                    peer.host()
                );
            }
            // The wrapper or its cargo is gone: nobody to compile for (followers run
            // themselves once the lease drops).
            RemoteResult::Cancelled => {
                if st.admission.cargo_dead(self.admit.build.cargo_pid) {
                    self.cargo_gone();
                }
                return Ok(());
            }
            RemoteResult::LocalOnly | RemoteResult::Success { .. } => {}
        }
        self.conn.waiting(false);
        if again {
            tracing::debug!(
                "{}: {word} on {}: placed again",
                self.admit.krate,
                peer.host()
            );
            self.admit.came_back.set(self.admit.came_back.get() + 1);
            retry.lease = Some(lease);
            return Ok(());
        }
        self.conn.kept(Some(kept(
            "came back",
            format!("it came back from {} ({word})", peer.host()),
        )));
        // Here, under a local slot (`Queued` if it waits, ahead of those queued since it was
        // placed); `compile_here` sends `RunLocal`. Its queue budget starts afresh,
        // deliberately: it was placed, not queued, while the peer had it, and this happens
        // once per request, so nothing stacks.
        let slot = match local_slot {
            Some(g) => g,
            None => match self.slot_or::<()>(Some(&flight), true, None, Some(Duration::ZERO))? {
                Taken::Slot(g) => g,
                Taken::Alt((), _) | Taken::Gone => return Ok(()),
            },
        };
        let code = self.compile_here(unit, store, lease, slot, &published)?;
        // Without its own manifest it may have lacked a file: that says nothing of its paths.
        if code == Some(0)
            && own_env_failed
            && unshipped.is_none()
            && !link_failed
            && let Some(c) = &self.admit.class
        {
            let (notes, now) = (&st.class_notes, SystemTime::now());
            match crate::remote::alias::takes(&unit.args) {
                true => notes.own_env_doubted(c, &unit.prekey, now),
                // A library may look for a file by them, and would each time.
                false => notes.own_env_failed(c, &unit.prekey, now),
            }
        } else if code == Some(0)
            && let (Some(had), Some(c)) = (unshipped, &self.admit.class)
        {
            st.class_notes
                .failed_unshipped_here(c, had, SystemTime::now());
        }
        if code == Some(0)
            && link_failed
            && let Some(c) = &self.admit.class
        {
            st.class_notes
                .link_failed_there(c, peer.node(), SystemTime::now());
            st.class_notes.keep_prekey(&unit.prekey, SystemTime::now());
        }
        Ok(())
    }

    /// Prepare `unit`'s job for `peer` and run it, streaming into `sink`.
    fn run_on_peer(
        &self,
        unit: &Unit,
        store: &Store,
        held: &mut PendingGuard<'_>,
        peer: &PeerHandle,
        want: &Want,
        sink: &mut RemoteLead<'_>,
    ) -> RemoteResult {
        let st = self.state;
        if peer.ensure(want) != ToolchainState::Ready {
            let why = format!("{} no longer has the toolchain", peer.host());
            return RemoteResult::Failed(FallbackReason::Toolchain, why);
        }
        let cfg = st.cfg();
        let cross = want.cross_job();
        let link = if unit.args.links_executable() {
            crate::remote::platform::current().link_identity(&unit.env)
        } else {
            None
        };
        let manifest = store.manifests(&unit.prekey).into_iter().next();
        // Without this pre-key's manifest, what the unit read when it last compiled in its
        // target dir (its own `.d` there) and the class's newest manifest hint at the files
        // outside the package dir it reads.
        let hint = match &manifest {
            None => {
                let of_class = (self.admit.class.as_ref()).and_then(|c| st.class_notes.hint(c));
                sink.class_hint = of_class.as_ref().map(hint_mark);
                merged_hint(own_last_read(unit), of_class)
            }
            Some(_) => None,
        };
        if manifest.is_none() {
            sink.guessed = Some(hint.is_some());
        }
        let began = Instant::now();
        let prepared = job_client::prepare_with_hint(
            unit,
            manifest.as_ref(),
            hint.as_ref(),
            &unit.tc,
            &st.hc,
            link.as_ref(),
            cross.as_ref(),
            &job_client::env_allow(&cfg),
            cfg.remote_max_ship_bytes(),
        );
        let prepared = prepared.and_then(|p| {
            match job_client::unwritable_there(&p, &peer.welcome().host_triple) {
                Some(_) => Err(job_client::NotEligible(
                    "an input a Windows machine cannot write",
                )),
                None => Ok(p),
            }
        });
        let mut prepared = match prepared {
            Ok(mut p) => {
                p.spec.own_env = self.own_env(unit);
                sink.own_env = !p.spec.own_env.is_empty();
                sink.hint_left_out = p.hint_left_out;
                let spec = postcard::to_stdvec(&p.spec).unwrap_or_default();
                sink.job = Some(*blake3::hash(&spec).as_bytes());
                p
            }
            // Found out only now (an input outside the roots, ...): a local unit, not a
            // failure.
            Err(why) => {
                tracing::debug!("compiling {} here: {why}", self.admit.krate);
                return RemoteResult::LocalOnly;
            }
        };
        st.opts.hooks.fire(HookPoint::BeforeOpenJob);
        let prepare = began.elapsed();
        let mut session = match peer.open_job() {
            Ok(s) => s,
            // As many sessions as it serves: it is busy, nothing is wrong.
            Err(ConnectError::Refused(Refusal::Sessions { .. })) => return RemoteResult::Busy,
            Err(ConnectError::Refused(r)) => {
                return RemoteResult::Failed(FallbackReason::Refuse, r.to_string());
            }
            Err(e) => return RemoteResult::Failed(FallbackReason::Connect, e.to_string()),
        };
        let open = began.elapsed() - prepare;
        sink.route = session.at().and_then(|a| peer.route_of(a));
        let here = 1 + st.admission.idle_tokens();
        let mut policy = peer.policy(session.at(), here, peer.spare());
        policy.metered |= session.metered();
        prepared.policy = Some(policy);
        prepared.spec.wire = peer.wire(session.at(), here);
        prepared.spec.speculative = sink.queued.is_some();
        let (me, there) = (st.node, peer.node());
        let hash = |f: &Path| st.hc.hash_file(f);
        job_client::choose_ahead(&mut prepared, peer.holds(), &|d| sink.sending.elsewhere(d));
        job_client::prove_inputs(&mut prepared, &me, &there);
        if prepared.spec.wire.level > 0 {
            job_client::note_earlier(&mut prepared, store, &hash);
            job_client::note_bases(&mut prepared, store, &me, &there, &hash);
        }
        // Known now, about: the blobs the peer isn't known to hold.
        let holds = peer.holds();
        let list: Vec<(crate::Digest, u64)> =
            prepared.predicted.iter().map(|(d, _)| (*d, 0)).collect();
        (sink.sending).lists(&job_client::to_send(&prepared, &list), holds.lacked_share());
        sink.still_sending();
        // Too much to send, as far as is known: the peer says first what it lacks, and the
        // job is judged by that ([`RemoteSink::needs`]) before any input goes.
        if !sink.worth_going_on() {
            prepared.spec.ahead.clear();
        }
        tracing::debug!(
            "{}: level {}, {} inputs ahead, {} earlier outputs named (of {} expected), \
             {} inputs against earlier versions, {} rmetas held",
            self.admit.krate,
            prepared.spec.wire.level,
            prepared.spec.ahead.len(),
            prepared.spec.earlier.len(),
            prepared.expected.len(),
            prepared.bases.len(),
            prepared.held_bases.len() + prepared.held_files.len()
        );
        if let Some(l) = st.opts.hooks.wire_level() {
            prepared.level = Some(l);
            prepared.spec.wire.level = l;
        }
        let mut phases = job_client::Phases::default();
        // An id per attempt: a session that breaks hands the job to the next one.
        getrandom::getrandom(&mut prepared.spec.job).unwrap_or_default();
        let expected = self.expected();
        let give_up = match self.there(peer) {
            Some(there) => {
                let here = expected.unwrap_or_default();
                began + there + (here / 2).max(GIVE_UP_MIN)
            }
            None => began + st.opts.remote_silence * 2,
        };
        let first_at = session.at();
        let mut tracked = vec![peer.track(&session)];
        let mut dial = || {
            let s = (peer.open_job()).map_err(|e| std::io::Error::other(e.to_string()))?;
            tracked.push(peer.track(&s));
            Ok(s)
        };
        // A free local token while the peer can't be reached: the unit compiles here.
        let mut hedge = || self.starts_now() && !st.opts.hooks.always_send();
        let mut redial = job_client::Redial {
            dial: &mut dial,
            give_up: Some(give_up),
            hedge: &mut hedge,
            redialed: 0,
            carried: (0, 0),
            lost: false,
        };
        let silence = job_client::silence_for(
            peer.rtt_p90(),
            st.opts.peer_heartbeat,
            st.opts.remote_silence,
        );
        let res = job_client::run_resumable(
            &mut session,
            &prepared,
            store,
            held,
            silence,
            sink,
            &mut phases,
            &mut redial,
        );
        if redial.lost {
            st.stats
                .remote_fallbacks_transient
                .fetch_add(1, Ordering::Relaxed);
        } else if redial.redialed > 0 && matches!(res, RemoteResult::Success { .. }) {
            st.stats.remote_resumed.fetch_add(1, Ordering::Relaxed);
        }
        let carried = redial.carried;
        sink.broke = redial.redialed > 0;
        if let Some(at) = first_at {
            peer.observe_job(at, redial.redialed > 0 || redial.lost);
        }
        drop(dial);
        drop(tracked);
        if let (Some(at), Some((bytes, took))) = (session.at(), session.wire_time()) {
            peer.observe_bandwidth(at, bytes, took);
        }
        let (sent, received) = session.bytes();
        let (sent, received) = (sent + carried.0, received + carried.1);
        let plain = (phases.shipped_plain, phases.received_plain);
        let timing = JobTiming {
            id: prepared.spec.id(),
            krate: self.admit.krate.clone(),
            peer: peer.host().to_string(),
            prepare,
            open,
            phases,
            sent,
            received,
            restore: Duration::ZERO,
            store: Duration::ZERO,
        };
        if matches!(res, RemoteResult::Success { .. }) {
            sink.timing = Some(timing);
        } else {
            timing.log(&format!(" (not stored: {})", res.word()));
        }
        sink.moved = sent + received;
        sink.plain = plain.0 + plain.1;
        sink.plain_out = plain.1;
        peer.record(PeerEvent::Bytes {
            sent,
            received,
            plain_sent: plain.0,
            plain_received: plain.1,
            level: Some(prepared.spec.wire.level),
        });
        st.stats.bytes_sent.fetch_add(sent, Ordering::Relaxed);
        st.stats
            .bytes_received
            .fetch_add(received, Ordering::Relaxed);
        res
    }

    /// A remote compile failed with compile errors of the unit's own
    /// ([`RemoteLead::compile_error`]): the result is the peer's, as a local compile's would be.
    /// The flight gets its output not published already (`stdout`, `rest`) and its exit `code`
    /// (followers that verify against the leader's `.d`, which there is none of, compile
    /// themselves), and the wrapper gets them and `Done{code}`. Nothing is stored.
    fn remote_failed(
        &mut self,
        lease: FlightLease,
        peer: &PeerHandle,
        stdout: &[u8],
        rest: Vec<Vec<u8>>,
        code: i32,
    ) -> anyhow::Result<()> {
        let st = self.state;
        let flight = lease.flight().clone();
        if !stdout.is_empty() {
            flight.push_stdout(stdout.to_vec());
        }
        for line in &rest {
            flight.push_stderr(line.clone());
        }
        flight.leader_exited(code);
        lease.finish(Outcome::Failed { code });
        st.stats.remote_failures.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            "{}: failed on {} with compile errors: its errors are the result",
            self.admit.krate,
            peer.host()
        );
        self.conn.ended(crate::farm::JobEnd::Failed);
        st.opts.hooks.fire(HookPoint::AfterRetire);
        self.conn.waiting(false);
        self.conn.send_text(stdout, ServerMsg::Stdout)?;
        self.conn.send_text(&rest.concat(), ServerMsg::Stderr)?;
        self.conn.send_final(&ServerMsg::Done { code })?;
        Ok(())
    }

    /// A remote compile succeeded and its outputs (`out.paths`) are in place: store it (a
    /// remote entry, with `out.rustc` the time its rustc took there), finish the flight, and
    /// give the wrapper and the flight the output not sent with the rmeta already (`out.rest`)
    /// and `Done{0}`. That time is what it saved this machine (none counted when not timed).
    /// `out.timing`, with the store's time added, goes to the debug log.
    fn remote_done(
        &mut self,
        unit: &Unit,
        store: &Arc<Store>,
        lease: FlightLease,
        peer: &PeerHandle,
        stamp: &Stamp,
        out: RemoteOut,
    ) -> anyhow::Result<()> {
        let RemoteOut {
            paths,
            blobs: restored,
            stdout,
            sent,
            rest,
            rustc,
            saved,
            timing,
        } = out;
        let st = self.state;
        let flight = lease.flight().clone();
        let store_root = st.stores.store_root(unit.roots.target.as_deref());
        if let Some(compile) = rustc {
            flight.set_leader_compile(compile);
        }
        let stamps = remote_exited(&flight, &paths, &stdout, &rest);
        // rustc's whole stderr, in its order, for the entry.
        let all_err = [sent.concat(), rest.concat()].concat();
        let progress = || flight.leader_progress();
        let storing = Instant::now();
        let ingested = if st.stores.store_has_room(store) {
            let ran = Ran {
                remote: Some(&restored),
                rustc: rustc.unwrap_or_default(),
            };
            let r = ingest(
                st, store, unit, stamp, &stamps, &stdout, &all_err, &progress, ran,
            );
            st.stores.after_store_write(store);
            r
        } else {
            st.stats.store_no_room.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        };
        if let Some(mut t) = timing {
            t.store = storing.elapsed();
            t.log("");
        }
        let outcome = match ingested {
            Ok(Some(ing)) => {
                if let Some(c) = &self.admit.class {
                    st.class_notes.record_hint(c, hint_of(&ing.manifest, unit));
                }
                let now = SystemTime::now();
                if let Some(c) = &self.admit.class {
                    st.class_notes.compiled_here(c, ing.outputs_bound, now);
                }
                if ing.outputs_bound {
                    st.class_notes.roots_bound(&unit.prekey, now);
                }
                flight.set_leader_view(LeaderView {
                    manifest: ing.manifest,
                    key: ing.key,
                    store_root,
                    started: stamp.clone(),
                });
                Outcome::Success {
                    entry_key: ing.entry_key,
                }
            }
            Ok(None) => self.unstored(unit, stamp),
            Err(e) => {
                crate::log::limited("ingest", |n| {
                    tracing::error!("ingest: {e:#}{}", crate::log::more(n))
                });
                Outcome::Unstored { edited: false }
            }
        };
        let rest = rest.concat();
        lease.finish(outcome);
        st.stats.remote_compiles.fetch_add(1, Ordering::Relaxed);
        if let Some(u) = &self.admit.level {
            st.levels.compiled_elsewhere(u);
        }
        st.stats.remote_ms_saved.fetch_add(saved, Ordering::Relaxed);
        st.saved.add(saved);
        self.conn
            .ended(crate::farm::JobEnd::DoneOn(peer.host().to_string()));
        peer.record(PeerEvent::Compiled);
        st.opts.hooks.fire(HookPoint::AfterRetire);
        self.conn.waiting(false);
        self.conn.send_text(&stdout, ServerMsg::Stdout)?;
        self.conn.send_text(&rest, ServerMsg::Stderr)?;
        self.conn.send_final(&ServerMsg::Done { code: 0 })?;
        Ok(())
    }
}

/// A remote leader's rustc exited 0 on its peer, which sent `stdout` and the stderr lines after
/// the rmeta's artifact line (`rest`): publish them to `flight`, then its exit and the stamps of
/// its outputs at `paths` (returned). The output first, as a local leader's precedes its
/// `Exit`: a committed follower that moves on from a leader stuck in ingest after this
/// (`Stuck`) then has it all.
fn remote_exited(
    flight: &Flight,
    paths: &[PathBuf],
    stdout: &[u8],
    rest: &[Vec<u8>],
) -> Vec<(PathBuf, FileStamp)> {
    if !stdout.is_empty() {
        flight.push_stdout(stdout.to_vec());
    }
    for line in rest {
        flight.push_stderr(line.clone());
    }
    // Exited before the stamps: listing them can hang on a sick volume, and followers must
    // still see this leader as stuck then.
    flight.leader_exited(0);
    let stamps = ingest::fingerprint(paths);
    flight.set_leader_outputs(stamps.clone());
    stamps
}

/// A stored result a leader takes instead of compiling.
struct Fetched {
    /// The full key computed here, and where the entry is stored (its bound key if dir-bound).
    key: crate::Digest,
    entry_key: crate::Digest,
    entry: crate::store::Entry,
    /// Taken before the key was computed: inputs changed since may not be what it was keyed by.
    stamp: Stamp,
    /// From a peer's store (counted in `remote_hits`).
    remote: bool,
}

/// A `Release` to send, taken once (by its thread, or the finishing thread without one).
type SendSlot = std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// After `Joined{Lead}` (`id`) from `owner`: when `flight` ends, tell the owner with
/// `Release{id, stored}` (sent after the entry is stored, so its waiters' fetch
/// finds it). `stored` only for a `Success` whose entry in `store` another machine can use:
/// not a dir-bound one, which a peer's fetch skips (it would cost the owner's followers a
/// round trip for nothing). Sent from a thread of its own: the flight may end on a thread that
/// must not block on a peer (liveness's demotion), and the entry is read from disk.
fn release_on_finish(flight: &Flight, owner: &PeerHandle, id: u64, store: &Arc<Store>) {
    let (owner, store) = (owner.clone(), store.clone());
    flight.on_finish(Box::new(move |o| {
        let entry_key = match o {
            Outcome::Success { entry_key } => Some(*entry_key),
            _ => None,
        };
        // Taken by the thread, or here if there is none to spare.
        let send: Arc<SendSlot> = Arc::new(std::sync::Mutex::new(Some(Box::new(move || {
            let stored = entry_key.is_some_and(|k| store.get(&k).is_some_and(|e| !e.dir_bound));
            let _ = owner.send(PeerMsg::Release { id, stored });
        }))));
        let take = |s: &SendSlot| s.lock().unwrap_or_else(|p| p.into_inner()).take();
        let theirs = send.clone();
        let spawned = std::thread::Builder::new()
            .name("mmrc-peer-release".into())
            .spawn(move || {
                if let Some(f) = take(&theirs) {
                    f();
                }
            });
        if let Err(e) = spawned {
            // No thread to spare: from this one (the session's writes are bounded).
            tracing::debug!("sending Release from the finishing thread: {e}");
            if let Some(f) = take(&send) {
                f();
            }
        }
    }));
}

/// Put a remote compile's `outputs` (in the local store, verified) at their paths: each must be
/// one of the unit's expected outputs or one of its unpacked debuginfo files
/// ([`crate::outputs::is_debug_object`]), named once, or nothing is written; the `.d` is
/// written fresh (its blob may be older than the compile). A plain copy (the target on another
/// volume than the store) calls `progress` as it goes, as a hit's restore does.
/// Returns the paths.
fn restore_outputs(
    store: &Store,
    hc: &crate::hashcache::HashCache,
    unit: &Unit,
    outputs: &[RemoteOutput],
    streamed: Option<&Path>,
    progress: &dyn Fn(),
) -> anyhow::Result<Vec<PathBuf>> {
    let expected = crate::outputs::expected_outputs(&unit.args);
    let dep_info = ingest::dep_info_path(&unit.args);
    let mut paths: Vec<PathBuf> = Vec::with_capacity(outputs.len());
    for o in outputs {
        let p = PathBuf::from(&o.path);
        if !expected.contains(&p) && !crate::outputs::is_debug_object(&unit.args, &p) {
            anyhow::bail!("{} is not one of this unit's outputs", p.display());
        }
        if paths.contains(&p) {
            anyhow::bail!("{} is among the outputs twice", p.display());
        }
        paths.push(p);
    }
    for (o, p) in outputs.iter().zip(&paths) {
        let p = p.clone();
        if Some(&p) == dep_info.as_ref() {
            let tmp = ingest::sibling_tmp(&p);
            let text = store
                .restore_blob_with_progress(&o.digest, &tmp, false, progress)
                .and_then(|()| std::fs::read(&tmp));
            let _ = std::fs::remove_file(&tmp);
            ingest::write_atomic(&p, &text?, 0o644)?;
        } else if streamed == Some(p.as_path()) {
            restore_one(store, hc, &p, o, progress)?;
        } else {
            store.restore_blob_with_progress(&o.digest, &p, o.executable, progress)?;
        }
    }
    Ok(paths)
}

/// Output `o` at `p` (the rmeta streamed during the job), from the store: rewritten only if
/// `p` is not already that file (it is, unless something replaced it). A dependent may be compiling against it already
/// (cargo pipelines on its artifact line); rewriting it would make that compile's ingest see an
/// input changed after it started, and skip storing it as racy.
fn restore_one(
    store: &Store,
    hc: &crate::hashcache::HashCache,
    p: &Path,
    o: &RemoteOutput,
    progress: &dyn Fn(),
) -> io::Result<()> {
    use crate::sys::fs::PermissionsExt;
    let same = std::fs::metadata(p).is_ok_and(|m| {
        m.is_file()
            && m.len() == o.size
            && (m.permissions().mode() & 0o111 != 0) == o.executable
            && hc.hash_file(p).is_ok_and(|d| d == o.digest)
    });
    if same {
        return Ok(());
    }
    store.restore_blob_with_progress(&o.digest, p, o.executable, progress)
}

/// What a successful remote compile left: its outputs in place and the blob each came from,
/// its stdout, and its stderr lines sent with the rmeta already (`sent`) and the rest.
struct RemoteOut {
    paths: Vec<PathBuf>,
    blobs: Vec<(PathBuf, crate::Digest)>,
    stdout: Vec<u8>,
    sent: Vec<Vec<u8>>,
    rest: Vec<Vec<u8>>,
    /// Its compile on this machine's terms, if timed.
    rustc: Option<Duration>,
    /// What it saved this machine, ms ([`crate::daemon::saved::remote`]).
    saved: u64,
    timing: Option<JobTiming>,
}

/// Where a remote job's time went on this side, for the debug log.
struct JobTiming {
    id: String,
    krate: String,
    peer: String,
    prepare: Duration,
    open: Duration,
    phases: job_client::Phases,
    /// Bytes the session sent and received.
    sent: u64,
    received: u64,
    restore: Duration,
    store: Duration,
}

impl JobTiming {
    /// `job <id> client: prepare .., open .., ship .., wait .., receive .., store .., restore ..`
    /// with byte counts and rates.
    fn line(&self) -> String {
        let p = &self.phases;
        let (ms, rate) = (job_client::ms, job_client::rate);
        format!(
            "job {} client ({} on {}): prepare {}, open {}, ship {} ({} bytes, {}), \
             wait {} (compile {}), receive {} ({} bytes, {}), store {}, restore {}; \
             session sent {}, received {}",
            self.id,
            self.krate,
            self.peer,
            ms(self.prepare),
            ms(self.open),
            ms(p.ship),
            p.shipped,
            rate(p.shipped, p.ship),
            ms(p.wait),
            ms(p.compile),
            ms(p.receive),
            p.received,
            rate(p.received, p.receive),
            ms(self.store),
            ms(self.restore),
            self.sent,
            self.received,
        )
    }

    /// Log [`JobTiming::line`] then `suffix`: at info once a minute per peer
    /// ([`crate::log::limited_for`]), at debug otherwise.
    fn log(&self, suffix: &str) {
        let mut said = false;
        crate::log::limited_for("remote_job_timing", &self.peer, |n| {
            said = true;
            tracing::info!("{}{suffix}{}", self.line(), crate::log::more(n));
        });
        if !said {
            tracing::debug!("{}{suffix}", self.line());
        }
    }
}

/// A remote leader's [`RemoteSink`].
struct RemoteLead<'h> {
    st: &'h State,
    /// The build's cargo.
    cargo_pid: u32,
    conn: &'h crate::daemon::conn::Conn,
    flight: &'h Flight,
    unit: &'h Unit,
    store_root: PathBuf,
    stamp: Stamp,
    stdout: Vec<u8>,
    /// The peer's stderr lines, in order.
    stderr: Vec<Vec<u8>>,
    /// The rmeta's artifact line among them.
    rmeta_line: Option<usize>,
    /// How many of them, from the first, went out with the rmeta: through its artifact line, in
    /// rustc's order.
    sent: usize,
    /// Where the streamed rmeta was written.
    wrote_rmeta: Option<PathBuf>,
    /// The job shipped without this pre-key's manifest: whether a hint (the unit's own last
    /// `.d`, its class's) was added.
    guessed: Option<bool>,
    /// The class's hint then ([`hint_mark`]).
    class_hint: Option<crate::Digest>,
    /// The job's digest (its spec's), once prepared.
    job: Option<crate::Digest>,
    /// The class hint named a file that could not ship ([`job_client::Prepared`]).
    hint_left_out: bool,
    /// The job has this machine's own paths in its variables ([`job_client::own_env`]).
    own_env: bool,
    /// The peer's rustc's exit code, when not 0.
    failed: Option<i32>,
    /// When the peer said `Ready`, and when its rustc exited 0.
    ready: Option<Instant>,
    exited: Option<Instant>,
    /// Bytes the job's session moved both ways, once it ended.
    moved: u64,
    /// Plaintext bytes of the blobs it moved both ways, once it ended.
    plain: u64,
    /// Bytes received from the peer so far (the notices).
    received: Arc<std::sync::atomic::AtomicU64>,
    /// Its outputs on their way back.
    bringing: Option<Bringing>,
    /// The job's slot on the peer: told when the peer admits the job.
    reservation: Option<Reservation>,
    /// Where the job's time went, once it succeeded (stored and logged with the outputs).
    timing: Option<JobTiming>,
    /// The link the job went over.
    route: Option<crate::remote::transport::Route>,
    /// A speculative job's place in the local queue.
    queued: Option<Ticket>,
    /// The local slot a speculative job's queue place got before the job finished.
    local_slot: Option<SlotGuard>,
    /// The peer the job runs on.
    peer: &'h PeerHandle,
    /// A speculative job's costs as expected when it was sent, if they were known.
    estimate: Option<CopyEstimate>,
    /// When the job was sent.
    sent_at: Instant,
    /// Plaintext bytes of the outputs it brought back, once it ended.
    plain_out: u64,
    /// Its inputs' place among the uploads over the link.
    sending: Sending,
    /// How long it waited for the uploads before it.
    waited: Duration,
    /// How long it was expected to wait for a slot there when it was sent (none: one was
    /// free), and how long it did.
    slot_wait: Duration,
    queued_there: Duration,
    /// When it last looked whether it is better compiled here.
    looked: Instant,
    /// A session of it broke.
    broke: bool,
    /// Given up while it sent: it is done sooner here ([`RemoteLead::worth_going_on`]).
    not_worth: bool,
    /// Its rmeta waits for the rest: a macro hidden from the peer may yet belie one streamed
    /// early ([`job_client::hides_macros`]), and no compile of its class showed otherwise.
    unsettled: bool,
    /// It compiles there however long sending it takes.
    bound: bool,
    /// Its compile here; what a compile here takes mostly, while its class's isn't known.
    here: Duration,
    /// The same by its class's history alone, which tells its time on the peer
    /// ([`Handler::raw_expected`]).
    usual: Duration,
    /// What it was expected to move when it was placed.
    moves: Moves,
    /// The bytes the peer lacked, once it said, those another job sends included.
    lacked: Option<u64>,
    /// Its build and the memory it is predicted to need: for a slot here.
    build: BuildId,
    predicted: u64,
}

/// Outputs on their way back from a peer, in plaintext bytes.
#[derive(Clone, Copy, Debug)]
struct Bringing {
    since: Instant,
    got: u64,
    of: u64,
}

impl Bringing {
    /// How long the rest takes at the pace of the `elapsed` so far, of a unit that compiles
    /// `here` here: none too soon to tell, and with nothing there yet only once it took longer
    /// than that compile.
    fn left(&self, elapsed: Duration, here: Duration) -> Duration {
        if elapsed < Duration::from_secs(2) || (self.got == 0 && elapsed <= here) {
            return Duration::ZERO;
        }
        let rest = self.of.saturating_sub(self.got) as f64 / self.got.max(1) as f64;
        Duration::try_from_secs_f64(elapsed.as_secs_f64() * rest).unwrap_or(Duration::MAX)
    }
}

/// How often a job on its way there or back looks whether it is better compiled here.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// A job is not given up for less than this much sooner here.
const CLEARLY: Duration = Duration::from_secs(1);

impl RemoteLead<'_> {
    /// The exit code of a peer's rustc that failed with compile errors of the unit's own,
    /// which this machine's rustc would give for the same inputs: it exited
    /// [`COMPILE_ERROR`], its output holds compile errors and nothing that says the compile
    /// lacked something or broke ([`job_client::compile_errors_only`]), and what it read is
    /// known to be what was shipped: the job had this pre-key's manifest, or a class hint whose
    /// every file shipped. `None` otherwise: the unit compiles here.
    fn compile_error(&self) -> Option<i32> {
        let known = match self.guessed {
            None => true,
            Some(hinted) => hinted && !self.hint_left_out,
        };
        // A library with its own paths may have looked for a file by them. A program's macros see
        // the peer's ([`crate::remote::alias`]).
        let own_paths = self.own_env && !crate::remote::alias::takes(&self.unit.args);
        (self.failed == Some(COMPILE_ERROR)
            && known
            && !own_paths
            && job_client::compile_errors_only(&self.stderr, &self.unit.args.cwd, &self.unit.env))
        .then_some(COMPILE_ERROR)
    }

    /// Whether the peer's rustc failed to link: its linker failed.
    fn link_failed(&self) -> bool {
        self.failed.is_some()
            && (self.stderr.iter()).any(|l| String::from_utf8_lossy(l).contains("linking with `"))
    }

    /// The peer's first error message (rustc's JSON diagnostic's `message`, else the line),
    /// at most 300 bytes.
    fn first_error(&self) -> Option<String> {
        let line = self.stderr.iter().find(|l| {
            let t = String::from_utf8_lossy(l);
            t.contains("\"level\":\"error") || t.starts_with("error")
        })?;
        let mut msg = serde_json::from_slice::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v["message"].as_str().map(str::to_string))
            .unwrap_or_else(|| String::from_utf8_lossy(line).trim_end().to_string());
        if msg.len() > 300 {
            let mut end = 300;
            while !msg.is_char_boundary(end) {
                end -= 1;
            }
            msg.truncate(end);
        }
        Some(msg)
    }

    /// Bytes it has still to send, and how long until its inputs are there, those another job
    /// sends included ([`Sending::left`]; none once they are). Until then it takes none of the
    /// peer's slots, and after that a place in the queue for them.
    fn still_sending(&self) -> (u64, Duration) {
        let (left, takes) = self.sending.left();
        if let Some(r) = &self.reservation {
            r.sending(left > SMALL || !takes.is_zero());
        }
        (left, takes)
    }

    /// Look, now and then, whether a job still sending is better compiled here: a slot is free
    /// here that no other unit waits for, and compiling takes less than sending what is left
    /// (the slot is taken); or it is done sooner here even after its wait for one.
    fn better_here(&mut self) -> bool {
        if self.looked.elapsed() < LOOK_EVERY {
            return false;
        }
        self.looked = Instant::now();
        if self.ready.is_some() {
            return self.comes_back_too_slowly();
        }
        if self.bound {
            self.still_sending();
            return false;
        }
        let (left, sending) = self.still_sending();
        let waits_there = sending.is_zero() && self.waits_too_long();
        if !waits_there && sending <= self.here {
            return false;
        }
        self.local_slot = (self.st.admission).try_acquire_using(
            Kind::Local,
            &self.build,
            self.predicted,
            Use::Compile,
        );
        if self.local_slot.is_some() {
            tracing::debug!(
                "{}: {left} bytes still to send {} take {sending:?}, a compile here {:?}: taken \
                 back",
                self.unit.args.crate_name.as_deref().unwrap_or_default(),
                self.peer.host(),
                self.here
            );
            (self.st.stats.remote_taken_back).fetch_add(1, Ordering::Relaxed);
            return true;
        }
        if waits_there {
            return false;
        }
        self.not_worth = !self.worth_going_on();
        self.not_worth
    }

    /// Whether what is left of its outputs takes longer to come than a compile here, for which a
    /// slot is free that no other unit waits for (the slot is taken).
    fn comes_back_too_slowly(&mut self) -> bool {
        let Some(b) = self.bringing.filter(|_| !self.bound) else {
            return false;
        };
        let left = b.left(b.since.elapsed(), self.here);
        if left <= self.here + CLEARLY.max(self.here / 4) {
            return false;
        }
        self.local_slot = (self.st.admission).try_acquire_using(
            Kind::Local,
            &self.build,
            self.predicted,
            Use::Compile,
        );
        if self.local_slot.is_none() {
            return false;
        }
        tracing::debug!(
            "{}: {} of {} bytes came back from {} in {:?}, a compile here takes {:?}: taken back",
            self.unit.args.crate_name.as_deref().unwrap_or_default(),
            b.got,
            b.of,
            self.peer.host(),
            b.since.elapsed(),
            self.here
        );
        (self.st.stats.remote_taken_back).fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Whether a job sent to wait for a slot there, its inputs sent, is better compiled here if a
    /// slot here is free: a compile here takes no longer than what is left there once it has a
    /// slot, or it has waited longer than expected.
    fn waits_too_long(&self) -> bool {
        if self.slot_wait.is_zero() {
            return false;
        }
        let there = self.usual.mul_f64(self.peer.costs().speed(Instant::now()))
            + self.peer.pull_time(self.moves.down);
        self.here <= there || self.sent_at.elapsed() > self.slot_wait + CLEARLY
    }

    /// Whether the job, with what it has still to send, is expected to be done before the unit
    /// would be here, its wait for a slot here included; not given up for less than
    /// [`CLEARLY`] or a quarter of its compile.
    fn worth_going_on(&self) -> bool {
        let (left, sending) = self.sending.left();
        if self.bound || (left <= SMALL && sending.is_zero()) {
            return true;
        }
        let here = self.here;
        let rest = Moves {
            up: 0,
            ..self.moves
        };
        let there = (self.peer.expect(self.usual, rest, Duration::ZERO)).map_or(here, |f| f.time);
        let wait = (self.st.admission).queue_wait_in(
            &self.build,
            Some(here),
            self.queued.as_ref().map(Ticket::id),
            Use::Compile,
            self.predicted,
        );
        let wait = (self.st.tuning)
            .corrected(Estimate::QueueWait, wait)
            .unwrap_or_default();
        // Its inputs go while it waits for a slot there.
        let sending = sending.max(self.slot_wait.saturating_sub(self.sent_at.elapsed()));
        let worth = sending + there <= here + wait + CLEARLY.max(here / 4);
        if !worth {
            tracing::debug!(
                "{}: {left} bytes to send {} take {sending:?}, against {here:?} here after \
                 {wait:?}: compiles here",
                self.unit.args.crate_name.as_deref().unwrap_or_default(),
                self.peer.host(),
            );
        }
        worth
    }

    /// Whether a speculative copy whose local queue place just got a slot goes on there: it is
    /// expected to finish before a compile starting here now ([`copy_left`]). Without an
    /// estimate, only a copy whose rustc exited already.
    fn keep_copy(&self) -> bool {
        let Some(e) = &self.estimate else {
            return self.exited.is_some();
        };
        let now = Instant::now();
        let ready = self.ready.map(|r| now.saturating_duration_since(r));
        let left = copy_left(
            e,
            now.saturating_duration_since(self.sent_at),
            ready,
            self.exited.is_some(),
        );
        let keep = left < e.here;
        tracing::debug!(
            "{}: a local slot came; its copy on {} has {left:?} left against {:?} here: {}",
            self.unit.args.crate_name.as_deref().unwrap_or_default(),
            self.peer.host(),
            e.here,
            if keep { "kept there" } else { "cancelled" }
        );
        keep
    }

    /// The leader's view from the peer's `.d` (client paths), as `own_view` makes it.
    fn view(&self, dep_info: &[u8]) -> Option<LeaderView> {
        let roots = &self.unit.roots;
        let manifest = ingest::manifest_of(dep_info, &self.unit.args, roots)?;
        if ingest::mentions_target(&manifest, &ingest::needles(roots)) {
            return None;
        }
        let key = key::full_key(
            &self.unit.prekey,
            &manifest,
            &self.unit.env,
            &self.st.hc,
            roots,
        )
        .ok()?;
        Some(LeaderView {
            manifest,
            key,
            store_root: self.store_root.clone(),
            started: self.stamp.clone(),
        })
    }
}

impl RemoteSink for RemoteLead<'_> {
    fn rmeta(&mut self, path: &Path, dep_info: &[u8], data: &[u8]) -> io::Result<()> {
        if ingest::rmeta_path(&self.unit.args).as_deref() != Some(path) {
            return Err(io::Error::other(format!(
                "{} is not this unit's rmeta",
                path.display()
            )));
        }
        // It comes with the outputs: also when the peer went silent, or lost a job, while this
        // one ran.
        if self.unsettled || self.peer.lost_lately() {
            return Ok(());
        }
        ingest::write_atomic(path, data, 0o644)?;
        self.wrote_rmeta = Some(path.to_path_buf());
        if let Some(v) = self.view(dep_info) {
            self.flight.set_leader_view(v);
        }
        // Published as a local leader publishes it: on its artifact line (cargo pipelines on
        // it), after the lines rustc printed before it; without one, nobody
        // waits for the rmeta.
        if let Some(i) = self.rmeta_line {
            for line in &self.stderr[self.sent.min(i)..i] {
                self.flight.push_stderr(line.clone());
                self.conn.send(&ServerMsg::Stderr(line.clone()))?;
            }
            let line = self.stderr[i].clone();
            let srcs = crate::key::srcs_of(&self.unit.args.argv);
            self.flight.set_rmeta(path.to_path_buf(), srcs);
            self.flight.push_stderr(line.clone());
            self.conn.send(&ServerMsg::Stderr(line))?;
            self.sent = i + 1;
        }
        Ok(())
    }

    fn output_line(&mut self, stdout: bool, bytes: Vec<u8>) {
        if stdout {
            self.stdout.extend_from_slice(&bytes);
            return;
        }
        if self.rmeta_line.is_none()
            && is_artifact_line(&bytes).is_some_and(|(_, emit)| emit == "metadata")
        {
            self.rmeta_line = Some(self.stderr.len());
        }
        self.stderr.push(bytes);
    }

    fn progress(&mut self) {
        self.conn.progress();
    }

    fn received(&mut self, bytes: u64) {
        self.received.store(bytes, Ordering::Relaxed);
    }

    fn bringing(&mut self, got: u64, of: u64) {
        let since = match self.bringing {
            Some(b) if got > 0 => b.since,
            _ => Instant::now(),
        };
        self.bringing = Some(Bringing { since, got, of });
    }

    /// The wrapper is gone, or its cargo: the job is abandoned.
    fn cancelled(&mut self) -> bool {
        if self.local_slot.is_some()
            || self.not_worth
            || self.conn.dead()
            || (self.st.admission).cargo_dead(self.cargo_pid)
        {
            return true;
        }
        // The local copy of a speculative job got its slot: the copy there goes on if it is
        // expected to finish first, the slot going to the next unit waiting here; otherwise
        // it is cancelled and the unit compiles here.
        if let Some(slot) = self.queued.as_mut().and_then(Ticket::try_admitted) {
            self.queued = None;
            let stats = &self.st.stats;
            if self.keep_copy() {
                stats.speculative_kept.fetch_add(1, Ordering::Relaxed);
                drop(slot);
                return false;
            }
            stats.speculative_cancelled.fetch_add(1, Ordering::Relaxed);
            self.local_slot = Some(slot);
            return true;
        }
        self.better_here()
    }

    fn turn(&mut self, plain: u64) -> bool {
        if self.st.opts.hooks.always_send() {
            return true;
        }
        let asked = Instant::now();
        let mine = self.sending.turn(plain, Duration::from_millis(200));
        self.waited += asked.elapsed();
        mine
    }

    fn sent(&mut self, plain: u64, wire: u64, took: Duration) {
        self.sending.sent(plain, wire, took);
    }

    fn rests(&mut self, arrived: bool) {
        self.sending.rests(arrived);
        // The next one may be placed now.
        if self.sending.wanted() {
            self.st.peers.wake_waiting();
        }
    }

    /// Given up when what the peer lacks takes so long to send that the unit is done sooner
    /// here, its wait for a slot here included.
    fn needs(&mut self, blobs: &[(crate::Digest, u64)]) -> bool {
        let (_, lacked) = self.sending.needs(blobs);
        self.lacked = Some(lacked);
        self.still_sending();
        self.worth_going_on()
    }

    /// A few times as long as expected: compiles there take what they take, and its inputs are
    /// there already.
    fn may_queue(&self) -> Duration {
        self.slot_wait * 3
    }

    fn ready(&mut self, queued: Duration) {
        self.queued_there = queued;
        self.ready = Some(Instant::now());
        if let Some(r) = &self.reservation {
            r.admitted();
        }
    }

    fn exited(&mut self) {
        self.exited = Some(Instant::now());
    }

    fn failed(&mut self, code: i32) {
        self.failed = Some(code);
    }
}

/// Count a speculative job sent to `peer`.
fn st_speculative(st: &State, peer: &PeerHandle) {
    st.stats.speculative_sent.fetch_add(1, Ordering::Relaxed);
    tracing::debug!("a queued unit goes to {} speculatively", peer.host());
}

/// Whether a pull that takes `pull` is no slower than a compile here of `here_ms` (0: not known,
/// so the pull is).
fn pull_wins(pull: Duration, here_ms: u64) -> bool {
    here_ms == 0 || pull <= Duration::from_millis(here_ms)
}

/// Ask every one of `peers` at once (`ask`, each on a detached thread of its own), then hand
/// the answers that came (`Some`) to `take` one at a time, in the order they arrive, until it
/// gives a result. Only `take` does the costly part (one peer's pull, not every holder's),
/// and nothing waits for the askers not yet answered once a result is taken: they end on
/// their own (an answer, or their session's loss) and their answers are dropped. A thread
/// that can't be had asks here, in turn.
fn first_answer<P, A, R>(
    peers: &[P],
    ask: impl Fn(&P) -> Option<A> + Clone + Send + 'static,
    mut take: impl FnMut(&P, A) -> Option<R>,
) -> Option<R>
where
    P: Clone + Send + 'static,
    A: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel::<(usize, Option<A>)>();
    for (i, p) in peers.iter().enumerate() {
        let (to, asker, p) = (tx.clone(), ask.clone(), p.clone());
        let asked = std::thread::Builder::new()
            .name("mmrc-peer-lookup".into())
            .spawn(move || {
                let _ = to.send((i, asker(&p)));
            });
        if let Err(e) = asked {
            tracing::debug!("asking a peer in turn: {e}");
            let _ = tx.send((i, ask(&peers[i])));
        }
    }
    drop(tx);
    rx.iter()
        .find_map(|(i, answer)| answer.and_then(|a| take(&peers[i], a)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Over a slow link a small compile beats fetching its large result; a compile time nobody
    /// knows never does.
    #[test]
    fn a_pull_must_beat_the_compile_here() {
        let s = Duration::from_secs;
        assert!(pull_wins(s(1), 5_000));
        assert!(pull_wins(s(5), 5_000));
        assert!(!pull_wins(s(6), 5_000));
        assert!(pull_wins(s(6), 0), "not known");
        assert!(pull_wins(Duration::ZERO, 1));
    }

    /// Compiles here taking several times what they usually do (other programs have the cores)
    /// make a compile here look longer, and none on a peer.
    #[cfg(unix)]
    #[test]
    fn a_slow_machine_makes_no_peer_look_slow() {
        use crate::daemon::conn::Conn;
        use crate::daemon::server::{Daemon, Options};
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&paths.dir).unwrap();
        let opts = Options::for_paths(&paths);
        let d = Daemon::new(&paths, crate::config::Config::default(), opts);
        let st = d.state();
        let (ours, _theirs) = crate::sys::net::UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let hour = Duration::from_secs(3600);
        let conn = Conn::new(ours, reader, hour, hour).unwrap();
        let mut h = Handler::new(st, conn, None);
        let class = class("a");
        let usual = Duration::from_secs(10);
        st.compile_times.record(&class, usual);
        h.admit.class = Some(class);
        let peer = crate::remote::peers::tests::measured("peer", 0.5);
        let (here, there) = (h.expected().unwrap(), h.there(&peer).unwrap());
        assert!(there < here, "{there:?} against {here:?}");
        for _ in 0..50 {
            st.tuning.observe(Estimate::Compile, usual, usual * 3);
        }
        let slow = h.expected().unwrap();
        assert!(slow > here * 2, "{slow:?} against {here:?}");
        let after = h.there(&peer).unwrap();
        assert!(
            after.abs_diff(there) < here / 10,
            "{after:?}, was {there:?}"
        );
    }

    /// A unit for another target that something of this host's goes into says so, and not that
    /// peers lack the target.
    #[test]
    fn a_unit_bound_to_this_host_says_why() {
        let why = job_client::NotEligible("a proc-macro");
        let k = goes_nowhere("t-t-t", Some(&why));
        assert_eq!(k.word, "stays here");
        assert_eq!(k.detail, "for t-t-t, no peer may compile a proc-macro");
        assert_eq!(goes_nowhere("t-t-t", None).word, "no toolchain");
    }

    /// A leader whose wrapper is stopped after it was told to compile and before it says
    /// `Started` is demoted: its followers don't wait until its build goes on.
    #[cfg(unix)]
    #[test]
    fn a_wrapper_stopped_before_started_is_demoted() {
        use crate::daemon::conn::Conn;
        use crate::daemon::procwatch::{Peer, StallCause, start_time};
        use crate::daemon::server::{Daemon, Options};
        use crate::daemon::slots::{BuildId, Kind};
        use crate::sys::net::UnixStream;
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&paths.dir).unwrap();
        let mut opts = Options::for_paths(&paths);
        opts.liveness_every = Duration::from_millis(20);
        opts.stopped_for = Duration::from_millis(100);
        let d = Daemon::new(&paths, crate::config::Config::default(), opts);
        let st = d.state();
        let argv = crate::test_util::os(&["--crate-name", "x", "--crate-type", "lib", "x.rs"]);
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let roots = key::Roots::of(&args, &[]);
        let unit = Unit {
            args,
            tools: vec![PathBuf::from("rustc")],
            env: Vec::new(),
            roots,
            prekey: [0; 32],
            tc: Arc::new(crate::toolchain::Toolchain {
                fingerprint: [1; 32],
                cross_base: [0; 32],
                link_tools: [0; 32],
                host: "aarch64-apple-darwin".into(),
                release: "1.100.1".into(),
                commit: "c".into(),
                sysroot: PathBuf::from("/sysroot"),
            }),
        };
        let store = st.stores.store_for(None).unwrap();
        let Role::Leader(lease) = st.flights.join([7; 32], key::Roots::default()) else {
            panic!("not the leader");
        };
        let build = BuildId {
            cargo_pid: 0,
            target_dir: PathBuf::new(),
        };
        let slot = (st.admission)
            .try_acquire_for(Kind::Local, &build, 0)
            .expect("a free slot");
        let mut wrapper = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = wrapper.id() as crate::sys::Pid;
        let peer = Peer {
            pid,
            uid: crate::sys::euid(),
            start: start_time(pid),
        };
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let reader = ours.try_clone().unwrap();
        let hour = Duration::from_secs(3600);
        let conn = Conn::new(ours, reader, hour, hour).unwrap();
        let flight = lease.flight().clone();
        let stopping = std::thread::spawn(move || {
            let told = crate::protocol::read_frame::<_, ServerMsg>(&mut theirs).unwrap();
            assert!(matches!(told, ServerMsg::RunLocal { .. }), "{told:?}");
            // SAFETY: a signal to our own child, not reaped yet.
            assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
            let until = Instant::now() + Duration::from_secs(20);
            while flight.outcome().is_none() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            // `theirs` closes here: the leader's handler ends.
            flight.outcome()
        });
        let ended = Handler::new(st, conn, Some(peer)).lead_local(&unit, &store, lease, slot);
        let outcome = stopping.join();
        wrapper.kill().unwrap();
        wrapper.wait().unwrap();
        assert!(ended.is_err(), "its wrapper went away");
        assert_eq!(
            outcome.unwrap(),
            Some(Outcome::Stalled(StallCause::Stopped))
        );
    }

    /// With several peers holding the result, only the first to answer is pulled from
    /// (one `take`), and nothing waits for a peer that has not answered (a hung one here).
    /// A miss in `take` (its key differs there) moves on to the next answer.
    #[test]
    fn first_answer_takes_one_and_waits_for_no_loser() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        // Peer 0 hangs until released; peers 1 and 2 answer at once.
        let (release, hung) = mpsc::channel::<()>();
        let hung = Arc::new(Mutex::new(hung));
        let ask = {
            let hung = hung.clone();
            move |p: &usize| {
                if *p == 0 {
                    let _ = hung.lock().unwrap().recv();
                }
                Some(*p * 10)
            }
        };
        let takes = AtomicUsize::new(0);
        let start = Instant::now();
        let got = first_answer(&[0usize, 1, 2], ask.clone(), |p, a| {
            takes.fetch_add(1, Ordering::SeqCst);
            Some((*p, a))
        });
        assert!(matches!(got, Some((1 | 2, 10 | 20))), "{got:?}");
        assert_eq!(
            takes.load(Ordering::SeqCst),
            1,
            "one pull, not one per holder"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "waited for the hung peer"
        );
        // A miss moves on; no answer at all is none.
        let takes = AtomicUsize::new(0);
        let got = first_answer(&[1usize, 2], ask.clone(), |p, a| {
            takes.fetch_add(1, Ordering::SeqCst);
            (takes.load(Ordering::SeqCst) == 2).then_some((*p, a))
        });
        assert!(
            got.is_some() && takes.load(Ordering::SeqCst) == 2,
            "{got:?}"
        );
        let none: Option<()> = first_answer(
            &[1usize, 2],
            |_: &usize| None::<u8>,
            |_, _| panic!("nothing to take"),
        );
        assert!(none.is_none());
        drop(release);
    }

    /// A remote compile's outputs are restored only as a whole list of the unit's own: its
    /// expected outputs and the unpacked debuginfo named after it, each once. A list that names
    /// another file of its out dir (another crate's artifact), or one path twice, writes nothing.
    #[test]
    fn restore_writes_only_the_units_own_outputs() {
        use std::ffi::OsString;
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let hc = crate::hashcache::HashCache::new();
        let deps = td.path().join("t/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let argv: Vec<OsString> = [
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "--emit=link",
            "-C",
            "extra-filename=-abc",
            "--out-dir",
            deps.to_str().unwrap(),
            "src/lib.rs",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let env: Vec<(String, String)> = Vec::new();
        let roots = key::Roots::of(&args, &env);
        let unit = Unit {
            args,
            tools: vec![PathBuf::from("rustc")],
            env,
            roots,
            prekey: [0; 32],
            tc: Arc::new(crate::toolchain::Toolchain {
                fingerprint: [1; 32],
                cross_base: [0; 32],
                link_tools: [0; 32],
                host: "aarch64-apple-darwin".into(),
                release: "1.100.1".into(),
                commit: "c".into(),
                sysroot: PathBuf::from("/sysroot"),
            }),
        };
        let src = td.path().join("blob");
        std::fs::write(&src, b"peer bytes").unwrap();
        let digest = store.put_blob(&src).unwrap();
        let out = |p: &Path| RemoteOutput {
            path: p.display().to_string(),
            digest,
            executable: false,
            size: 10,
            within: None,
        };
        let rlib = deps.join("libx-abc.rlib");
        let object = deps.join("x-abc.x.0123-cgu.0.rcgu.o");
        let other = deps.join("liby-def.rlib");
        std::fs::write(&other, b"y's rlib").unwrap();
        for list in [vec![out(&rlib), out(&other)], vec![out(&rlib), out(&rlib)]] {
            assert!(restore_outputs(&store, &hc, &unit, &list, None, &|| {}).is_err());
            assert!(!rlib.exists(), "nothing written before the list is checked");
        }
        assert_eq!(std::fs::read(&other).unwrap(), b"y's rlib");
        let list = [out(&rlib), out(&object)];
        let paths = restore_outputs(&store, &hc, &unit, &list, None, &|| {}).unwrap();
        assert_eq!(paths, vec![rlib.clone(), object.clone()]);
        assert_eq!(std::fs::read(&rlib).unwrap(), b"peer bytes");
        assert_eq!(std::fs::read(&object).unwrap(), b"peer bytes");
    }

    /// The rmeta streamed during a remote job is not rewritten when the outputs are restored:
    /// a dependent compiling against it already would see it changed (and not be stored).
    #[test]
    fn restore_keeps_an_identical_output() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let hc = crate::hashcache::HashCache::new();
        let src = td.path().join("src");
        std::fs::write(&src, b"rmeta bytes").unwrap();
        let digest = store.put_blob(&src).unwrap();
        let out = td.path().join("libx.rmeta");
        let o = RemoteOutput {
            path: out.display().to_string(),
            digest,
            executable: false,
            size: 11,
            within: None,
        };
        ingest::write_atomic(&out, b"rmeta bytes", 0o644).unwrap();
        let ino = crate::sys::fs::stat(&out).unwrap().ino;
        restore_one(&store, &hc, &out, &o, &|| {}).unwrap();
        assert_eq!(crate::sys::fs::stat(&out).unwrap().ino, ino, "rewritten");
        // A different file there is replaced.
        ingest::write_atomic(&out, b"other bytes", 0o644).unwrap();
        restore_one(&store, &hc, &out, &o, &|| {}).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"rmeta bytes");
    }

    /// A class that failed on a peer for want of files stays here until
    /// something new would ship (a manifest of its own, or another hint than the failed
    /// attempt's), or a while has passed.
    #[test]
    fn class_notes_keep_a_failed_class_local_until_news() {
        let notes = ClassNotes::default();
        let c = UnitClass {
            krate: "core_lib".into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=2".into(),
            ..Default::default()
        };
        let m = crate::depinfo::DepInfo {
            files: vec!["/w/shared/data.txt".into()],
            env: vec![],
        };
        let now = SystemTime::now();
        let stays = |manifest: bool| notes.keep_local(&c, manifest, now);
        assert!(!stays(false), "never failed");
        assert_eq!(notes.hint(&c), None);
        // Failed without a hint: stays here, until the class has one.
        notes.failed_unshipped_here(&c, None, now);
        assert!(notes.failed_unshipped(&c, now));
        assert!(stays(false));
        assert!(!stays(true), "its own manifest ships");
        notes.record_hint(&c, m.clone());
        assert_eq!(notes.hint(&c), Some(m.clone()));
        assert!(!stays(false), "a hint the attempt lacked");
        // Failed with that hint too: stays here, until a manifest of its own.
        notes.failed_unshipped_here(&c, Some(hint_mark(&m)), now);
        assert!(stays(false));
        assert!(!stays(true));
        // A compile here read a file more: the next has it.
        let more = crate::depinfo::DepInfo {
            files: vec!["/w/shared/more.txt".into(), "/w/shared/data.txt".into()],
            env: vec![],
        };
        notes.record_hint(&c, more.clone());
        assert!(!stays(false), "the hint has news");
        // It fails with all it reads: stays here for a while.
        notes.failed_unshipped_here(&c, Some(hint_mark(&more)), now);
        assert!(stays(false));
        assert!(!notes.keep_local(&c, false, now + SCRATCH_BOUND_FOR));
        assert!(!notes.failed_unshipped(&c, now + SCRATCH_BOUND_FOR));
        // The third time in a row: six hours.
        assert!(notes.failed_unshipped(&c, now + Duration::from_secs(5 * 3600)));
        assert!(!notes.failed_unshipped(&c, now + Duration::from_secs(7 * 3600)));
        assert_eq!(stays_for(1), Duration::from_secs(600));
        assert_eq!(stays_for(99), SCRATCH_BOUND_FOR);
    }

    /// Sent when it is expected to finish sooner there: the wait here counts, and so does
    /// the peer's speed (a faster peer takes a unit with no wait here).
    /// A unit on its build's critical path stays here only while it can start now; waiting,
    /// it goes where it finishes sooner, its small slack counted as any unit's.
    #[test]
    fn a_critical_unit_that_would_wait_is_compared_like_any_other() {
        let s = |n| Some(Duration::from_secs(n));
        assert!(critical_stays(true, true));
        assert!(!critical_stays(true, false));
        assert!(!critical_stays(false, true));
        let sends = |critical, starts_now, there| {
            !critical_stays(critical, starts_now) && worth_sending(s(10), s(20), s(0), there)
        };
        assert!(!sends(true, true, s(5)), "starts here now: stays");
        assert!(
            sends(true, false, s(25)),
            "waits 20 s here: 25 s there is sooner"
        );
        assert!(
            !sends(true, false, s(35)),
            "35 s there is later than 30 s here"
        );
        // A 2 s critical unit behind a head waiting on memory, a peer at 1 s fixed cost and
        // a third of the time: sent.
        let wait = Some(crate::daemon::slots::QUEUE_SAFETY);
        let ms = |n| Some(Duration::from_millis(n));
        assert!(!critical_stays(true, false) && worth_sending(ms(2000), wait, None, ms(1700)));
    }

    /// A copy still on its way counts its estimate from placement less the time since; one
    /// compiling there the rest of its compile; one whose rustc exited only its way back. It
    /// is kept when that is less than a compile here.
    #[test]
    fn a_copy_is_kept_when_it_is_expected_to_finish_first() {
        let s = Duration::from_secs;
        let e = CopyEstimate {
            here: s(10),
            placed: s(30),
            compile: s(8),
            pull: s(1),
        };
        assert_eq!(copy_left(&e, s(5), None, false), s(25));
        assert_eq!(
            copy_left(&e, s(28), None, false),
            s(9),
            "at least compile and pull"
        );
        assert_eq!(copy_left(&e, s(12), Some(s(6)), false), s(3));
        assert_eq!(copy_left(&e, s(40), Some(s(20)), false), s(1));
        assert_eq!(copy_left(&e, s(1), None, true), s(1));
        let keep = |sent, ready, exited| copy_left(&e, sent, ready, exited) < e.here;
        assert!(!keep(s(5), None, false), "still shipping: cancelled");
        assert!(
            keep(s(12), Some(s(6)), false),
            "mostly compiled there: kept"
        );
        assert!(
            keep(s(12), Some(s(0)), false),
            "just started there: 9 s against 10 s"
        );
        let slower = CopyEstimate {
            compile: s(12),
            ..e
        };
        assert!(!(copy_left(&slower, s(12), Some(s(1)), false) < e.here));
        assert!(keep(s(1), None, true));
        let slow_way_back = CopyEstimate { pull: s(12), ..e };
        assert!(!(copy_left(&slow_way_back, s(1), None, true) < e.here));
    }

    #[test]
    fn worth_sending_only_when_it_finishes_sooner_there() {
        let ms = Duration::from_millis;
        assert!(
            worth_sending(None, None, None, None),
            "nothing measured yet"
        );
        assert!(
            worth_sending(Some(ms(50)), None, None, None),
            "peer not measured"
        );
        assert!(
            worth_sending(None, None, None, Some(ms(500))),
            "a unit never seen"
        );
        // Same speed, 0.5 s overhead: 2 s here against 2.5 s there.
        assert!(!worth_sending(Some(ms(2000)), None, None, Some(ms(2500))));
        // A peer twice as fast: 2 s here against 0.5 + 1 s there.
        assert!(worth_sending(Some(ms(2000)), None, None, Some(ms(1500))));
        // The wait for a local token counts.
        assert!(!worth_sending(
            Some(ms(300)),
            Some(ms(100)),
            None,
            Some(ms(800))
        ));
        assert!(
            worth_sending(Some(ms(300)), Some(ms(600)), None, Some(ms(800))),
            "a long queue"
        );
        // A unit that may finish later without delaying its build goes to a slower peer.
        assert!(worth_sending(
            Some(ms(2000)),
            None,
            Some(ms(1000)),
            Some(ms(2500))
        ));
    }

    /// A remote leader's output reaches its flight before its exit, as a
    /// local leader's does: a committed follower that moves on from a leader stuck in ingest
    /// (`Stuck` after `stall`) has the leader's stdout and its stderr after the rmeta.
    #[test]
    fn remote_leader_output_published_before_its_exit() {
        use crate::daemon::flight::{Event, Flights, Next, Role};
        let flights = Flights::new();
        let Role::Leader(lease) = flights.join([3u8; 32], crate::key::Roots::default()) else {
            panic!("expected a leader");
        };
        let flight = lease.flight().clone();
        let mut cursor = flight.subscribe();
        let rest = vec![b"warning: late\n".to_vec(), b"link line\n".to_vec()];
        remote_exited(&flight, &[], b"out", &rest);
        // Ingest then hangs: the follower gets everything up to its exit, then `Stuck`.
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        loop {
            match cursor.wait(Duration::ZERO, &|| false) {
                Next::Event(Event::Stdout(b)) => stdout.extend(b),
                Next::Event(Event::Stderr(l)) => stderr.push(l),
                Next::Event(Event::LeaderExited(0)) => {}
                Next::Stuck(0) => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(stdout, b"out");
        assert_eq!(stderr, rest);
        drop(lease);
    }

    #[test]
    fn compile_times_average_per_class() {
        let t = CompileTimes::default();
        let c = |k: &str| UnitClass {
            krate: k.into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=0".into(),
            ..Default::default()
        };
        assert_eq!(t.expected(&c("a")), None);
        t.record(&c("a"), Duration::from_millis(400));
        assert_eq!(t.expected(&c("a")), Some(Duration::from_millis(400)));
        t.record(&c("a"), Duration::from_millis(800));
        assert_eq!(t.expected(&c("a")), Some(Duration::from_millis(500)));
        assert_eq!(t.expected(&c("b")), None);
    }

    /// A time worked out from a peer's stands in until the class compiles here, and never counts
    /// as measured here, after a restart neither; a file saved without the marks still loads.
    #[test]
    fn a_time_from_a_peer_is_not_one_measured_here() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(COMPILE_TIMES_FILE);
        let (a, b, s) = (class("a"), class("b"), Duration::from_secs);
        let t = CompileTimes::open(&path);
        t.record(&b, s(2));
        t.record_from_peer(&a, s(16));
        t.record_from_peer(&b, s(16));
        t.save();
        // An earlier version reads the times.
        let old: Vec<SavedCost> = crate::daemon::keep::load(&path, COMPILE_TIMES_KIND).unwrap();
        assert_eq!(old.len(), 2);
        let t = CompileTimes::open(&path);
        assert_eq!((t.expected(&a), t.measured(&a)), (Some(s(16)), None));
        assert_eq!((t.expected(&b), t.measured(&b)), (Some(s(2)), Some(s(2))));
        // The first compile here takes its place.
        t.record(&a, s(4));
        assert_eq!((t.expected(&a), t.measured(&a)), (Some(s(4)), Some(s(4))));
        crate::daemon::keep::save(&path, COMPILE_TIMES_KIND, &old).unwrap();
        assert_eq!(CompileTimes::open(&path).expected(&b), Some(s(2)));
    }

    /// The average over the classes, each counted once; 3 s before any is known. A later compile
    /// moves it once it is worked out again.
    #[test]
    fn compile_times_average_over_the_classes() {
        let s = Duration::from_secs;
        let t = CompileTimes::default();
        assert_eq!(t.average(), s(3));
        t.record(&class("a"), s(1));
        assert_eq!(t.average(), s(3), "kept for a moment");
        let again = || *t.average.lock().unwrap() = None;
        again();
        assert_eq!(t.average(), s(1));
        t.record(&class("b"), s(9));
        again();
        assert_eq!(t.average(), s(5));
    }

    /// Past its cap, the history drops the class recorded least recently, not all of them;
    /// the order survives a restart.
    #[test]
    fn compile_times_drop_the_least_recent_class_past_the_cap() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(COMPILE_TIMES_FILE);
        let t = CompileTimes::open(&path);
        let s = Duration::from_secs;
        for i in 0..COMPILE_TIMES_CAP {
            t.record(&class(&format!("c{i}")), s(1));
        }
        t.record(&class("c0"), s(2));
        t.save();
        let t = CompileTimes::open(&path);
        t.record(&class("new"), s(3));
        assert_eq!(t.expected(&class("c1")), None, "the least recent went");
        assert_eq!(t.expected(&class("c0")), Some(Duration::from_millis(1250)));
        assert_eq!(t.expected(&class("c2")), Some(s(1)));
        assert_eq!(t.expected(&class("new")), Some(s(3)));
    }

    /// Compile times and bytes saved to a file come back when it is opened again; an
    /// unreadable file opens empty.
    #[test]
    fn compile_times_survive_a_restart() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(COMPILE_TIMES_FILE);
        let c = UnitClass {
            krate: "a".into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=0".into(),
            ..Default::default()
        };
        let t = CompileTimes::open(&path);
        t.record(&c, Duration::from_millis(1500));
        t.record_bytes(&c, 4096);
        t.save();
        let again = CompileTimes::open(&path);
        assert_eq!(again.expected(&c), Some(Duration::from_millis(1500)));
        assert_eq!(again.bytes(&c), Some(4096));
        std::fs::write(&path, b"\xff\xff").unwrap();
        assert_eq!(CompileTimes::open(&path).expected(&c), None);
        // What fits the types but carries no mark of its format is not read as if it did.
        let bare: Vec<SavedCost> = vec![(c.clone(), Some(1), None, None, None)];
        std::fs::write(&path, postcard::to_stdvec(&bare).unwrap()).unwrap();
        assert_eq!(CompileTimes::open(&path).expected(&c), None);
    }

    fn class(k: &str) -> UnitClass {
        UnitClass {
            krate: k.into(),
            crate_types: vec!["lib".into()],
            profile: "opt=0,debug=2".into(),
            ..Default::default()
        }
    }

    /// The hints, the classes that failed unshipped, the scratch-bound classes and the
    /// pre-keys kept here or bound to their roots come back when the notes are opened again (a
    /// daemon restart); an unreadable file opens empty.
    #[test]
    fn class_notes_survive_a_restart() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(CLASS_NOTES_FILE);
        let (c, d) = (class("core_lib"), class("registry"));
        let hint = crate::depinfo::DepInfo {
            files: vec!["/w/docs/generated/pages.json".into()],
            env: vec![("APP_NOQ".into(), None)],
        };
        let now = SystemTime::now();
        let notes = ClassNotes::open(&path);
        notes.record_hint(&c, hint.clone());
        notes.failed_unshipped_here(&c, None, now);
        notes.named_scratch(&d, now);
        notes.compiled_here(&c, true, now);
        notes.keep_prekey(&[7; 32], now);
        notes.link_failed_there(&c, [1; 16], now);
        notes.roots_bound(&[9; 32], now);
        notes.own_env_failed(&d, &[1; 32], now);
        notes.save();
        let again = ClassNotes::open(&path);
        assert!(!again.takes_own_env(&d, &[2; 32], now));
        assert!(again.takes_own_env(&c, &[2; 32], now));
        assert_eq!(again.hint(&c), Some(hint));
        assert!(again.failed_unshipped(&c, now));
        assert!(again.scratch_bound(&d, now));
        assert!(!again.scratch_bound(&c, now));
        assert!(again.bound_here(&c, now) && !again.bound_here(&d, now));
        assert!(again.prekey_kept(&[7; 32], now));
        assert!(again.link_failed_on(&c, [1; 16], now));
        assert!(!again.link_failed_on(&d, [1; 16], now));
        assert!(!again.prekey_kept(&[8; 32], now));
        assert!(again.bound_to_roots(&[9; 32], now));
        assert!(!again.bound_to_roots(&[7; 32], now));
        let later = now + SCRATCH_BOUND_FOR + Duration::from_secs(1);
        assert!(!again.bound_to_roots(&[9; 32], later));
        std::fs::write(&path, b"\xff\xff").unwrap();
        assert_eq!(ClassNotes::open(&path).hint(&c), None);
    }

    /// One failure of a class with this machine's own paths says little, two in a row do.
    #[test]
    fn own_paths_are_given_up_after_two_failures_in_a_row() {
        let (notes, c, k, now) = (
            ClassNotes::default(),
            class("xtask"),
            [1; 32],
            SystemTime::now(),
        );
        notes.own_env_doubted(&c, &k, now);
        assert!(notes.takes_own_env(&c, &k, now));
        notes.own_env_fine(&c, &k);
        notes.own_env_doubted(&c, &k, now);
        assert!(notes.takes_own_env(&c, &k, now));
        notes.own_env_doubted(&c, &[2; 32], now);
        assert!(!notes.takes_own_env(&c, &k, now));
    }

    /// Notes of the format before are taken, but for the classes no peer compiles with this
    /// machine's own paths.
    #[test]
    fn class_notes_of_the_format_before_are_taken() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(CLASS_NOTES_FILE);
        let (c, d, now) = (class("core_lib"), class("xtask"), SystemTime::now());
        let secs = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let notes: SavedNotes = (
            vec![],
            vec![],
            vec![(c.clone(), secs)],
            vec![],
            vec![],
            vec![],
        );
        let bound: SavedBound = (vec![(d.clone(), secs)], vec![((d.clone(), None), secs)]);
        crate::daemon::keep::save(&path, CLASS_NOTES_BEFORE, &(notes, bound)).unwrap();
        let got = ClassNotes::open(&path);
        assert!(got.scratch_bound(&c, now) && got.bound_here(&d, now));
        assert!(got.takes_own_env(&d, &[0; 32], now));
    }

    /// A class bound by a compile here goes again after one that isn't; a peer's note stays, as
    /// a compile here doesn't show what a peer's names. Of a file that doesn't tell the two
    /// apart, neither is taken, and the rest is.
    #[test]
    fn a_clean_compile_here_lifts_its_own_note_only() {
        let notes = ClassNotes::default();
        let (c, now) = (class("displaydoc"), SystemTime::now());
        notes.compiled_here(&c, true, now);
        assert!(notes.bound_here(&c, now));
        assert!(!notes.bound_here(&c, now + SCRATCH_BOUND_FOR));
        notes.named_scratch(&c, now);
        notes.compiled_here(&c, false, now);
        assert!(!notes.bound_here(&c, now) && notes.scratch_bound(&c, now));
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(CLASS_NOTES_FILE);
        let (here, there) = (class("cexpr"), class("displaydoc"));
        let saved = ClassNotes::open(&path);
        saved.compiled_here(&here, true, now);
        saved.named_scratch(&there, now);
        saved.save();
        let again = ClassNotes::open(&path);
        assert!(again.bound_here(&here, now) && !again.scratch_bound(&here, now));
        assert!(again.scratch_bound(&there, now) && !again.bound_here(&there, now));
    }

    /// A class whose output on a peer named the peer's paths stays here for
    /// [`SCRATCH_BOUND_FOR`], then may go again.
    #[test]
    fn scratch_bound_class_stays_here_for_a_while() {
        let notes = ClassNotes::default();
        let c = class("foundation_registry");
        let then = SystemTime::now();
        assert!(!notes.scratch_bound(&c, then));
        notes.named_scratch(&c, then);
        assert!(notes.scratch_bound(&c, then + Duration::from_secs(3600)));
        assert!(!notes.scratch_bound(&c, then + SCRATCH_BOUND_FOR));
    }

    /// A build script whose output on a peer named the peer's paths, or whose link or unshipped
    /// compile failed there, keeps only its own pre-key here: the other packages' build
    /// scripts, of the same class, still go.
    #[test]
    fn scratch_bound_build_script_keeps_only_its_prekey() {
        let notes = ClassNotes::default();
        let c = UnitClass {
            krate: "build_script_build".into(),
            crate_types: vec!["bin".into()],
            profile: "opt=0,debug=0".into(),
            ..Default::default()
        };
        let now = SystemTime::now();
        notes.keep_prekey(&[3; 32], now);
        notes.named_scratch(&c, now);
        assert!(!notes.scratch_bound(&c, now));
        assert!(notes.prekey_kept(&[3; 32], now));
        assert!(!notes.prekey_kept(&[4; 32], now));
        notes.lock().scratch_bound.insert(c.clone(), now);
        assert!(!notes.scratch_bound(&c, now));
        notes.link_failed_there(&c, [1; 16], now);
        assert!(!notes.link_failed_on(&c, [1; 16], now));
        notes.failed_unshipped_here(&c, None, now);
        assert!(!notes.failed_unshipped(&c, now));
        assert!(!notes.keep_local(&c, false, now));
    }

    /// A pre-key whose result failed a peer's checks, or whose output here named its roots,
    /// stays here for [`SCRATCH_BOUND_FOR`], then may go again; another pre-key goes.
    #[test]
    fn kept_prekey_stays_here_for_a_while() {
        let notes = ClassNotes::default();
        let then = SystemTime::now();
        assert!(!notes.prekey_kept(&[1; 32], then));
        notes.keep_prekey(&[1; 32], then);
        assert!(notes.prekey_kept(&[1; 32], then + Duration::from_secs(3600)));
        assert!(!notes.prekey_kept(&[2; 32], then));
        assert!(!notes.prekey_kept(&[1; 32], then + SCRATCH_BOUND_FOR));
    }

    /// A class whose link failed on a peer keeps off that one for [`SCRATCH_BOUND_FOR`], then
    /// may go again.
    #[test]
    fn link_failed_class_keeps_off_that_peer_for_a_while() {
        let notes = ClassNotes::default();
        let c = class("app");
        let then = SystemTime::now();
        let (a, b) = ([1; 16], [2; 16]);
        assert!(!notes.link_failed_on(&c, a, then));
        notes.link_failed_there(&c, a, then);
        assert!(notes.link_failed_on(&c, a, then + Duration::from_secs(3600)));
        assert!(
            !notes.link_failed_on(&c, b, then),
            "another peer may have it"
        );
        assert!(!notes.link_failed_on(&c, a, then + SCRATCH_BOUND_FOR));
    }

    /// A job's errors on a peer are taken as the result once; the same job failing so again
    /// compiles here.
    #[test]
    fn a_jobs_errors_are_taken_once() {
        let notes = ClassNotes::default();
        assert!(notes.first_error(&[1; 32]));
        assert!(!notes.first_error(&[1; 32]));
        assert!(notes.first_error(&[2; 32]));
    }

    /// A class's hint keeps what the compile read outside its package dir (the walk finds the
    /// rest) and the names of the variables it read, without their values.
    #[cfg(unix)]
    #[test]
    fn hint_keeps_what_lies_outside_the_package() {
        let w = std::path::Path::new("/w");
        let args = crate::args::parse(
            &crate::test_util::os(&[
                "--crate-name",
                "app",
                "apps/app/src/lib.rs",
                "--crate-type",
                "lib",
            ]),
            w,
        )
        .unwrap();
        let env = vec![("CARGO_MANIFEST_DIR".to_string(), "/w/apps/app".to_string())];
        let roots = crate::key::Roots::of(&args, &env);
        let unit = Unit {
            args,
            tools: vec![PathBuf::from("rustc")],
            env,
            roots: roots.clone(),
            prekey: [0; 32],
            tc: Arc::new(crate::toolchain::Toolchain {
                fingerprint: [1; 32],
                cross_base: [0; 32],
                link_tools: [0; 32],
                host: "aarch64-apple-darwin".into(),
                release: "1.100.1".into(),
                commit: "c".into(),
                sysroot: PathBuf::from("/sysroot"),
            }),
        };
        let abs = crate::depinfo::DepInfo {
            files: vec![
                "/w/apps/app/src/lib.rs".into(),
                "/w/apps/app/src/../../../docs/generated/pages.json".into(),
                "/w/docs/x.md".into(),
            ],
            env: vec![("SECRET".into(), Some("v".into()))],
        };
        let manifest = crate::daemon::ingest::normalize_manifest(&abs, &roots).unwrap();
        let hint = hint_of(&manifest, &unit);
        let files = crate::daemon::ingest::resolve_manifest(&hint, &roots);
        assert_eq!(
            files,
            [
                PathBuf::from("/w/apps/app/src/../../../docs/generated/pages.json"),
                PathBuf::from("/w/docs/x.md")
            ]
        );
        assert_eq!(hint.env, [("SECRET".to_string(), None)]);
    }
}
