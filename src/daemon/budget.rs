//! The storage folder's budget: the store, the target-dir pools and the build dirs
//! (`<storage>/build/<workspace path hash>`) together stay within one budget sized from the
//! drive ([`auto_budget`]): at most `storage_share` percent of it ([`SHARE_PERCENT`] by default).
//!
//! A workspace is a build dir `<storage>/build/<a>/<b>` (cargo's `{workspace-path-hash}`) or a
//! pool slot `<storage>/pools/<base>/slot-<n>`. Only the folder's own parts are measured, and
//! only its workspaces are pruned or reclaimed; a workspace's last use is the latest recorded
//! for target dirs in it and [`last_built`], so one no request recorded is judged too.
//!
//! A budget pass that finds the folder over its budget frees the cheapest bytes first, down
//! to [`LOW_WATER_PERCENT`] of it ([`order`], [`store_cap`]):
//! 1. workspaces whose checkout is gone, then workspaces not built for long;
//! 2. superseded units of the workspaces left, least recently used workspace first, where they
//!    hold enough to be worth a prune ([`prune_least`]);
//! 3. the store's coldest entries: its cap lowered to what the rest leaves, down to
//!    [`store_share`];
//! 4. workspaces idle for a shorter while, least recently used first;
//! 5. more of the store, down to `1/`[`STORE_FLOOR_DIVISOR`] of its own cap.
//!
//! Under its budget too, the store's cap is what the rest leaves of the budget, more than its
//! own cap if that is what is left, and never more than `cache_size_gb` when that is set. The cap
//! counts the bytes of the store's blobs no build dir shares; the blocks it shares with build
//! dirs count once, as the store's.
//!
//! Target dirs elsewhere on the folder's drive that mmrc built into (`--target-dir`, a project's
//! own `target`) count toward the budget too, and are workspaces of their own
//! ([`Workspace::outside`]): only those the daemon has a record of.
//!
//! The build dirs and pools are measured by what deleting them frees ([`count`]), and a pass
//! reads again only the dirs that changed since the last and those holding files whose blocks
//! other files share ([`Sizes`]).

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// The folder takes at most this share of its drive, in percent, unless `storage_share` says
/// another.
pub const SHARE_PERCENT: u64 = 50;

/// The least `storage_share` may say, in percent.
pub const SHARE_MIN_PERCENT: u64 = 5;

/// The most `storage_share` may say, in percent.
pub const SHARE_MAX_PERCENT: u64 = 95;

/// The folder's budget leaves at least this share of the drive free, in percent (counting what
/// the folder holds now as its own).
pub const RESERVE_PERCENT: u64 = 15;

/// With less than this share of the drive free, in percent, the store gives up its coldest
/// entries at once, not at the next pass ([`short_of_reserve`]).
pub const LOW_PERCENT: u64 = 10;

/// The budget is never less than this share of the drive, in percent.
pub const FLOOR_PERCENT: u64 = 5;

/// A pass over budget frees down to this share of the budget, in percent.
pub const LOW_WATER_PERCENT: u64 = 90;

/// The store's cap is lowered to no less than its own cap divided by this.
pub const STORE_FLOOR_DIVISOR: u64 = 4;

/// [`store_share`]: the store's own cap divided by this.
const STORE_SHARE_DIVISOR: u64 = 2;

/// The build dirs' subdir of the storage folder.
pub const BUILD: &str = "build";

/// The pools' subdir of the storage folder.
pub const POOLS: &str = "pools";

/// The budget of a storage folder on a drive of `volume` bytes with `free` bytes free, the
/// folder holding `used`, taking at most `share` percent of the drive:
/// `min(share of the drive, used + free - 15% of the drive)`, at least 5% of the drive.
pub fn auto_budget(volume: u64, free: u64, used: u64, share: u64) -> u64 {
    let pct = |p: u64| volume / 100 * p;
    pct(share)
        .min(
            used.saturating_add(free)
                .saturating_sub(pct(RESERVE_PERCENT)),
        )
        .max(pct(FLOOR_PERCENT))
}

/// What a drive of `volume` bytes with `free` bytes free is short of [`RESERVE_PERCENT`], once
/// it has less than [`LOW_PERCENT`] free (`None`: enough is free to wait for a pass).
pub fn short_of_reserve(volume: u64, free: u64) -> Option<u64> {
    let pct = |p: u64| volume / 100 * p;
    (free < pct(LOW_PERCENT)).then(|| pct(RESERVE_PERCENT) - free)
}

/// The free bytes a drive of `volume` bytes has once nothing is short ([`RESERVE_PERCENT`]).
pub fn reserve(volume: u64) -> u64 {
    volume / 100 * RESERVE_PERCENT
}

/// What a drive of `volume` bytes with `free` bytes free is short of [`LOW_PERCENT`] free.
pub fn short_of_low(volume: u64, free: u64) -> u64 {
    (volume / 100 * LOW_PERCENT).saturating_sub(free)
}

/// The cap of the store, its own cap `own` and charged `charged` bytes, that frees `short`
/// bytes: never less than `own / STORE_FLOOR_DIVISOR`.
pub fn cap_making_room(charged: u64, short: u64, own: u64) -> u64 {
    charged.saturating_sub(short).max(own / STORE_FLOOR_DIVISOR)
}

/// The free bytes below which a drive has room for one compile at a time ([`compiles_on`]).
const ONE_AT_A_TIME: u64 = 4 << 30;

/// The free bytes each further compile at a time needs ([`compiles_on`]): what a large link and
/// its incremental state write.
const PER_COMPILE: u64 = 2 << 30;

/// With this share of a drive free, in percent, it holds no compile back ([`compiles_on`]).
const ALL_AT_PERCENT: u64 = 5;

/// How many compiles that write to a drive of `volume` bytes with `free` bytes free may run at
/// once on a machine of `cores` slots: one more for each [`PER_COMPILE`] above
/// [`ONE_AT_A_TIME`], and always one, so that work goes on, if slowly, when nothing more can be
/// freed. `None`: as many as there are slots. On a small drive both figures are less, so that no
/// drive with 5% of it free holds a compile back.
pub fn compiles_on(volume: u64, free: u64, cores: u32) -> Option<u32> {
    if volume == 0 {
        return None;
    }
    let cores = u64::from(cores.max(1));
    let all = volume / 100 * ALL_AT_PERCENT;
    let one = ONE_AT_A_TIME.min(all / 2);
    let each = PER_COMPILE.min((all - one) / cores).max(1);
    let n = 1 + free.saturating_sub(one) / each;
    (n < cores).then(|| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Superseded units holding less than this of a folder's budget `budget` in a workspace, and a
/// workspace that holds less, are left over budget: a prune walks the whole workspace twice, lists all processes three times
/// and holds cargo's locks meanwhile, so a build starting there waits for it. A tidy pass takes
/// them in time.
pub fn prune_least(budget: u64) -> u64 {
    budget / PRUNE_LEAST_DIVISOR
}

/// See [`prune_least`].
const PRUNE_LEAST_DIVISOR: u64 = 10_000;

/// The allocated bytes of `p`'s files, those shared with clones too (following no link).
pub fn allocated_in(p: &Path) -> u64 {
    allocated_up_to(p, u64::MAX)
}

/// [`allocated_in`], or less once at least `enough` is counted: whether `p` holds that much is
/// told without a walk of all of it.
pub fn allocated_up_to(p: &Path, enough: u64) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => allocated_in_dir(p, enough),
        Ok(m) => crate::sys::fs::allocated(&m),
        Err(_) => 0,
    }
}

/// [`allocated_up_to`] of dir `d`.
fn allocated_in_dir(d: &Path, enough: u64) -> u64 {
    let (mut n, mut subdirs) = (0, Vec::new());
    if let Some(all) = crate::sys::fs::list_counts(d) {
        for e in all {
            if e.is_dir {
                subdirs.push(d.join(e.name));
            } else {
                n += e.allocated;
            }
        }
    } else {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            // Neither follows a symlink.
            match e.file_type() {
                Ok(t) if t.is_dir() => subdirs.push(e.path()),
                Ok(_) => n += (e.metadata()).map_or(0, |m| crate::sys::fs::allocated(&m)),
                Err(_) => {}
            }
        }
    }
    for s in subdirs {
        if n >= enough {
            break;
        }
        n += allocated_in_dir(&s, enough - n);
    }
    n
}

/// Where a pass brings a folder over its budget `budget`.
pub fn low_water(budget: u64) -> u64 {
    budget / 100 * LOW_WATER_PERCENT
}

/// What a pass holds the folder to: [`low_water`] once it is over `budget`, else `budget`.
pub fn goal(used: u64, budget: u64) -> u64 {
    if used > budget {
        low_water(budget)
    } else {
        budget
    }
}

/// The store's cap for a folder held to `goal` whose other parts hold `others`: what they
/// leave, above the store's own cap `own` too; never less than `own / STORE_FLOOR_DIVISOR`,
/// and never more than `ceiling` (`cache_size_gb`, when set).
pub fn store_cap(goal: u64, others: u64, own: u64, ceiling: Option<u64>) -> u64 {
    let cap = goal.saturating_sub(others).max(own / STORE_FLOOR_DIVISOR);
    ceiling.map_or(cap, |c| cap.min(c))
}

/// What the store, its own cap `own`, gives up its coldest entries down to before a workspace
/// idle a shorter while is reclaimed: building that again takes more than such an entry does,
/// as links and incremental state are in no store.
pub fn store_share(own: u64) -> u64 {
    own / STORE_SHARE_DIVISOR
}

/// A plain name of a dir in the folder: not hidden, not a trash dir.
fn plain(name: &OsStr) -> bool {
    !name.as_encoded_bytes().starts_with(b".") && !is_trash_name(name)
}

/// The name of one of the janitor's trash dirs (`*.mmrc-trash-*`).
fn is_trash_name(name: &OsStr) -> bool {
    (name.as_encoded_bytes().windows(12)).any(|w| w == b".mmrc-trash-")
}

/// `slot-<n>`.
fn is_slot(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_prefix("slot-"))
        .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
}

/// The workspace of storage folder `storage` that `p` is in (or is): `<storage>/build/<a>/<b>`
/// or `<storage>/pools/<base>/slot-<n>`, else `None`.
pub fn workspace_of(storage: &Path, p: &Path) -> Option<PathBuf> {
    let rel = p.strip_prefix(storage).ok()?;
    let mut names = Vec::new();
    for c in rel.components().take(3) {
        match c {
            Component::Normal(n) => names.push(n),
            _ => return None,
        }
    }
    match names.as_slice() {
        [b, x, y] if *b == BUILD && plain(x) && plain(y) => Some(storage.join(b).join(x).join(y)),
        [p, base, slot] if *p == POOLS && plain(base) && is_slot(slot) => {
            Some(storage.join(p).join(base).join(slot))
        }
        _ => None,
    }
}

/// A workspace dir as measured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    pub dir: PathBuf,
    /// A pool slot (else a build dir).
    pub pool_slot: bool,
    /// Not in the storage folder: a target dir elsewhere that mmrc built into.
    pub outside: bool,
    pub bytes: u64,
}

/// The folder's build dirs and pools as measured: each workspace, and each part's bytes (what
/// is not in a workspace included).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Measured {
    pub workspaces: Vec<Workspace>,
    pub build: u64,
    pub pools: u64,
    /// The target dirs outside the folder.
    pub outside: u64,
}

/// What a walk counts for a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Count {
    /// The bytes deleting it frees.
    pub bytes: u64,
    /// Other files share some of its blocks (clones, hard links): its bytes change when they
    /// go, its dir unchanged.
    pub shared: bool,
}

/// What a walk counts for file `p` (metadata `m`).
pub type Sizer = fn(&Path, &std::fs::Metadata) -> Count;

/// What a walk counts for file `p` (metadata `m`): the bytes of its blocks no clone shares
/// (APFS; btrfs, XFS and bcachefs reflinks; ReFS block clones), else its allocated blocks; a
/// file with several hard links counts an even share at each.
pub fn count(p: &Path, m: &std::fs::Metadata) -> Count {
    let links = crate::sys::fs::stat_of(p, m).map_or(1, |s| s.nlink).max(1);
    let allocated = crate::sys::fs::allocated(m);
    let unshared = crate::store::unshared_bytes_of(p, m);
    Count {
        bytes: unshared.unwrap_or(allocated) / links,
        shared: links > 1 || unshared.is_some_and(|u| u < allocated),
    }
}

/// [`count`]'s bytes: what deleting file `p` (metadata `m`) frees, as a walk counts it.
pub fn freed_bytes(p: &Path, m: &std::fs::Metadata) -> u64 {
    count(p, m).bytes
}

/// A dir is read again once its last read is this old: a file grown in place changes no dir.
pub const REWALK_EVERY: Duration = Duration::from_secs(6 * 3600);

/// A prune within this of a dir's change made the change ([`crate::daemon::janitor`]): its
/// time stamp's tick.
pub const SETTLE: Duration = Duration::from_secs(2);

/// A dir read within this of its last change is read again next time: it may have changed
/// again within its time stamp's tick, and the store clones a compile's outputs (sharing their
/// blocks) only after they are written.
pub const READ_SETTLE: Duration = Duration::from_secs(60);

/// A dir as last read: its time stamp then, when it was read, its files' bytes, whether
/// another file shares blocks of one of them, and its subdirs.
#[derive(Clone, Debug)]
struct Read {
    mtime: SystemTime,
    at: SystemTime,
    files: u64,
    shared: bool,
    subdirs: Arc<[OsString]>,
}

/// Whether dir read `r` still holds at `now`, the dir's modification time being `mtime`.
fn still(r: &Read, mtime: SystemTime, now: SystemTime) -> bool {
    !r.shared
        && r.mtime == mtime
        && r.at >= mtime + READ_SETTLE
        && now.duration_since(r.at).is_ok_and(|a| a < REWALK_EVERY)
}

/// One entry of a dir, as a measure reads it.
pub struct Listed {
    pub name: OsString,
    pub is_dir: bool,
    /// What a walk counts for it (nothing for a dir).
    pub count: Count,
}

/// The entries of dir `d` with what [`count`] says of each, by one system call for all where
/// there is one: two for each file take minutes on a busy drive with a million files. `None`
/// where there is none, or it fails.
fn list(d: &Path) -> Option<Vec<Listed>> {
    let all = crate::sys::fs::list_counts(d)?;
    let of = |e: crate::sys::fs::ListedFile| {
        let links = u64::from(e.links).max(1);
        Listed {
            count: if e.is_dir {
                Count::default()
            } else {
                Count {
                    bytes: e.unshared.unwrap_or(e.allocated) / links,
                    shared: links > 1 || e.unshared.is_some_and(|u| u < e.allocated),
                }
            },
            name: e.name,
            is_dir: e.is_dir,
        }
    };
    Some(all.into_iter().map(of).collect())
}

/// The entries of dir `d`, each file counted by `sizer`.
fn list_by(sizer: Sizer, d: &Path) -> Vec<Listed> {
    // Tests count by other means.
    if std::ptr::fn_addr_eq(sizer, count as Sizer)
        && let Some(all) = list(d)
    {
        return all;
    }
    let mut all = Vec::new();
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        let Ok(t) = e.file_type() else { continue };
        let count = if t.is_dir() {
            Count::default()
        } else {
            // `DirEntry::metadata` does not follow a symlink.
            match e.metadata() {
                Ok(m) => sizer(&e.path(), &m),
                Err(_) => continue,
            }
        };
        all.push(Listed {
            name: e.file_name(),
            is_dir: t.is_dir(),
            count,
        });
    }
    all
}

/// The most threads a measure reads dirs on.
const WALKERS: usize = 6;

/// What a [`Walk`] read and met.
#[derive(Debug, Default)]
struct Found {
    dirs: HashMap<PathBuf, Read>,
    seen: HashSet<PathBuf>,
    read: u64,
}

/// A walk at `now`, given what earlier ones read.
struct Walk<'a> {
    sizer: Sizer,
    known: &'a HashMap<PathBuf, Read>,
    now: SystemTime,
    /// See [`Sizes::stop_on`].
    stop: &'a AtomicBool,
    found: Found,
}

impl<'a> Walk<'a> {
    fn new(sizes: &'a Sizes, now: SystemTime) -> Walk<'a> {
        Walk {
            sizer: sizes.sizer,
            known: &sizes.dirs,
            now,
            stop: &sizes.stop,
            found: Found::default(),
        }
    }

    fn bytes_of(&mut self, p: &Path) -> u64 {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => self.dir(p, &m),
            Ok(m) => (self.sizer)(p, &m).bytes,
            Err(_) => 0,
        }
    }

    fn dir(&mut self, d: &Path, m: &std::fs::Metadata) -> u64 {
        if self.stop.load(Ordering::Relaxed) {
            return 0;
        }
        let now = self.now;
        self.found.seen.insert(d.to_path_buf());
        let mtime = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let kept =
            (self.found.dirs.get(d).or_else(|| self.known.get(d))).filter(|r| still(r, mtime, now));
        let (files, subdirs) = match kept {
            Some(r) => (r.files, r.subdirs.clone()),
            None => {
                self.found.read += 1;
                let (mut files, mut shared, mut subdirs) = (0, false, Vec::new());
                for e in list_by(self.sizer, d) {
                    if e.is_dir {
                        subdirs.push(e.name);
                    } else {
                        files += e.count.bytes;
                        shared |= e.count.shared;
                    }
                }
                let subdirs: Arc<[OsString]> = subdirs.into();
                self.found.dirs.insert(
                    d.to_path_buf(),
                    Read {
                        mtime,
                        at: now,
                        files,
                        shared,
                        subdirs: subdirs.clone(),
                    },
                );
                (files, subdirs)
            }
        };
        let mut total = files;
        for s in subdirs.iter() {
            let p = d.join(s);
            if let Ok(sm) = std::fs::symlink_metadata(&p)
                && sm.is_dir()
            {
                total += self.dir(&p, &sm);
            }
        }
        total
    }
}

/// Dir sizes as last measured. Each measure stats every dir, and reads again (lists and stats
/// its files) only one whose modification time changed, one read within [`READ_SETTLE`] of
/// its change, one read [`REWALK_EVERY`] ago, and one holding a file that shares blocks with
/// another (deleting the other changes what it frees). Dirs not met in a measure are
/// forgotten.
#[derive(Debug)]
pub struct Sizes {
    sizer: Sizer,
    dirs: HashMap<PathBuf, Read>,
    seen: HashSet<PathBuf>,
    read: u64,
    stop: Arc<AtomicBool>,
}

impl Default for Sizes {
    fn default() -> Sizes {
        Sizes::with(count)
    }
}

impl Sizes {
    /// Sizes counting each file by `sizer`.
    pub fn with(sizer: Sizer) -> Sizes {
        Sizes {
            sizer,
            dirs: HashMap::new(),
            seen: HashSet::new(),
            read: 0,
            stop: Arc::default(),
        }
    }

    /// A measure ends early, its figures worth nothing, once `stop` says so: a drive that fills
    /// can't wait minutes for it. The dirs read until then hold for the next.
    pub fn stop_on(mut self, stop: Arc<AtomicBool>) -> Sizes {
        self.stop = stop;
        self
    }

    /// Dirs read (not taken as last read) since the last [`Sizes::measure`] began.
    pub fn dirs_read(&self) -> u64 {
        self.read
    }

    /// The bytes of `p` at `now`: a file's, or a dir's files' (following no link).
    pub fn bytes_of(&mut self, p: &Path, now: SystemTime) -> u64 {
        let mut w = Walk::new(self, now);
        let n = w.bytes_of(p);
        let found = w.found;
        self.take(found);
        n
    }

    fn take(&mut self, f: Found) {
        self.dirs.extend(f.dirs);
        self.seen.extend(f.seen);
        self.read += f.read;
    }

    /// [`Sizes::bytes_of`] each of `ps`, on several threads: a drive answers many at once, and
    /// a folder of a hundred build dirs is read for minutes by one.
    fn bytes_of_all(&mut self, ps: &[PathBuf], now: SystemTime) -> Vec<u64> {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let threads = (cores / 2).clamp(1, WALKERS).min(ps.len().max(1));
        let next = AtomicUsize::new(0);
        let sizes = &*self;
        let walk = || {
            let mut w = Walk::new(sizes, now);
            let mut out = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(p) = ps.get(i) else {
                    return (out, w.found);
                };
                out.push((i, w.bytes_of(p)));
            }
        };
        let parts: Vec<_> = std::thread::scope(|s| {
            // One that can't be started: the others do its part.
            let more: Vec<_> = (1..threads)
                .filter_map(|_| std::thread::Builder::new().spawn_scoped(s, walk).ok())
                .collect();
            let mine = walk();
            let others = more
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
            std::iter::once(mine).chain(others).collect()
        });
        let mut bytes = vec![0; ps.len()];
        for (part, found) in parts {
            for (i, n) in part {
                bytes[i] = n;
            }
            self.take(found);
        }
        bytes
    }

    /// The newest modification time of the dirs below `ws` down to `depth`, trash dirs left
    /// out, as the last measure found them; `ws`'s own only if it has no other dir (`None` if
    /// the measure did not meet `ws`). The janitor's trash dirs come and go in `ws`, changing
    /// its time.
    pub fn newest(&self, ws: &Path, depth: u32) -> Option<SystemTime> {
        let r = self.dirs.get(ws)?;
        let below = (r.subdirs.iter())
            .filter(|s| depth > 0 && !is_trash_name(s))
            .filter_map(|s| self.newest_in(&ws.join(s), depth - 1))
            .max();
        Some(below.unwrap_or(r.mtime))
    }

    /// The newest modification time of `d` and of its dirs down to `depth` below it, trash
    /// dirs left out, as the last measure found them.
    fn newest_in(&self, d: &Path, depth: u32) -> Option<SystemTime> {
        let r = self.dirs.get(d)?;
        let mut t = r.mtime;
        if depth > 0 {
            for s in r.subdirs.iter().filter(|s| !is_trash_name(s)) {
                if let Some(n) = self.newest_in(&d.join(s), depth - 1) {
                    t = t.max(n);
                }
            }
        }
        Some(t)
    }

    /// Measure the build dirs and pools of storage folder `storage` at `now`, each file once.
    pub fn measure(&mut self, storage: &Path, now: SystemTime) -> Measured {
        self.measure_with(storage, &[], now)
    }

    /// [`Sizes::measure`], and the target dirs `outside` it, none of them in another.
    pub fn measure_with(
        &mut self,
        storage: &Path,
        outside: &[PathBuf],
        now: SystemTime,
    ) -> Measured {
        self.seen.clear();
        self.read = 0;
        let mut m = Measured::default();
        // Every entry two levels down, and whether its parent is a dir.
        let mut all: Vec<(PathBuf, bool, bool)> = Vec::new();
        for (part, pool) in [(BUILD, false), (POOLS, true)] {
            for a in children(&storage.join(part)) {
                if std::fs::symlink_metadata(&a).is_ok_and(|md| md.is_dir()) {
                    all.extend(children(&a).into_iter().map(|b| (b, pool, true)));
                } else {
                    all.push((a, pool, false));
                }
            }
        }
        let paths: Vec<PathBuf> = (all.iter().map(|(p, ..)| p))
            .chain(outside)
            .cloned()
            .collect();
        let bytes = self.bytes_of_all(&paths, now);
        for (d, n) in outside.iter().zip(&bytes[all.len()..]) {
            m.outside += n;
            m.workspaces.push(Workspace {
                dir: d.clone(),
                pool_slot: false,
                outside: true,
                bytes: *n,
            });
        }
        for ((p, pool, below), n) in all.into_iter().zip(bytes) {
            *(if pool { &mut m.pools } else { &mut m.build }) += n;
            let is_dir = std::fs::symlink_metadata(&p).is_ok_and(|md| md.is_dir());
            if below && is_dir && workspace_of(storage, &p).as_deref() == Some(p.as_path()) {
                m.workspaces.push(Workspace {
                    dir: p,
                    pool_slot: pool,
                    outside: false,
                    bytes: n,
                });
            }
        }
        if self.stop.load(Ordering::Relaxed) {
            return m;
        }
        let seen = std::mem::take(&mut self.seen);
        self.dirs.retain(|d, _| seen.contains(d));
        self.seen = seen;
        m
    }
}

/// The entries of `d` (none if it can't be read).
fn children(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// When cargo last changed workspace `ws`'s layout: the newest modification time of the dirs
/// below it down to `<profile>/build/<package>` (a new unit's dir changes its package's dir),
/// following no link, trash dirs left out; `ws`'s own only if it has no other dir (the
/// janitor's trash dirs come and go in it). `None` if `ws` can't be read. As
/// [`Sizes::newest`] reads it from a measure.
pub fn last_built(ws: &Path) -> Option<SystemTime> {
    fn dirs(d: &Path) -> impl Iterator<Item = PathBuf> {
        (std::fs::read_dir(d).into_iter().flatten().flatten())
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()) && !is_trash_name(&e.file_name()))
            .map(|e| e.path())
    }
    fn newest(d: &Path, depth: u32) -> Option<SystemTime> {
        let m = std::fs::symlink_metadata(d).ok()?;
        let mut t = m.modified().ok()?;
        if depth > 0 && m.is_dir() {
            for n in dirs(d).filter_map(|p| newest(&p, depth - 1)) {
                t = t.max(n);
            }
        }
        Some(t)
    }
    let own = std::fs::symlink_metadata(ws).ok()?.modified().ok()?;
    let below = dirs(ws)
        .filter_map(|p| newest(&p, LAST_BUILT_DEPTH - 1))
        .max();
    Some(below.unwrap_or(own))
}

/// How far below a workspace [`last_built`] looks: down to `<profile>/build/<package>`.
pub const LAST_BUILT_DEPTH: u32 = 4;

/// A workspace as a pass judges it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub dir: PathBuf,
    pub bytes: u64,
    /// Its last use: the latest of those recorded for target dirs in it and of
    /// [`last_built`] (`None`: unknown: never reclaimed).
    pub last_used: Option<SystemTime>,
    /// Every checkout recorded for it is gone.
    pub gone: bool,
    /// The bytes of its superseded units.
    pub superseded: u64,
}

/// How long a workspace must be idle to be reclaimed in each step of a pass over budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Idle {
    /// Its checkout gone (step 1).
    pub gone: Duration,
    /// Not built for long (step 1).
    pub stale: Duration,
    /// Idle a shorter while (step 4).
    pub last: Duration,
}

impl Idle {
    /// The same on a drive of `volume` bytes with `free` free: once it is nearly full
    /// ([`short_of_reserve`]), a workspace is reclaimed after a sixth of [`Idle::last`]. What it
    /// shares with the store is freed only once both let go of it.
    pub fn on_drive(self, volume: Option<u64>, free: Option<u64>) -> Idle {
        let short = volume.zip(free).and_then(|(v, f)| short_of_reserve(v, f));
        match short {
            Some(_) => Idle {
                last: self.last / SHORT_IDLE_DIVISOR,
                ..self
            },
            None => self,
        }
    }
}

/// See [`Idle::on_drive`].
const SHORT_IDLE_DIVISOR: u32 = 6;

/// How long a unit must be unused to go over budget, `keep` else, on a drive of `volume` bytes
/// with `free` free: once it is nearly full ([`short_of_reserve`]), a quarter of that.
pub fn unit_keep_on_drive(keep: Duration, volume: Option<u64>, free: Option<u64>) -> Duration {
    let short = volume.zip(free).and_then(|(v, f)| short_of_reserve(v, f));
    match short {
        Some(_) => keep / SHORT_KEEP_DIVISOR,
        None => keep,
    }
}

/// See [`unit_keep_on_drive`].
const SHORT_KEEP_DIVISOR: u32 = 4;

/// The order of a pass over budget, as indexes into its candidates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Order {
    /// Step 1: workspaces whose checkout is gone, then those not built for long, each least
    /// recently used first, with why.
    pub stale: Vec<(usize, &'static str)>,
    /// Step 2: the workspaces left with superseded units, least recently used first.
    pub prune: Vec<usize>,
    /// Step 4, once the store is down to its share ([`store_share`]): the workspaces left idle
    /// for [`Idle::last`], least recently used first.
    pub last: Vec<usize>,
}

/// Why a workspace whose checkout is gone is reclaimed.
pub const WHY_GONE: &str = "worktree gone";
/// Why a workspace not built for long is reclaimed.
pub const WHY_STALE: &str = "idle";
/// Why a workspace is reclaimed as the last resort.
pub const WHY_LAST: &str = "over budget";

/// The order of a pass over budget over `c` at `now`.
pub fn order(c: &[Candidate], now: SystemTime, idle: &Idle) -> Order {
    let idle_for = |i: usize| {
        c[i].last_used
            .map(|t| now.duration_since(t).unwrap_or_default())
    };
    let lru = |v: &mut Vec<usize>| v.sort_by_key(|&i| (c[i].last_used, c[i].dir.clone()));
    let mut gone: Vec<usize> = (0..c.len())
        .filter(|&i| c[i].gone && idle_for(i).is_some_and(|d| d >= idle.gone))
        .collect();
    lru(&mut gone);
    let mut stale: Vec<usize> = (0..c.len())
        .filter(|&i| !gone.contains(&i) && idle_for(i).is_some_and(|d| d >= idle.stale))
        .collect();
    lru(&mut stale);
    let mut last: Vec<usize> = (0..c.len())
        .filter(|&i| {
            !gone.contains(&i) && !stale.contains(&i) && idle_for(i).is_some_and(|d| d >= idle.last)
        })
        .collect();
    lru(&mut last);
    let mut prune: Vec<usize> = (0..c.len())
        .filter(|&i| c[i].superseded > 0)
        .filter(|i| !gone.contains(i) && !stale.contains(i))
        .collect();
    lru(&mut prune);
    Order {
        stale: (gone.into_iter().map(|i| (i, WHY_GONE)))
            .chain(stale.into_iter().map(|i| (i, WHY_STALE)))
            .collect(),
        last,
        prune,
    }
}

/// One step of a pass over budget, with the bytes it frees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Prune a workspace's superseded units.
    Prune { dir: PathBuf, bytes: u64 },
    /// Reclaim a workspace, and why.
    Reclaim {
        dir: PathBuf,
        why: &'static str,
        bytes: u64,
    },
    /// Lower the store's cap (evicting its coldest entries down to it).
    StoreCap { cap: u64, bytes: u64 },
}

/// What a pass would do, every step succeeding: the folder's store holding `store` bytes (its
/// own cap `own`), its build dirs and pools `others` bytes, its budget `budget`, its
/// workspaces `c`. Returns the steps and the bytes the folder holds after them.
pub fn dry_run(
    store: u64,
    own: u64,
    others: u64,
    budget: u64,
    c: &[Candidate],
    now: SystemTime,
    idle: &Idle,
) -> (Vec<Step>, u64) {
    let goal = goal(store + others, budget);
    let o = order(c, now, idle);
    let mut bytes: Vec<u64> = c.iter().map(|w| w.bytes).collect();
    let mut others = others;
    let mut steps = Vec::new();
    let used = |others: u64| others + store;
    let reclaim = |i: usize, why, bytes: u64, others: &mut u64, steps: &mut Vec<Step>| {
        *others = others.saturating_sub(bytes);
        steps.push(Step::Reclaim {
            dir: c[i].dir.clone(),
            why,
            bytes,
        });
    };
    for &(i, why) in &o.stale {
        if used(others) <= goal {
            break;
        }
        reclaim(i, why, bytes[i], &mut others, &mut steps);
    }
    for &i in &o.prune {
        if used(others) <= goal {
            break;
        }
        let n = c[i].superseded.min(bytes[i]);
        bytes[i] -= n;
        others = others.saturating_sub(n);
        steps.push(Step::Prune {
            dir: c[i].dir.clone(),
            bytes: n,
        });
    }
    for &i in &o.last {
        if others + store.min(store_share(own)) <= goal {
            break;
        }
        reclaim(i, WHY_LAST, bytes[i], &mut others, &mut steps);
    }
    let cap = store_cap(goal, others, own, None);
    let store_now = store.min(cap);
    if store_now < store {
        steps.push(Step::StoreCap {
            cap,
            bytes: store - store_now,
        });
    }
    (steps, others + store_now)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const HOUR: Duration = Duration::from_secs(3600);

    fn by_len(_: &Path, m: &std::fs::Metadata) -> Count {
        Count {
            bytes: m.len(),
            shared: false,
        }
    }

    #[test]
    fn auto_budget_is_half_the_drive_leaving_some_free() {
        let tb = 1000 * GIB;
        let half = SHARE_PERCENT;
        // Plenty free: half the drive.
        assert_eq!(auto_budget(tb, 800 * GIB, 100 * GIB, half), 500 * GIB);
        // A drive others fill: what the folder holds and the free space, less 15% of the drive.
        assert_eq!(auto_budget(tb, 100 * GIB, 200 * GIB, half), 150 * GIB);
        // Never under 5% of the drive.
        assert_eq!(auto_budget(tb, 0, 10 * GIB, half), 50 * GIB);
        // Another share: up to it, still leaving 15% of the drive free.
        assert_eq!(auto_budget(tb, 800 * GIB, 100 * GIB, 70), 700 * GIB);
        assert_eq!(auto_budget(tb, 500 * GIB, 100 * GIB, 70), 450 * GIB);
        assert_eq!(auto_budget(tb, 900 * GIB, 0, 95), 750 * GIB);
        assert_eq!(auto_budget(tb, 900 * GIB, 0, 5), 50 * GIB);
        assert_eq!(low_water(100 * GIB), 90 * GIB);
        assert_eq!(goal(101, 100), 90);
        assert_eq!(goal(100, 100), 100);
    }

    /// An hour idle is enough for a workspace to go as the last resort; ten minutes on a drive
    /// nearly full. The other waits stay, and so do all where the drive can't be read.
    #[test]
    fn a_workspace_goes_sooner_from_a_nearly_full_drive() {
        let idle = Idle {
            gone: HOUR,
            stale: 24 * HOUR,
            last: HOUR,
        };
        let tb = 1000 * GIB;
        assert_eq!(idle.on_drive(Some(tb), Some(100 * GIB)), idle);
        assert_eq!(idle.on_drive(Some(tb), None), idle);
        assert_eq!(idle.on_drive(None, Some(0)), idle);
        let short = idle.on_drive(Some(tb), Some(99 * GIB));
        assert_eq!(short.last, Duration::from_secs(600));
        assert_eq!((short.gone, short.stale), (idle.gone, idle.stale));
    }

    #[test]
    fn a_nearly_full_drive_is_short_of_the_reserve() {
        let tb = 1000 * GIB;
        assert_eq!(short_of_reserve(tb, 100 * GIB), None);
        assert_eq!(short_of_reserve(tb, 99 * GIB), Some(51 * GIB));
        assert_eq!(short_of_reserve(tb, 0), Some(150 * GIB));
        assert_eq!(cap_making_room(300, 100, 400), 200);
        assert_eq!(cap_making_room(300, 290, 400), 100);
        assert_eq!(cap_making_room(50, 290, 400), 100);
    }

    /// A drive that fills takes ever fewer compiles at once, down to one, never none; one with
    /// 5% of it free takes all the machine can run, however small it is.
    #[test]
    fn a_filling_drive_takes_fewer_compiles_at_once() {
        let tb = 1000 * GIB;
        assert_eq!(compiles_on(tb, 100 * GIB, 16), None);
        assert_eq!(compiles_on(tb, 34 * GIB, 16), None);
        assert_eq!(compiles_on(tb, 33 * GIB, 16), Some(15));
        assert_eq!(compiles_on(tb, 10 * GIB, 16), Some(4));
        assert_eq!(compiles_on(tb, 4 * GIB, 16), Some(1));
        assert_eq!(compiles_on(tb, 0, 16), Some(1));
        for volume in [20 * GIB, 250 * GIB, tb, 8 * tb] {
            for cores in [1, 2, 8, 64, 200] {
                let mut last = 1;
                assert_eq!(compiles_on(volume, volume / 20 + cores, cores as u32), None);
                for free in (0..volume / 10).step_by((volume / 500) as usize) {
                    let n = compiles_on(volume, free, cores as u32).unwrap_or(cores as u32);
                    assert!((last..=cores as u32).contains(&n), "{volume} {free} {n}");
                    last = n;
                }
            }
        }
        // A machine of one core compiles one at a time anyway; a drive of unknown size.
        assert_eq!(compiles_on(tb, 0, 1), None);
        assert_eq!(compiles_on(0, 0, 8), None);
    }

    #[test]
    fn store_cap_is_what_the_rest_leaves() {
        // Above its own cap when the rest leaves more.
        assert_eq!(store_cap(100, 20, 50, None), 80);
        assert_eq!(store_cap(100, 70, 50, None), 30);
        // Never under a quarter of its own.
        assert_eq!(store_cap(100, 99, 40, None), 10);
        assert_eq!(store_cap(100, 200, 40, None), 10);
        // Never above the ceiling `cache_size_gb` sets, however much the rest leaves.
        assert_eq!(store_cap(100, 20, 50, Some(50)), 50);
        assert_eq!(store_cap(100, 70, 50, Some(50)), 30);
        assert_eq!(store_cap(100, 200, 40, Some(40)), 10);
    }

    #[test]
    fn workspaces_of_the_folder_only() {
        let s = Path::new("/d/mmrc");
        let w = |p: &str| workspace_of(s, Path::new(p));
        assert_eq!(
            w("/d/mmrc/build/61/87e1e447fcf59c/debug/build/a/0123abcd"),
            Some(PathBuf::from("/d/mmrc/build/61/87e1e447fcf59c"))
        );
        assert_eq!(
            w("/d/mmrc/build/61/87e1e447fcf59c"),
            Some(PathBuf::from("/d/mmrc/build/61/87e1e447fcf59c"))
        );
        assert_eq!(
            w("/d/mmrc/pools/9e7d64726c63d2e6/slot-0/debug"),
            Some(PathBuf::from("/d/mmrc/pools/9e7d64726c63d2e6/slot-0"))
        );
        assert_eq!(w("/d/mmrc/build/61"), None);
        assert_eq!(w("/d/mmrc/build/61/x.mmrc-trash-3"), None);
        assert_eq!(w("/d/mmrc/build/.DS_Store/x"), None);
        assert_eq!(w("/d/mmrc/pools/9e7d/slot-0.lock"), None);
        assert_eq!(w("/d/mmrc/pools/9e7d/slot-x"), None);
        assert_eq!(w("/d/mmrc/store/blobs/ab"), None);
        assert_eq!(w("/d/other/build/61/87e1"), None);
        assert_eq!(w("/d/mmrc/build/../x/y"), None);
    }

    #[test]
    fn measure_counts_each_part_and_lists_workspaces() {
        let td = tempfile::tempdir().unwrap();
        let s = td.path();
        let file = |rel: &str, n: usize| {
            let p = s.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; n]).unwrap();
        };
        file(
            "build/ab/0123/debug/build/a/00000000000000aa/out/liba.rlib",
            100,
        );
        file("build/ab/0123/CACHEDIR.TAG", 10);
        file("build/cd/4567/debug/x", 5);
        file("build/ab/0123.mmrc-trash-1/x", 7);
        file("build/.DS_Store", 1);
        file("pools/9e/slot-0/debug/y", 20);
        file("pools/9e/slot-0.lock", 0);
        file("store/blobs/z", 1000);
        let mut sizes = Sizes::with(by_len);
        // A target dir elsewhere counts apart, as a workspace of its own.
        let elsewhere = s.join("elsewhere/target");
        file("elsewhere/target/debug/z", 30);
        let m = sizes.measure_with(s, std::slice::from_ref(&elsewhere), SystemTime::now());
        assert_eq!((m.build, m.pools, m.outside), (123, 20, 30));
        assert!((m.workspaces.iter()).any(|w| w.outside && w.dir == elsewhere && w.bytes == 30));
        let m = sizes.measure(s, SystemTime::now());
        assert_eq!((m.build, m.pools, m.outside), (123, 20, 0));
        // Its last build: the newest dir down to a package's.
        let pkg = s.join("build/ab/0123/debug/build/a");
        let t = std::fs::symlink_metadata(&pkg).unwrap().modified().unwrap();
        assert!(last_built(&s.join("build/ab/0123")).unwrap() >= t);
        assert_eq!(last_built(&s.join("build/none")), None);
        let ws = s.join("build/ab/0123");
        assert_eq!(
            sizes.newest(&ws, LAST_BUILT_DEPTH),
            last_built(&ws),
            "the measure's time stamps give the same"
        );
        let ws: Vec<(PathBuf, bool, u64)> = (m.workspaces.iter())
            .map(|w| {
                (
                    w.dir.strip_prefix(s).unwrap().to_path_buf(),
                    w.pool_slot,
                    w.bytes,
                )
            })
            .collect();
        assert_eq!(
            ws,
            [
                (PathBuf::from("build/ab/0123"), false, 110),
                (PathBuf::from("build/cd/4567"), false, 5),
                (PathBuf::from("pools/9e/slot-0"), true, 20),
            ]
        );
    }

    /// A measure reads again only the dirs that changed (an entry added or removed), were read
    /// just after a change, or were read long ago; the rest are taken as last read, and the
    /// totals stay right.
    #[test]
    fn measures_read_only_what_changed() {
        let td = tempfile::tempdir().unwrap();
        let s = td.path();
        for i in 0..3 {
            let d = s.join(format!("build/ab/012{i}/debug/deps"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("a.rlib"), vec![0u8; 100]).unwrap();
        }
        // Measures are timed by the dirs' own time stamps, never by the clock.
        let mtime = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
        let newest = (0..3)
            .flat_map(|i| {
                let w = s.join(format!("build/ab/012{i}"));
                [w.clone(), w.join("debug"), w.join("debug/deps")]
            })
            .map(|d| mtime(&d))
            .max()
            .unwrap();
        let mut sizes = Sizes::with(by_len);
        let t0 = newest + 2 * READ_SETTLE;
        let first = sizes.measure(s, t0);
        // Each workspace's three dirs.
        assert_eq!((first.build, sizes.dirs_read()), (300, 9));
        let again = sizes.measure(s, t0 + Duration::from_secs(60));
        assert_eq!((again.build, sizes.dirs_read()), (300, 0));
        assert_eq!(again, first);
        // A file added to one dir: only that dir is read. (Added again until the dir's time
        // stamp says so: the clock behind it may tick only every few milliseconds.)
        let deps = s.join("build/ab/0121/debug/deps");
        let before = mtime(&deps);
        while mtime(&deps) == before {
            let _ = std::fs::remove_file(deps.join("b.rlib"));
            std::fs::write(deps.join("b.rlib"), vec![0u8; 50]).unwrap();
        }
        let later = t0.max(mtime(&deps)) + 2 * READ_SETTLE;
        let m = sizes.measure(s, later);
        assert_eq!((m.build, sizes.dirs_read()), (350, 1));
        // A workspace removed: it is forgotten.
        std::fs::remove_dir_all(s.join("build/ab/0122")).unwrap();
        let m = sizes.measure(s, later + Duration::from_secs(30));
        assert_eq!(
            (m.build, m.workspaces.len(), sizes.dirs_read()),
            (250, 2, 0)
        );
        // Long after: everything is read again.
        let m = sizes.measure(s, later + REWALK_EVERY + Duration::from_secs(60));
        assert_eq!((m.build, sizes.dirs_read()), (250, 6));
    }

    /// A dir read holds while its time stamp does, unless it was read within
    /// [`READ_SETTLE`] of its change, long ago, the clock went back, or one of its files shares
    /// blocks with another.
    #[test]
    fn a_dir_read_holds_while_its_time_stamp_does() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let s = Duration::from_secs;
        let r = |at, shared| Read {
            mtime: t,
            at,
            files: 0,
            shared,
            subdirs: Arc::from(Vec::new()),
        };
        let read = t + READ_SETTLE + s(5);
        assert!(still(&r(read, false), t, read + s(60)));
        assert!(!still(&r(read, false), t + s(1), read + s(60)), "changed");
        assert!(
            !still(&r(t + READ_SETTLE - s(1), false), t, read + s(60)),
            "read just after its change"
        );
        assert!(!still(&r(read, false), t, read + REWALK_EVERY), "long ago");
        assert!(
            !still(&r(read, false), t, read - s(1)),
            "the clock went back"
        );
        assert!(!still(&r(read, true), t, read + s(60)), "shared blocks");
    }

    /// A dir listed by one call has the entries and counts it has file by file: files of
    /// several sizes, a clone, a hard link, a symlink, a dir, a name that is not ASCII, and more
    /// of them than one reply holds.
    #[test]
    fn a_dir_listed_at_once_counts_as_file_by_file() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("d");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        for n in 0..3000 {
            let name = format!("a-file-with-a-long-enough-name-{n}-\u{e9}.rlib");
            std::fs::write(d.join(name), vec![1u8; n * 7]).unwrap();
        }
        std::fs::write(d.join("empty"), "").unwrap();
        std::fs::write(d.join("big"), vec![1u8; 1 << 20]).unwrap();
        let _ = crate::fsutil::clone_file_raw(&d.join("big"), &d.join("clone"));
        std::fs::hard_link(d.join("empty"), d.join("linked")).unwrap();
        std::fs::write(td.path().join("outside"), vec![1u8; 9000]).unwrap();
        std::fs::hard_link(td.path().join("outside"), d.join("also-outside")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("big", d.join("link")).unwrap();
        let at_once = list(&d);
        assert_eq!(at_once.is_some(), cfg!(target_os = "macos"));
        let Some(at_once) = at_once else {
            return;
        };
        let by_file: Sizer = |p, m| count(p, m);
        let sorted = |v: Vec<Listed>| {
            let mut v: Vec<(OsString, bool, Count)> =
                v.into_iter().map(|e| (e.name, e.is_dir, e.count)).collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            v
        };
        assert_eq!(sorted(at_once), sorted(list_by(by_file, &d)));
        assert!(list(&td.path().join("none")).is_none());
    }

    /// A count that is enough ends the walk: what is below is not looked at. Links are not
    /// followed.
    #[test]
    fn a_count_ends_once_it_is_enough() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("d");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        for f in ["x", "a/y", "a/b/z"] {
            std::fs::write(d.join(f), vec![1u8; 100_000]).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("..", d.join("a/up")).unwrap();
        let each = allocated_in(&d.join("x"));
        assert!(each >= 100_000);
        assert_eq!(allocated_in(&d), 3 * each);
        assert_eq!(allocated_up_to(&d, 1), each);
        assert_eq!(allocated_up_to(&d, each + 1), 2 * each);
        assert_eq!(allocated_up_to(&d, 3 * each + 1), 3 * each);
        assert_eq!(allocated_in(&d.join("none")), 0);
    }

    /// A build dir's clone of a store blob counts nothing while the blob lives; once the blob
    /// is deleted (the build dir unchanged), the next measure counts all of it.
    #[test]
    fn a_clone_counts_its_blocks_once_the_blob_goes() {
        let td = tempfile::tempdir().unwrap();
        let s = td.path();
        let blob = s.join("store/blob");
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, vec![7u8; 1 << 20]).unwrap();
        let deps = s.join("build/ab/0123/debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let clone = deps.join("liba.rlib");
        if crate::fsutil::clone_file_raw(&blob, &clone).is_err() {
            return;
        }
        let m = std::fs::symlink_metadata(&clone).unwrap();
        if crate::store::unshared_bytes_of(&clone, &m).is_none() {
            return;
        }
        let mut sizes = Sizes::default();
        let t0 = SystemTime::now() + 2 * READ_SETTLE;
        let shared = sizes.measure(s, t0).build;
        assert!(shared < (1 << 20) / 4, "{shared}");
        std::fs::remove_file(&blob).unwrap();
        let alone = sizes.measure(s, t0 + Duration::from_secs(60)).build;
        assert!(alone >= 1 << 20, "{alone}");
        assert!(sizes.dirs_read() >= 1);
        // Its own now: the dir holds again.
        let again = sizes.measure(s, t0 + Duration::from_secs(120)).build;
        assert_eq!((again, sizes.dirs_read()), (alone, 0));
    }

    /// A file cloned from another (a restore from the store) counts what deleting it frees: on
    /// APFS, btrfs and XFS, none of the blocks it shares; elsewhere its allocated blocks.
    #[test]
    fn clones_count_what_deleting_them_frees() {
        let td = tempfile::tempdir().unwrap();
        let s = td.path();
        let blob = s.join("store/blob");
        std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
        std::fs::write(&blob, vec![7u8; 1 << 20]).unwrap();
        let ws = s.join("build/ab/0123/debug/deps");
        std::fs::create_dir_all(&ws).unwrap();
        let clone = ws.join("liba.rlib");
        let cloned = crate::fsutil::clone_file_raw(&blob, &clone).is_ok();
        if !cloned {
            std::fs::copy(&blob, &clone).unwrap();
        }
        std::fs::write(ws.join("own.o"), vec![1u8; 64 << 10]).unwrap();
        let now = SystemTime::now();
        let by_len = Sizes::with(by_len).measure(s, now).build;
        let freed = Sizes::default().measure(s, now).build;
        assert_eq!(by_len, (1 << 20) + (64 << 10));
        if cloned && cfg!(any(target_os = "macos", target_os = "linux")) {
            assert!(
                (64 << 10..(1 << 20) / 4).contains(&freed),
                "the clone's shared blocks are not counted: {freed}"
            );
        } else {
            assert!(freed >= 64 << 10, "{freed}");
        }
    }

    fn cand(dir: &str, bytes: u64, idle: Option<Duration>, gone: bool, sup: u64) -> Candidate {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1 << 30);
        Candidate {
            dir: PathBuf::from(dir),
            bytes,
            last_used: idle.map(|d| now - d),
            gone,
            superseded: sup,
        }
    }

    #[test]
    fn cheapest_bytes_go_first() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1 << 30);
        let idle = Idle {
            gone: Duration::from_secs(600),
            stale: 24 * HOUR,
            last: HOUR,
        };
        let c = vec![
            // Built a minute ago, much of it superseded.
            cand(
                "/s/build/a/1",
                160,
                Some(Duration::from_secs(60)),
                false,
                140,
            ),
            // Its checkout gone an hour ago.
            cand("/s/build/b/2", 30, Some(HOUR), true, 0),
            // Not built for two days, some superseded.
            cand("/s/build/c/3", 40, Some(48 * HOUR), false, 10),
            // Built two hours ago, a little of it superseded.
            cand("/s/build/d/4", 20, Some(2 * HOUR), false, 5),
            // Never recorded.
            cand("/s/build/e/5", 50, None, false, 0),
        ];
        let o = order(&c, now, &idle);
        assert_eq!(o.stale, [(1, WHY_GONE), (2, WHY_STALE)]);
        // The stale workspace goes whole: the others are pruned.
        assert_eq!(o.prune, [3, 0]);
        assert_eq!(o.last, [3]);
        // Over by a little: the workspaces of gone checkouts and long idle ones are enough; the
        // superseded units of the one in use stay.
        let others: u64 = c.iter().map(|w| w.bytes).sum();
        let (steps, after) = dry_run(120, 100, others, 400, &c, now, &idle);
        assert_eq!(
            steps,
            [
                Step::Reclaim {
                    dir: "/s/build/b/2".into(),
                    why: WHY_GONE,
                    bytes: 30
                },
                Step::Reclaim {
                    dir: "/s/build/c/3".into(),
                    why: WHY_STALE,
                    bytes: 40
                },
            ]
        );
        assert_eq!(after, 420 - 70);
        let reclaim = |dir: &str, why, bytes| Step::Reclaim {
            dir: dir.into(),
            why,
            bytes,
        };
        let prune = |dir: &str, bytes| Step::Prune {
            dir: dir.into(),
            bytes,
        };
        // Over by more: superseded units, then the store's coldest entries, before a workspace
        // idle for hours only.
        let (steps, after) = dry_run(100, 100, others, 200, &c, now, &idle);
        assert_eq!(
            steps,
            [
                reclaim("/s/build/b/2", WHY_GONE, 30),
                reclaim("/s/build/c/3", WHY_STALE, 40),
                prune("/s/build/d/4", 5),
                prune("/s/build/a/1", 140),
                Step::StoreCap { cap: 95, bytes: 5 },
            ]
        );
        assert_eq!(after, 180);
        // Far over: with the store at its share, the idle workspace, then more of the store.
        let (steps, after) = dry_run(100, 100, others, 100, &c, now, &idle);
        assert_eq!(
            steps,
            [
                reclaim("/s/build/b/2", WHY_GONE, 30),
                reclaim("/s/build/c/3", WHY_STALE, 40),
                prune("/s/build/d/4", 5),
                prune("/s/build/a/1", 140),
                reclaim("/s/build/d/4", WHY_LAST, 15),
                Step::StoreCap { cap: 25, bytes: 75 },
            ]
        );
        // What is left: the workspace in use, the unrecorded one, the store at its floor.
        assert_eq!(after, 20 + 50 + 25);
        // Under budget: nothing goes, the store keeps its own cap.
        let (steps, _) = dry_run(100, 100, others, 1000, &c, now, &idle);
        assert!(steps.is_empty(), "{steps:?}");
    }
}
