//! Disk hygiene: the target dirs the daemon served, reclaimed under disk
//! pressure; leftovers of dead daemons in them; and the blob scrubber.
//!
//! Safety: deleting a dir in use is the one unacceptable outcome; when in
//! doubt the janitor keeps the dir. It only ever deletes a target dir it recorded serving, never
//! one it only sees on disk (in the storage folder: a workspace of its own build dirs or
//! pools, see [`crate::daemon::budget`]), and only when its volume is short of
//! `janitor_free` (or the storage folder over its budget) and ALL of these hold:
//! - (a) every `.cargo-*lock` in it, at any depth, is taken `LOCK_EX|LOCK_NB` and held through
//!   the rename; the walk follows no link, and a dir holding a link to a directory is refused;
//! - (b) no live process runs an executable from it or has its cwd in it, nor its cwd in one of
//!   its checkouts (cargo holds no lock while test binaries or `cargo run` programs run),
//!   checked after the locks are taken and again after the rename;
//! - (c) its last recorded use (and that of any recorded dir nested in it, or it in) is older
//!   than the idle window;
//! - it is a plain cargo target dir: not a link, marked by cargo, holding no checkout, home or
//!   project (see `scan`).
//!
//! "worktree gone" only names why: every recorded checkout is gone (a checkout on an unmounted
//! volume is not). A recorded dir is named without `..` (see `resolve_parents`), and a missing
//! one is forgotten only once gone from a mounted volume (see `record_gone`). Reclaimed dirs are renamed to `<dir>.mmrc-trash-<n>`, journaled in
//! `<dir>/trash` first, and deleted by the janitor's worker; the journal is emptied at start, so
//! a delete cut short by an exit is finished by the next daemon.
//!
//! Set-and-forget storage: a watchdog pass every `tidy_every` (and once after
//! the daemon's first build) tidies without disk pressure, under the same rules: (1) target
//! dirs whose worktree is gone, idle `gone_idle`, and any idle `stale_idle`, through
//! [`judge`] and [`reclaim`]; (2) superseded units inside live target dirs
//! ([`crate::daemon::tidy`]); (3) toolchains mmrc installed for matching, unused for
//! `toolchain_keep`; (4) state-dir jsonl files capped at [`LOG_CAP`]; (5) the storage folder's
//! budget ([`crate::daemon::budget`]; also every `budget_every` on its own); (6) leftovers and
//! trash. A pass that leaves a volume short of `janitor_free` runs the pressure order at once.
//!
//! Target dirs outside the storage folder ([`Places`]) are let go of by the same ages between
//! tidy passes: older and unused units, dirs whose worktree is gone; and those on the folder's
//! drive count toward its budget. A drive that runs low is cleaned up sooner and harder
//! ([`Janitor::reclaim_pass`], asked for by [`crate::daemon::room`]).

use crate::daemon::budget;
use crate::daemon::drive::Drives;
use crate::daemon::hooks::Hooks;
use crate::daemon::server::Options;
use crate::daemon::stats::Stats;
use crate::daemon::stores::FolderStores;
use crate::daemon::tidy::{self, Units};
use crate::protocol::FolderUsage;
use crate::store::{self, ScrubCursor, Store};
use crate::sys::fs::OsStrExt;
use crate::sys::fs::{MetadataExt, OpenOptionsExt};
use crate::sys::{LOCK_EX, LOCK_NB};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// One checkout a target dir was built from, its device when first seen, and its last use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutUse {
    pub path: PathBuf,
    pub dev: Option<u64>,
    pub last_used: SystemTime,
}

/// A target dir the daemon served: the dir (its `..` resolved, see [`resolve_parents`]), its
/// device when first seen (`None`: unknown, the dir not there yet, until a pass finds it), the
/// checkouts it was built from, and its last use by any request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRecord {
    pub dir: PathBuf,
    pub dev: Option<u64>,
    pub checkouts: Vec<CheckoutUse>,
    pub last_used: SystemTime,
}

/// The target dirs served, in the state dir (written aside as `targets.tmp-<pid>`).
pub const TARGETS_FILE: &str = "targets";
/// The trash journal, in the state dir (written aside as `trash.tmp-<pid>`).
pub const TRASH_FILE: &str = "trash";
/// The janitor's events, in the state dir.
pub const JANITOR_LOG: &str = "janitor.jsonl";
/// Flocked around every use of the trash journal, in the state dir.
pub const JANITOR_LOCK: &str = "janitor.lock";

/// The journal of what prunes that waited for a cargo moved out, and its lock.
pub const WAITED_FILE: &str = "trash-waited";
pub const WAITED_LOCK: &str = "trash-waited.lock";
/// `<dir>/<PRUNED_FILE>`: the janitor's prune record per storage-folder workspace
/// ([`Janitor::built`]), kept across restarts.
pub const PRUNED_FILE: &str = "pruned";
/// The prune record's file kind ([`crate::daemon::keep`]).
const PRUNED_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 4,
    format: 1,
    max_age: Duration::from_secs(30 * 86_400),
};
/// Workspaces the prune record keeps at most.
const PRUNED_MAX: usize = 4096;

/// `<dir>/targets` starts with this byte; anything else reads as no records.
const TARGETS_FORMAT: u8 = 1;

#[derive(Serialize, Deserialize)]
struct SavedTargets {
    /// Saved as the daemon exited: nothing used since is missing.
    clean: bool,
    records: Vec<TargetRecord>,
}

/// The targets file is written at most this often (and at exit).
pub const SAVE_EVERY: Duration = Duration::from_secs(60);

/// A file not saved at exit (see [`unsaved_floor`]) counts the records used within this long
/// before it was written as used up to [`SAVE_EVERY`] after.
pub const LOST_USE_WINDOW: Duration = Duration::from_secs(3600);

/// For a records file at `path` not saved at exit: the time up to which records used within
/// [`LOST_USE_WINDOW`] before it was written count as used, and the earliest such use.
/// `None` if it was saved at exit or its time can't be read.
pub(crate) fn unsaved_floor(path: &Path, clean: bool) -> Option<(SystemTime, SystemTime)> {
    if clean {
        return None;
    }
    let written = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let floor = (written + SAVE_EVERY).min(SystemTime::now());
    Some((
        floor,
        written.checked_sub(LOST_USE_WINDOW).unwrap_or(UNIX_EPOCH),
    ))
}

/// Checkouts kept per target dir (the least recently used beyond go).
const MAX_CHECKOUTS: usize = 32;

/// `janitor_free` is at least this share of the volume, in percent.
pub const JANITOR_FREE_PERCENT: u64 = 5;

/// Temp files and stamps of dead daemons older than this are leftovers; a target dir is swept
/// for them at most this often.
pub const LEFTOVER_AGE: Duration = Duration::from_secs(3600);

/// A target dir a background reclaim refused for what it holds (a project, a link to a
/// directory, a mount: see [`scan`]) is not walked again by one for this long, unless it was
/// used meanwhile; `mmrc clean` always tries every dir.
pub const REFUSED_RETRY: Duration = Duration::from_secs(3600);

/// The same for a target dir a background reclaim found in use (a lock held, a process in it).
pub const BUSY_RETRY: Duration = Duration::from_secs(300);

/// After a budget pass that found nothing to delete the timer starts none for this many times as
/// long as it took, after another for as long as it took ([`pass_rest`]): where one takes minutes,
/// passes would keep the drive busy all the time.
const PASS_REST: u32 = 4;

/// The longest rest after a budget pass: a drive short of space fills meanwhile.
const PASS_REST_MOST: Duration = Duration::from_secs(600);

/// How long the timer starts no budget pass after one that took `took` and deleted something
/// (`found`) or nothing.
fn pass_rest(took: Duration, found: bool) -> Duration {
    (took * if found { 1 } else { PASS_REST }).min(PASS_REST_MOST)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Debug, Default)]
struct Recorded {
    records: HashMap<PathBuf, TargetRecord>,
    /// Changed since the file was written.
    dirty: bool,
    saved_at: Option<Instant>,
}

/// The target dirs the daemon served, kept in `<dir>/targets` (a format byte, then postcard).
#[derive(Debug)]
pub struct Targets {
    path: PathBuf,
    inner: Mutex<Recorded>,
    /// Held while the file is written.
    writing: Mutex<()>,
    /// The daemon drains: the next one owns the file (see [`Targets::hand_over`]).
    handed_over: AtomicBool,
}

impl Targets {
    /// The records saved at `path` (none if it is missing or unreadable). A file not saved at
    /// exit may lack the uses of up to [`SAVE_EVERY`] after it was written: the records used
    /// within [`LOST_USE_WINDOW`] before it was written count as used then; the others keep
    /// their last use.
    pub fn open(path: &Path) -> Targets {
        let saved = fs::read(path).ok().and_then(|b| match b.split_first() {
            Some((&TARGETS_FORMAT, rest)) => postcard::from_bytes::<SavedTargets>(rest).ok(),
            _ => None,
        });
        let mut records = HashMap::new();
        if let Some(s) = saved {
            let floor = unsaved_floor(path, s.clean);
            for mut r in s.records {
                if let Some((f, since)) = floor
                    && r.last_used >= since
                {
                    r.last_used = r.last_used.max(f);
                    for c in r.checkouts.iter_mut().filter(|c| c.last_used >= since) {
                        c.last_used = c.last_used.max(f);
                    }
                }
                records.insert(r.dir.clone(), r);
            }
        }
        Targets {
            path: path.to_path_buf(),
            inner: Mutex::new(Recorded {
                records,
                ..Recorded::default()
            }),
            writing: Mutex::new(()),
            handed_over: AtomicBool::new(false),
        }
    }

    /// The daemon drains, and another may serve the state dir now: the file is never
    /// written again, so this daemon's records can't overwrite the next one's. Uses during
    /// the drain are lost, which only ever makes a dir look used earlier than it was by at
    /// most the drain.
    pub fn hand_over(&self) {
        self.handed_over.store(true, Ordering::Relaxed);
    }

    /// A request used target dir `dir` now, from `checkout` if it has one (a registry or git
    /// crate has none). A `dir` spelled with `..` (`build.target-dir = "../target"`) is
    /// recorded with them resolved ([`resolve_parents`]). The file is written at
    /// most once a [`SAVE_EVERY`] in all.
    pub fn seen(&self, dir: &Path, checkout: Option<&Path>) {
        let resolved = resolve_parents(dir);
        let dir = resolved.as_path();
        let now = SystemTime::now();
        let (new_checkout, no_dev) = {
            let mut i = lock(&self.inner);
            let r = i
                .records
                .entry(dir.to_path_buf())
                .or_insert_with(|| TargetRecord {
                    dir: dir.to_path_buf(),
                    dev: None,
                    checkouts: Vec::new(),
                    last_used: now,
                });
            r.last_used = now;
            let no_dev = r.dev.is_none();
            let new = checkout.filter(|c| match r.checkouts.iter_mut().find(|u| u.path == *c) {
                Some(u) => {
                    u.last_used = now;
                    false
                }
                None => true,
            });
            i.dirty = true;
            (new, no_dev)
        };
        if new_checkout.is_none() && !no_dev {
            return self.save_if_due();
        }
        // Devices, read outside the lock: a sick volume must not hold up other requests. The
        // dir's own (not a link's target) tells an unmounted volume from a deleted dir.
        let dir_dev = no_dev
            .then(|| crate::sys::fs::lstat(dir).ok().map(|s| s.dev))
            .flatten();
        let dev = new_checkout.map(|c| crate::sys::fs::device(c).ok());
        {
            let mut i = lock(&self.inner);
            if let Some(r) = i.records.get_mut(dir) {
                if r.dev.is_none() {
                    r.dev = dir_dev;
                }
                if let (Some(c), Some(dev)) = (new_checkout, dev)
                    && !r.checkouts.iter().any(|u| u.path == c)
                {
                    r.checkouts.push(CheckoutUse {
                        path: c.to_path_buf(),
                        dev,
                        last_used: now,
                    });
                    if r.checkouts.len() > MAX_CHECKOUTS {
                        r.checkouts.sort_by_key(|c| std::cmp::Reverse(c.last_used));
                        r.checkouts.truncate(MAX_CHECKOUTS);
                    }
                }
            }
        }
        self.save_if_due();
    }

    /// `r.dir` is on device `dev` now: its record says so from now on, and so do its checkouts
    /// that are there. A volume's number may change when it is mounted again (a restart).
    fn set_dev(&self, r: &TargetRecord, dev: u64) {
        let moved: Vec<(&Path, u64)> = (r.checkouts.iter())
            .filter_map(|c| Some((c, crate::sys::fs::device(&c.path).ok()?)))
            .filter(|(c, d)| c.dev != Some(*d))
            .map(|(c, d)| (c.path.as_path(), d))
            .collect();
        if r.dev == Some(dev) && moved.is_empty() {
            return;
        }
        let mut i = lock(&self.inner);
        if let Some(r) = i.records.get_mut(&r.dir) {
            r.dev = Some(dev);
            for c in &mut r.checkouts {
                if let Some((_, d)) = moved.iter().find(|(p, _)| *p == c.path) {
                    c.dev = Some(*d);
                }
            }
            i.dirty = true;
        }
    }

    /// Every record.
    pub fn list(&self) -> Vec<TargetRecord> {
        lock(&self.inner).records.values().cloned().collect()
    }

    /// Drop the record of `dir` (reclaimed, or gone).
    pub fn forget(&self, dir: &Path) {
        let mut i = lock(&self.inner);
        if i.records.remove(dir).is_some() {
            i.dirty = true;
        }
    }

    /// Write the file if something changed and it was last written [`SAVE_EVERY`] ago or more.
    pub fn save_if_due(&self) {
        self.save(false);
    }

    /// Write the file now, marked as saved at exit.
    pub fn save_at_exit(&self) {
        self.save(true);
    }

    fn save(&self, at_exit: bool) {
        if self.handed_over.load(Ordering::Relaxed) {
            return;
        }
        let due = |i: &Recorded| i.dirty && i.saved_at.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
        // Checked before waiting on a write under way: requests never queue behind the
        // file; a write under way saves their uses at the next one.
        if !at_exit && !due(&lock(&self.inner)) {
            return;
        }
        let _one = if at_exit {
            lock(&self.writing)
        } else {
            match self.writing.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            }
        };
        let mut records: Vec<TargetRecord> = {
            let mut i = lock(&self.inner);
            if !at_exit && !due(&i) {
                return;
            }
            i.dirty = false;
            i.saved_at = Some(Instant::now());
            i.records.values().cloned().collect()
        };
        records.sort_by(|a, b| a.dir.cmp(&b.dir));
        let saved = SavedTargets {
            clean: at_exit,
            records,
        };
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let res = postcard::to_extend(&saved, vec![TARGETS_FORMAT])
            .map_err(io::Error::other)
            .and_then(|b| fs::write(&tmp, b))
            .and_then(|()| crate::sys::fs::rename(&tmp, &self.path));
        if let Err(e) = res {
            let _ = fs::remove_file(&tmp);
            lock(&self.inner).dirty = true;
            crate::log::limited("janitor_save", |n| {
                tracing::warn!("saving {}: {e}{}", self.path.display(), crate::log::more(n))
            });
        }
    }
}

/// What the janitor makes of a record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    /// Reclaim it, and why: "worktree gone" or "idle".
    Reclaim(&'static str),
}

/// [`Verdict::Keep`] unless the record was last used more than `idle` before `now`. Then
/// [`Verdict::Reclaim`]: "worktree gone" if every recorded checkout is gone, "idle" otherwise.
pub fn judge(r: &TargetRecord, now: SystemTime, idle: Duration) -> Verdict {
    if !now.duration_since(r.last_used).is_ok_and(|d| d > idle) {
        return Verdict::Keep;
    }
    if !r.checkouts.is_empty() && r.checkouts.iter().all(checkout_gone) {
        Verdict::Reclaim("worktree gone")
    } else {
        Verdict::Reclaim("idle")
    }
}

/// The checkout is missing from a volume that is mounted, or it is a worktree (`.git` a file)
/// whose gitdir was pruned from a repository that is there. Anything unreadable or unexpected
/// counts as present.
pub(crate) fn checkout_gone(c: &CheckoutUse) -> bool {
    match fs::metadata(&c.path) {
        Ok(_) => worktree_pruned(&c.path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => missing_on_its_volume(&c.path, c.dev),
        Err(_) => false,
    }
}

/// `p` is missing, and its nearest existing ancestor is on device `dev`, the one `p` was on:
/// its volume is mounted, so `p` is gone. On another device (`/Volumes`, the volume unmounted),
/// or with the device unknown, it is not known to be gone.
fn missing_on_its_volume(p: &Path, dev: Option<u64>) -> bool {
    let Some(dev) = dev else {
        return false;
    };
    p.ancestors()
        .skip(1)
        .find_map(|a| crate::sys::fs::device(a).ok())
        .is_some_and(|d| d == dev)
}

/// Recorded dir `r.dir` is missing, and gone for good: from a volume that is mounted (see
/// [`missing_on_its_volume`]), or with its device unknown (never seen there). A dir
/// on a volume that is not mounted is not gone: its record and units are kept
/// for when it is back.
fn record_gone(r: &TargetRecord) -> bool {
    r.dev.is_none() || missing_on_its_volume(&r.dir, r.dev)
}

/// Absolute path `p` with its `..` resolved as the kernel resolves them: the
/// part up to its last `..` canonicalized, the rest appended as it is, so a link at the end
/// stays a link (which [`unsafe_to_reclaim`] refuses). cargo passes `build.target-dir =
/// "../target"` on to rustc as `<ws>/../target` (keys keep that spelling); the
/// janitor and the units name the dir without `..`. `p` itself if it has no `..`, is relative,
/// or that part can't be resolved.
pub(crate) fn resolve_parents(p: &Path) -> PathBuf {
    let comps: Vec<Component> = p.components().collect();
    let Some(last) = comps.iter().rposition(|c| *c == Component::ParentDir) else {
        return p.to_path_buf();
    };
    if !p.is_absolute() {
        return p.to_path_buf();
    }
    let head: PathBuf = comps[..=last].iter().collect();
    match fs::canonicalize(&head) {
        Ok(mut r) => {
            r.extend(&comps[last + 1..]);
            r
        }
        Err(_) => p.to_path_buf(),
    }
}

/// `<checkout>/.git` is a file naming a gitdir `<common>/worktrees/<name>` that is missing
/// while `<common>` is there: the worktree was removed or pruned.
fn worktree_pruned(checkout: &Path) -> bool {
    let git = checkout.join(".git");
    if !fs::symlink_metadata(&git).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(text) = fs::read_to_string(&git) else {
        return false;
    };
    let Some(gitdir) = text
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|g| !g.is_empty())
    else {
        return false;
    };
    let gitdir = checkout.join(gitdir);
    if !matches!(fs::metadata(&gitdir), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return false;
    }
    let common = gitdir
        .ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == "worktrees"))
        .and_then(Path::parent);
    common.is_some_and(|c| fs::metadata(c).is_ok_and(|m| m.is_dir()))
}

/// Why `r.dir` must never be deleted, judged from its path and top level: anything but an
/// absolute, `..`-free, real (not symlinked) directory at least two levels deep that cargo
/// marked as a target dir (`CACHEDIR.TAG` or `.rustc_info.json`), and one that holds a
/// checkout of it or the home dir.
pub(crate) fn unsafe_to_reclaim(r: &TargetRecord) -> Option<&'static str> {
    let dir = &r.dir;
    let normal = dir
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    if !dir.is_absolute() || dir.components().any(|c| c == Component::ParentDir) || normal < 2 {
        return Some("not a plain absolute path");
    }
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        _ => return Some("not a directory"),
    }
    let marked = ["CACHEDIR.TAG", ".rustc_info.json"]
        .iter()
        .any(|m| fs::symlink_metadata(dir.join(m)).is_ok_and(|m| m.is_file()));
    if !marked {
        return Some("not a cargo target dir");
    }
    if r.checkouts.iter().any(|c| c.path.starts_with(dir)) {
        return Some("it holds its checkout");
    }
    if std::env::var_os("HOME").is_some_and(|h| Path::new(&h).starts_with(dir)) {
        return Some("it holds the home dir");
    }
    if std::env::var_os("CARGO_HOME")
        .filter(|h| !h.is_empty())
        .is_some_and(|h| Path::new(&h).starts_with(dir))
    {
        return Some("it holds the cargo home");
    }
    None
}

/// Files cargo and mmrc keep at the top of a target dir (and what Finder adds).
const TARGET_TOP_FILES: [&str; 5] = [
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".rustdoc_fingerprint.json",
    ".future-incompat-report.json",
    ".DS_Store",
];

/// Whether marked target dir `dir` may hold what is not cargo's, so it must not be deleted
/// whole: a dir of the user's that `CARGO_TARGET_DIR` named. cargo writes its `CACHEDIR.TAG`
/// only in a dir it made itself, `.rustc_info.json` in any. A dir with that tag, and a pool
/// slot (its `slot-<i>.lock` beside it), are theirs; in another, everything at the top must be
/// cargo's or mmrc's: the files of [`TARGET_TOP_FILES`], mmrc's trampoline, profile dirs (a
/// cargo lock or `.fingerprint` in them), dirs of those (a target triple's), rustdoc's `doc`,
/// empty dirs.
fn holds_foreign(dir: &Path) -> io::Result<bool> {
    const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";
    let tag = fs::read(dir.join("CACHEDIR.TAG")).unwrap_or_default();
    let tag = String::from_utf8_lossy(&tag);
    if tag.starts_with(SIGNATURE) && tag.contains("created by cargo") {
        return Ok(false);
    }
    let slot = (dir.file_name().and_then(|n| n.to_str()))
        .and_then(|n| n.strip_prefix("slot-"))
        .is_some_and(|i| i.parse::<usize>().is_ok());
    if slot && dir.with_extension("lock").is_file() {
        return Ok(false);
    }
    let has = |d: &Path, names: &[&str]| {
        (names.iter()).any(|n| fs::symlink_metadata(d.join(n)).is_ok_and(|m| !m.is_symlink()))
    };
    let profile = |d: &Path| {
        has(
            d,
            &[
                ".cargo-lock",
                ".cargo-build-lock",
                ".cargo-artifact-lock",
                ".fingerprint",
            ],
        )
    };
    for e in fs::read_dir(dir)? {
        let e = e?;
        let (name, p, t) = (e.file_name(), e.path(), e.file_type()?);
        let ours = if t.is_dir() {
            let subs: Vec<fs::DirEntry> = fs::read_dir(&p)?.collect::<io::Result<_>>()?;
            subs.is_empty()
                || profile(&p)
                || (name == "doc" && has(&p, &[".lock", "static.files"]))
                || name == ".mmrc-stamps"
                || subs.iter().all(|s| {
                    s.file_name() == "CACHEDIR.TAG"
                        || (s.file_type().is_ok_and(|t| t.is_dir()) && profile(&s.path()))
                })
        } else {
            t.is_file()
                && (TARGET_TOP_FILES.iter().any(|f| name == *f)
                    || (name.as_bytes()).starts_with(crate::trampoline::COPY_PREFIX.as_bytes())
                    || leftover_pid(&name.to_string_lossy(), false).is_some())
        };
        if !ours {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a walk of a target dir found: its cargo lock files and, if asked for, the bytes
/// deleting it frees (see [`freed_by`]).
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub(crate) locks: Vec<PathBuf>,
    bytes: u64,
}

/// What deleting file `p` (metadata `m`) frees along with the rest of a walk: a
/// file with one link, its private bytes ([`store::private_bytes`]: none of the blocks a clone
/// shares, such as a restore from the store) or its size where those can't be told; a file with
/// more links (cargo's uplifted outputs), its size once the walk has met every one of them
/// (`links` counts them), else nothing, as a link outside keeps it.
pub(crate) fn freed_by(p: &Path, m: &fs::Metadata, links: &mut HashMap<(u64, u64), u64>) -> u64 {
    let Ok(st) = crate::sys::fs::stat_of(p, m) else {
        return m.len();
    };
    if st.nlink <= 1 {
        return store::private_bytes(p).unwrap_or(m.len());
    }
    let met = links.entry(st.id()).or_insert(0);
    *met += 1;
    if *met == st.nlink { m.len() } else { 0 }
}

/// Where cargo and tools generate projects inside a target dir, all of which `cargo clean`
/// deletes too: `package/` (`cargo package`), `tmp/` (`CARGO_TARGET_TMPDIR`, where test suites
/// make fixture projects), `tests/` (trybuild's `tests/trybuild/<crate>/Cargo.toml`), and a build
/// script's `OUT_DIR`: `build/<pkg>-<hash>/out`, or `build/<pkg>/<hash>/out` in cargo's build-dir
/// layout (see [`crate::daemon::tidy`]). `rel` is a dir's path relative to the target dir.
fn generated(rel: &[OsString]) -> bool {
    let first = rel.first().map(|c| c.as_os_str());
    first.is_some_and(|c| c == "package" || c == "tmp" || c == "tests")
        || rel.windows(3).any(|w| w[0] == "build" && w[2] == "out")
        || rel
            .windows(4)
            .any(|w| w[0] == "build" && w[3] == "out" && w[2].to_str().is_some_and(tidy::is_hash))
}

/// Files cargo keeps in a `CARGO_HOME` and never in a target dir: its package cache locks,
/// its global cache tracker, its registry credentials, and its record of installed binaries.
const CARGO_HOME_FILES: [&str; 7] = [
    ".package-cache",
    ".package-cache-mutate",
    ".global-cache",
    "credentials.toml",
    "credentials",
    ".crates.toml",
    ".crates2.json",
];

/// Walk target dir `dir` whole, following no link: its `.cargo-*lock` files at any depth.
/// `Err(why)` if it must not be reclaimed: it holds a link to a directory
/// (a lock behind it could not be checked), a mount point, a project — a `.git` or a `Cargo.toml` outside
/// the places tools generate them (see `generated`), which no cargo target dir holds — or a
/// cargo home (one of [`CARGO_HOME_FILES`] outside those places).
pub(crate) fn scan(dir: &Path) -> io::Result<Result<Scan, &'static str>> {
    walk_target(dir, false)
}

/// [`scan`], counting the bytes deleting `dir` frees if `sized`.
fn walk_target(dir: &Path, sized: bool) -> io::Result<Result<Scan, &'static str>> {
    let dev = crate::sys::fs::lstat(dir)?.dev;
    let mut found = Scan::default();
    let mut links = HashMap::new();
    let mut todo: Vec<(PathBuf, Vec<OsString>)> = vec![(dir.to_path_buf(), Vec::new())];
    while let Some((d, rel)) = todo.pop() {
        let entries = match fs::read_dir(&d) {
            Ok(e) => e,
            // Vanished meanwhile (a build cleaning up): nothing there to hold.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for e in entries {
            let e = e?;
            let t = e.file_type()?;
            let name = e.file_name();
            if (name == ".git" || name == "Cargo.toml") && !generated(&rel) {
                return Ok(Err("it holds a project"));
            }
            if CARGO_HOME_FILES.iter().any(|f| name == *f) && !generated(&rel) {
                return Ok(Err("it holds a cargo home"));
            }
            if t.is_symlink() {
                if fs::metadata(e.path()).is_ok_and(|m| m.is_dir()) {
                    return Ok(Err("it holds a link to a directory"));
                }
            } else if t.is_dir() {
                if crate::sys::fs::lstat(&e.path()).is_ok_and(|s| s.dev != dev) {
                    return Ok(Err("another volume is mounted in it"));
                }
                let mut sub = rel.clone();
                sub.push(name);
                todo.push((e.path(), sub));
            } else if t.is_file() {
                let n = name.to_string_lossy();
                if n.starts_with(".cargo") && n.ends_with("lock") {
                    found.locks.push(e.path());
                }
                if sized && let Ok(m) = e.metadata() {
                    found.bytes += freed_by(&e.path(), &m, &mut links);
                }
            }
        }
    }
    Ok(Ok(found))
}

/// An exclusive `flock` on `p`, taken without waiting and without following a link. `Ok(None)`:
/// someone holds it (or it can't be locked); a vanished file is `Err(NotFound)`.
fn try_lock(p: &Path) -> io::Result<Option<fs::File>> {
    let f = match crate::sys::fs::no_follow(fs::File::options().read(true)).open(p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(e),
        Err(_) => return Ok(None),
    };
    let locked = crate::sys::flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB).is_ok();
    Ok(locked.then_some(f))
}

/// Locks held on a target dir's lock files, by file identity.
#[derive(Default)]
pub(crate) struct Held(HashMap<(u64, u64), fs::File>);

impl Held {
    /// Lock every one of `locks` not held yet. False if one is held by someone else.
    pub(crate) fn take(&mut self, locks: &[PathBuf]) -> io::Result<bool> {
        for p in locks {
            match try_lock(p) {
                Ok(Some(f)) => {
                    let id = crate::sys::fs::file_id_of(&f)?;
                    self.0.entry(id).or_insert(f);
                }
                Ok(None) => {
                    // Ours already (a second open can't lock it)?
                    let ours = crate::sys::fs::link_id(p).is_ok_and(|id| self.0.contains_key(&id));
                    if !ours {
                        return Ok(false);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}

/// `p` and, if it differs, its canonical path (what the kernel reports for processes).
fn spellings(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    if let Ok(c) = p.canonicalize() {
        let plain = crate::sys::fs::simplified(&c);
        for s in [c, plain] {
            if !v.contains(&s) {
                v.push(s);
            }
        }
    }
    v
}

/// `p` as paths are compared: on Windows regardless of case and of the `\\?\` prefix.
fn plain(p: &Path) -> std::borrow::Cow<'_, Path> {
    if cfg!(windows) {
        let p = crate::sys::fs::simplified(p);
        return PathBuf::from(p.to_string_lossy().to_lowercase()).into();
    }
    p.into()
}

/// The process check is run twice this far apart before a rename: between two test
/// binaries of `cargo test`, the only live process may be cargo itself, for a moment. A cargo
/// whose argv can't be read is read again this long after (see [`uses`]).
pub const PROCESS_RECHECK: Duration = Duration::from_millis(250);

/// A process as the janitor sees it.
#[derive(Debug, Default, Clone)]
pub(crate) struct Proc {
    pub(crate) pid: crate::sys::Pid,
    pub(crate) exe: Option<PathBuf>,
    cwd: Option<PathBuf>,
    /// Run by the daemon's user.
    pub(crate) mine: bool,
    /// Its argv and environment (`NAME=value`), if it is the user's and they could be read.
    pub(crate) args: Option<(Vec<OsString>, Vec<OsString>)>,
    /// The files and dirs it holds open, where they can be read (Windows, for the user's own).
    pub(crate) open: Vec<PathBuf>,
}

/// A program that runs a target dir's binaries while holding none of its locks: cargo and its
/// subcommands (`cargo-nextest`), rustdoc (doctests), nextest, and mmrc (`mmrc cargo`).
fn cargo_like(name: &std::ffi::OsStr) -> bool {
    let n = crate::sys::fs::program_name(name).map_or(name.as_bytes(), str::as_bytes);
    n == b"cargo" || n.starts_with(b"cargo-") || n == b"rustdoc" || n == b"nextest" || n == b"mmrc"
}

/// The paths a cargo-like process names: absolute paths in its arguments (`-Ldependency=<p>`
/// too), the target dirs it builds in (`--target-dir`, `--config build.target-dir=<p>` and
/// `build.build-dir=<p>`, `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`, `CARGO_BUILD_BUILD_DIR`,
/// and `<ancestor>/target` of each `--manifest-path`), and the dirs of its manifests.
#[derive(Debug, Default)]
struct Claims {
    paths: Vec<PathBuf>,
    targets: Vec<PathBuf>,
    manifest_dirs: Vec<PathBuf>,
    /// What its arguments say the build dir is (`--config build.build-dir=<p>`, as in a pool's
    /// slot).
    build_dir: Option<PathBuf>,
}

impl Claims {
    /// True if they touch one of `dirs` (a target dir in one, or holding one), or a manifest
    /// is in one of `checkouts`.
    fn touch(&self, dirs: &Roots, checkouts: &Roots) -> bool {
        self.name(dirs)
            || (self.targets.iter()).any(|t| dirs.are_in(t))
            || self.manifest_dirs.iter().any(|m| checkouts.hold(m))
    }

    /// True if they name one of `dirs` itself, or something in it.
    fn name(&self, dirs: &Roots) -> bool {
        (self.paths.iter().chain(&self.targets)).any(|p| dirs.hold(p))
    }
}

/// Dirs and files to look for: a path is looked up by its own parents, as there may be
/// thousands of them and tens of thousands of paths.
struct Roots {
    roots: HashSet<PathBuf>,
    above: HashSet<PathBuf>,
}

impl Roots {
    fn new(all: impl IntoIterator<Item = PathBuf>) -> Roots {
        let roots: HashSet<PathBuf> = all.into_iter().map(|p| plain(&p).into_owned()).collect();
        let mut above = HashSet::new();
        for a in roots.iter().flat_map(|r| r.ancestors()) {
            if !above.contains(a) {
                above.insert(a.to_path_buf());
            }
        }
        Roots { roots, above }
    }

    /// `p` is one of them or inside one.
    fn hold(&self, p: &Path) -> bool {
        plain(p).ancestors().any(|a| self.roots.contains(a))
    }

    /// One of them is `p` or inside it.
    fn are_in(&self, p: &Path) -> bool {
        self.above.contains(&*plain(p))
    }
}

impl Proc {
    /// Its program is one of `names`.
    fn runs(&self, names: &[&str]) -> bool {
        (self.exe.as_deref().and_then(Path::file_name))
            .and_then(crate::sys::fs::program_name)
            .is_some_and(|n| names.contains(&n))
    }

    fn cargo_like(&self) -> bool {
        let named = |p: &Path| p.file_name().is_some_and(cargo_like);
        if self.only_watches() {
            return false;
        }
        self.exe.as_deref().is_some_and(named)
            || (self.args.as_ref())
                .and_then(|(argv, _)| argv.first())
                .is_some_and(|a0| named(Path::new(a0)))
    }

    /// It runs for hours where it was started and runs nothing built there itself: `mmrc top`,
    /// the menu bar, `cargo watch` (whose cargo is a process of
    /// its own).
    fn only_watches(&self) -> bool {
        let Some((argv, _)) = &self.args else {
            return false;
        };
        let is = |i: usize, n: &str| {
            (argv.get(i).map(Path::new))
                .and_then(Path::file_name)
                .is_some_and(|a| crate::sys::fs::program_name(a) == Some(n))
        };
        is(0, "cargo-watch") || is(0, "mmrc") && (is(1, "top") || is(1, "menubar"))
    }

    /// What this cargo-like process names; `None` if that can't be told (its argv or
    /// environment unreadable, or a relative path and no cwd).
    fn claims(&self) -> Option<Claims> {
        let (argv, env) = self.args.as_ref()?;
        let abs = |v: &std::ffi::OsStr| -> Option<PathBuf> {
            let p = Path::new(v);
            let p = if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.cwd.as_ref()?.join(p)
            };
            Some(resolved(&p))
        };
        let mut c = Claims::default();
        let mut it = argv.iter().skip(1);
        while let Some(a) = it.next() {
            let b = a.as_bytes();
            c.paths.extend(paths_in(a).map(resolved));
            if let Some((key, dir)) = configured_dir(b) {
                let dir = abs(dir.as_ref())?;
                if key == "build.build-dir" {
                    c.build_dir = Some(dir.clone());
                }
                c.targets.push(dir);
            }
            for (flag, is_target) in [(&b"--target-dir"[..], true), (b"--manifest-path", false)] {
                let value = if b == flag {
                    it.next().cloned()
                } else {
                    (b.strip_prefix(flag))
                        .and_then(|r| r.strip_prefix(b"="))
                        .map(|v| std::ffi::OsStr::from_bytes(v).to_owned())
                };
                let Some(v) = value else {
                    continue;
                };
                let p = abs(&v)?;
                if is_target {
                    c.targets.push(p);
                } else if let Some(d) = p.parent() {
                    c.targets.extend(d.ancestors().map(|a| a.join("target")));
                    c.manifest_dirs.push(d.to_path_buf());
                }
            }
        }
        // Without `--manifest-path`, cargo finds its workspace upward from its cwd.
        if c.manifest_dirs.is_empty()
            && let Some(cwd) = &self.cwd
        {
            c.targets.extend(cwd.ancestors().map(|a| a.join("target")));
            c.manifest_dirs.push(cwd.clone());
        }
        // Where it can be read: macOS shows no process's environment to another.
        for e in env {
            let b = e.as_bytes();
            for key in [
                &b"CARGO_TARGET_DIR="[..],
                b"CARGO_BUILD_TARGET_DIR=",
                b"CARGO_BUILD_BUILD_DIR=",
            ] {
                let named = b.len() > key.len()
                    && if cfg!(windows) {
                        b[..key.len()].eq_ignore_ascii_case(key)
                    } else {
                        b.starts_with(key)
                    };
                if let Some(v) = named.then(|| &b[key.len()..]) {
                    c.targets.push(abs(std::ffi::OsStr::from_bytes(v))?);
                }
            }
        }
        Some(c)
    }
}

/// The dir argument `a` has cargo build in: `build.target-dir="<p>"` or `build.build-dir="<p>"`,
/// the value of a `--config` (or all of it, as `--config=<that>`). A template
/// (`{workspace-root}/x`) names none: the workspace tells that one. With its key.
fn configured_dir(a: &[u8]) -> Option<(&str, String)> {
    let a = std::str::from_utf8(a.strip_prefix(b"--config=").unwrap_or(a)).ok()?;
    let (key, value) = a.split_once('=')?;
    let key = key.trim();
    if !matches!(key, "build.target-dir" | "build.build-dir") {
        return None;
    }
    let value = value.trim().parse::<toml_edit::Value>().ok()?;
    value
        .as_str()
        .filter(|v| !v.contains('{'))
        .map(|v| (key, v.to_string()))
}

/// The absolute paths argument `a` names: itself, and what follows its first `=`.
fn paths_in(a: &std::ffi::OsStr) -> impl Iterator<Item = &Path> {
    let b = a.as_bytes();
    let after_eq = b.iter().position(|&x| x == b'=').map(|i| &b[i + 1..]);
    ([Some(b), after_eq].into_iter().flatten())
        .map(|part| Path::new(std::ffi::OsStr::from_bytes(part)))
        .filter(|p| p.as_os_str().as_bytes().first() == Some(&b'/') || p.is_absolute())
}

/// How long a path's place, once looked up, is taken as it was.
const RESOLVED_KEPT: Duration = Duration::from_secs(300);

/// The most threads that look paths up.
const RESOLVERS: usize = 8;

/// Where the paths running processes name are ([`resolved`]), and when each was looked up. The
/// compiles of a busy machine name the same ten thousand over and over, each look at the
/// processes asks for all of them, and one takes milliseconds on a busy drive.
static RESOLVED: Mutex<Option<HashMap<PathBuf, (PathBuf, Instant)>>> = Mutex::new(None);

fn known_place(p: &Path) -> Option<PathBuf> {
    let known = lock(&RESOLVED);
    let (to, at) = known.as_ref()?.get(p)?;
    (at.elapsed() < RESOLVED_KEPT).then(|| to.clone())
}

/// Look up, on several threads, the paths the cargo-like processes of `all` name that are not
/// known, and forget the old ones.
fn look_up_paths(all: &[Proc]) {
    let todo: Vec<&Path> = {
        let mut known = lock(&RESOLVED);
        let known = known.get_or_insert_default();
        known.retain(|_, (_, at)| at.elapsed() < RESOLVED_KEPT);
        let named = (all.iter().filter(|p| p.mine && p.cargo_like()))
            .filter_map(|p| p.args.as_ref())
            .flat_map(|(argv, _)| argv.iter().skip(1).flat_map(|a| paths_in(a)));
        let new: HashSet<&Path> = named.filter(|p| !known.contains_key(*p)).collect();
        new.into_iter().collect()
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let look = || {
        while let Some(p) = todo.get(next.fetch_add(1, Ordering::Relaxed)) {
            resolved(p);
        }
    };
    let threads = (todo.len() / 100).min(RESOLVERS);
    std::thread::scope(|s| {
        // One that can't be started: this one does its part.
        for _ in 1..threads {
            let _ = std::thread::Builder::new().spawn_scoped(s, || {
                crate::sys::low_priority_thread();
                look()
            });
        }
        look()
    });
}

/// `p` (absolute) as the filesystem has it if it exists, else with `.` and `..` taken out
/// lexically.
fn resolved(p: &Path) -> PathBuf {
    if let Some(to) = known_place(p) {
        return to;
    }
    if let Ok(c) = p.canonicalize() {
        (lock(&RESOLVED).get_or_insert_default())
            .insert(p.to_path_buf(), (c.clone(), Instant::now()));
        return c;
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// True if a live process may be using target dir `dirs`: it runs an executable from inside one of
/// `dirs` or has its cwd there or inside one of `checkouts`; or it is a cargo-like process of the
/// daemon's user ([`cargo_like`]), other than the daemon itself, whose arguments or environment
/// name one of them ([`Claims`]), or whose arguments still can't be read [`PROCESS_RECHECK`] after
/// a first try. An error if processes can't be listed.
pub(crate) fn in_use(dirs: &[PathBuf], checkouts: &[PathBuf]) -> io::Result<bool> {
    Ok(uses(dirs, checkouts, processes()?, process))
}

/// [`in_use`] over the processes `all`; `again` reads one of them a second time.
///
/// A cargo-like process whose argv can't be read is, nearly always, a child cargo (or mmrc)
/// has forked and not yet exec'd: its exe is still cargo, its cwd already the package's, and
/// macOS answers `KERN_PROCARGS2` with EIO or EINVAL. A busy machine has one at most moments,
/// unrelated to `dirs`. So such a process is read again [`PROCESS_RECHECK`] later and judged as
/// what it is then (rustc, a build script, gone); only one that still can't be read keeps the
/// dir.
fn uses(
    dirs: &[PathBuf],
    checkouts: &[PathBuf],
    all: Vec<Proc>,
    again: impl Fn(crate::sys::Pid) -> Proc,
) -> bool {
    let spelled = |v: &[PathBuf]| Roots::new(v.iter().flat_map(|d| spellings(d)));
    let ask = Ask {
        again: &again,
        builds: &|_| false,
        parent: &|_| None,
    };
    uses_any(&spelled(dirs), &spelled(checkouts), true, all, &ask)
}

/// What [`uses_any`] asks about one process.
struct Ask<'a> {
    /// Read it a second time.
    again: &'a dyn Fn(crate::sys::Pid) -> Proc,
    /// It has a build dir's lock file open, or the lease of a pool's slot.
    builds: &'a dyn Fn(crate::sys::Pid) -> bool,
    parent: &'a dyn Fn(crate::sys::Pid) -> Option<crate::sys::Pid>,
}

/// The cargo-like processes of `all` that start no program of a target dir whose locks are held
/// here, whatever checkout they are in:
/// - a cargo with a build dir's lock file open: it builds elsewhere, or waits for these locks
///   (once it is done with programs or tests to start, it has none open);
/// - one of `elsewhere`, whose arguments name another build dir, and an `mmrc cargo` with a
///   pool's slot;
/// - what those run, and the `cargo nextest` that waits for such a cargo to end.
///
/// A program between them (a test that runs cargo) says nothing of the cargo that started it.
struct AtABuild<'a> {
    /// The user's cargo-like processes, and whether each only waits for the cargo it runs.
    like: HashMap<crate::sys::Pid, bool>,
    elsewhere: HashSet<crate::sys::Pid>,
    /// Above a cargo that is at a build.
    above: HashSet<crate::sys::Pid>,
    ask: &'a Ask<'a>,
}

impl<'a> AtABuild<'a> {
    fn new(all: &[Proc], elsewhere: HashSet<crate::sys::Pid>, ask: &'a Ask<'a>) -> AtABuild<'a> {
        let mine = || all.iter().filter(|p| p.mine && p.cargo_like());
        let mut b = AtABuild {
            like: mine()
                .map(|p| (p.pid, p.runs(&["cargo-nextest", "nextest"])))
                .collect(),
            elsewhere,
            above: HashSet::new(),
            ask,
        };
        for p in mine().filter(|p| p.runs(&["cargo"])) {
            if b.elsewhere.contains(&p.pid) || (ask.builds)(p.pid) {
                let mut at = p.pid;
                while let Some(up) = (ask.parent)(at).filter(|up| b.like.get(up) == Some(&true)) {
                    if !b.above.insert(up) {
                        break;
                    }
                    at = up;
                }
            }
        }
        b
    }

    /// `pid` is one of them.
    fn has(&self, pid: crate::sys::Pid) -> bool {
        // As deep as such processes nest, at most: a pid used again may close a ring.
        let up =
            |at: &crate::sys::Pid| (self.ask.parent)(*at).filter(|up| self.like.contains_key(up));
        self.above.contains(&pid)
            || std::iter::successors(Some(pid), up)
                .take(16)
                .any(|p| self.elsewhere.contains(&p) || (self.ask.builds)(p))
    }
}

/// [`uses`], of dirs in each of their spellings. Without `any_cwd`, only a cargo-like process
/// uses a dir by being in one of `checkouts`, not a shell or an editor there, and none
/// [`AtABuild`] does.
fn uses_any(dirs: &Roots, checkouts: &Roots, any_cwd: bool, all: Vec<Proc>, ask: &Ask<'_>) -> bool {
    look_up_paths(&all);
    let inside = |p: &Option<PathBuf>, r: &Roots| p.as_ref().is_some_and(|p| r.hold(p));
    // The daemon itself builds nothing: what its argv and environment name (a
    // `CARGO_TARGET_DIR` it inherited) claims nothing.
    let me = crate::sys::Pid::try_from(std::process::id()).unwrap_or(0);
    enum Use {
        Yes,
        No,
        /// By what it claims alone.
        Claimed,
        /// It would, but that its arguments name another build dir.
        Elsewhere,
        /// A cargo-like process that can't be told.
        Unsure,
    }
    let judge = |p: &Proc| {
        let there = any_cwd && inside(&p.cwd, checkouts);
        if inside(&p.exe, dirs) || inside(&p.cwd, dirs) || there {
            return Use::Yes;
        }
        if p.pid != me && p.open.iter().any(|f| dirs.hold(f)) {
            return Use::Yes;
        }
        if !(p.mine && p.cargo_like()) || p.pid == me {
            return Use::No;
        }
        match p.claims() {
            None => Use::Unsure,
            Some(c) if c.name(dirs) => Use::Yes,
            Some(c) if !c.touch(dirs, checkouts) => Use::No,
            Some(_) if any_cwd => Use::Yes,
            // It starts none of them itself: its cargo does, which is another of these. While
            // that has another machine do the work, there is none for as long as it takes.
            Some(_) if p.runs(&["mmrc"]) => Use::No,
            Some(c) => match &c.build_dir {
                Some(d) if !dirs.are_in(d) => Use::Elsewhere,
                _ => Use::Claimed,
            },
        }
    };
    let (mut claimed, mut unsure, mut elsewhere) = (Vec::new(), Vec::new(), HashSet::new());
    for p in &all {
        match judge(p) {
            Use::Yes => return true,
            Use::No => {}
            Use::Claimed => claimed.push(p.pid),
            Use::Elsewhere => {
                elsewhere.insert(p.pid);
            }
            Use::Unsure => unsure.push(p.pid),
        }
    }
    if claimed.is_empty() && unsure.is_empty() {
        return false;
    }
    // With `any_cwd`, each of those was a use at once: only the unsure are left.
    let building = AtABuild::new(&all, elsewhere, ask);
    if claimed.iter().any(|p| !building.has(*p)) {
        return true;
    }
    if unsure.is_empty() {
        return false;
    }
    std::thread::sleep(PROCESS_RECHECK);
    unsure
        .into_iter()
        .any(|pid| match judge(&(ask.again)(pid)) {
            Use::No | Use::Elsewhere => false,
            Use::Claimed => !building.has(pid),
            Use::Yes | Use::Unsure => true,
        })
}

/// Files and dirs below target dir `dir`, with no link between: what [`idle_twice`] and
/// [`in_use`] look for, only `dir` being looked up, as there may be thousands of them. A cargo
/// running in one of `checkouts` uses them too: it starts programs it has built, long after it
/// let go of its locks, and which it will start cannot be told. One that has a build dir's lock
/// file open is not at that ([`AtABuild`]), so the locks of `dir` that cover the files are to
/// be held here while this is asked.
pub(crate) struct Below {
    dir: PathBuf,
    roots: Roots,
    checkouts: Roots,
}

impl Below {
    pub(crate) fn new(dir: &Path, files: &[PathBuf], checkouts: &[PathBuf]) -> Below {
        let bases = spellings(dir);
        let roots = files.iter().flat_map(|f| match f.strip_prefix(dir) {
            Ok(rel) => bases.iter().map(|b| b.join(rel)).collect(),
            Err(_) => spellings(f),
        });
        Below {
            dir: dir.to_path_buf(),
            roots: Roots::new(roots),
            checkouts: Roots::new(checkouts.iter().flat_map(|c| spellings(c))),
        }
    }

    /// [`in_use`], of these.
    pub(crate) fn in_use(&self) -> io::Result<bool> {
        let all = processes()?;
        #[cfg(unix)]
        let builds = super::dirlock::at_a_build;
        #[cfg(not(unix))]
        let builds = |_| false;
        let ask = Ask {
            again: &process,
            builds: &builds,
            parent: &|pid| Some(super::procwatch::parent_and_start(pid)?.0),
        };
        Ok(uses_any(&self.roots, &self.checkouts, false, all, &ask))
    }

    /// [`idle_twice`], of these.
    pub(crate) fn idle_twice(&self) -> bool {
        no_use_twice(&self.dir, || self.in_use())
    }
}

/// No process uses `dirs` (see [`in_use`]), by two looks [`PROCESS_RECHECK`] apart; a failure
/// to look counts as in use.
pub(crate) fn idle_twice(dirs: &[PathBuf], checkouts: &[PathBuf]) -> bool {
    no_use_twice(&dirs[0], || in_use(dirs, checkouts))
}

fn no_use_twice(dir: &Path, in_use: impl Fn() -> io::Result<bool>) -> bool {
    let idle = || match in_use() {
        Ok(busy) => !busy,
        Err(e) => {
            crate::log::limited("janitor_processes", |n| {
                tracing::warn!(
                    "listing processes: {e}; keeping {}{}",
                    dir.display(),
                    crate::log::more(n)
                )
            });
            false
        }
    };
    if !idle() {
        return false;
    }
    std::thread::sleep(PROCESS_RECHECK);
    idle()
}

/// The user id the daemon runs as.
#[cfg(unix)]
fn my_uid() -> u32 {
    crate::sys::uid()
}

/// Every process's executable, cwd and owner, and the argv and environment of the user's own,
/// as far as they can be read.
#[cfg(target_os = "macos")]
pub(crate) fn processes() -> io::Result<Vec<Proc>> {
    use std::ffi::c_void;
    // SAFETY: with a null buffer, proc_listallpids returns how many pids there are.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids: Vec<libc::c_int> = vec![0; n as usize + 256];
    let bytes = libc::c_int::try_from(pids.len() * std::mem::size_of::<libc::c_int>())
        .map_err(io::Error::other)?;
    // SAFETY: the buffer holds `bytes` bytes of c_int.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
    if got <= 0 {
        return Err(io::Error::last_os_error());
    }
    pids.truncate(got as usize);
    Ok(pids.into_iter().filter(|p| *p > 0).map(process).collect())
}

/// Process `pid`'s executable, cwd and owner, and its argv and environment if it is the
/// user's, as far as they can be read (nothing of a process that has gone).
#[cfg(target_os = "macos")]
fn process(pid: crate::sys::Pid) -> Proc {
    use std::ffi::{CStr, c_void};
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is PROC_PIDPATHINFO_MAXSIZE bytes.
    let len =
        unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32) };
    let exe = (len > 0).then(|| {
        buf.truncate(len as usize);
        PathBuf::from(std::ffi::OsStr::from_bytes(&buf))
    });
    // SAFETY: an all-zero proc_vnodepathinfo is valid; proc_pidinfo fills at most its size.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast::<c_void>(),
            size,
        )
    };
    let cwd = (got == size).then(|| {
        // SAFETY: vip_path is a NUL-terminated C string of at most MAXPATHLEN bytes.
        let raw = unsafe { CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
        PathBuf::from(std::ffi::OsStr::from_bytes(raw.to_bytes()))
    });
    // SAFETY: as above, for proc_bsdinfo.
    let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut bsd as *mut libc::proc_bsdinfo).cast::<c_void>(),
            size,
        )
    };
    let mine = got == size && bsd.pbi_uid == my_uid();
    Proc {
        pid,
        exe,
        cwd: cwd.filter(|c| !c.as_os_str().is_empty()),
        mine,
        args: if mine { procargs(pid) } else { None },
        open: Vec::new(),
    }
}

/// Process `pid`'s argv and environment (`KERN_PROCARGS2`: argc, the exec path, then argv and
/// the environment, NUL-separated).
#[cfg(target_os = "macos")]
pub(crate) fn procargs(pid: crate::sys::Pid) -> Option<(Vec<OsString>, Vec<OsString>)> {
    let mut argmax: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: sysctl writes at most `len` bytes into argmax.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        return None;
    }
    let mut buf = vec![0u8; argmax as usize];
    let mut size = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: sysctl writes at most `size` bytes into buf.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = usize::try_from(i32::from_ne_bytes(buf[..4].try_into().ok()?)).ok()?;
    let rest = &buf[4..];
    // The exec path, then NUL padding.
    let path_end = rest.iter().position(|&b| b == 0)?;
    let start = path_end + rest[path_end..].iter().position(|&b| b != 0)?;
    let mut strings = rest[start..].split(|&b| b == 0);
    let argv: Vec<OsString> = (&mut strings)
        .take(argc)
        .map(|s| std::ffi::OsStr::from_bytes(s).to_owned())
        .collect();
    if argv.len() != argc {
        return None;
    }
    // The environment, up to an empty string. Recent macOS shows none of another process's
    // (nor does `ps eww`): then this is empty.
    let env = strings
        .take_while(|s| !s.is_empty())
        .map(|s| std::ffi::OsStr::from_bytes(s).to_owned())
        .collect();
    Some((argv, env))
}

/// Every process's executable, cwd and owner, and the argv and environment of the user's own,
/// as far as they can be read.
#[cfg(target_os = "linux")]
pub(crate) fn processes() -> io::Result<Vec<Proc>> {
    let mut out = Vec::new();
    for e in fs::read_dir("/proc")?.flatten() {
        let name = e.file_name();
        if let Some(pid) = (name.to_str()).and_then(|n| n.parse::<crate::sys::Pid>().ok()) {
            out.push(process(pid));
        }
    }
    Ok(out)
}

/// Process `pid`'s executable, cwd and owner, and its argv and environment if it is the
/// user's, as far as they can be read (nothing of a process that has gone); of another user's,
/// the files its command line names ([`files_named`]).
#[cfg(target_os = "linux")]
fn process(pid: crate::sys::Pid) -> Proc {
    let split = |b: Vec<u8>| -> Vec<OsString> {
        b.split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| std::ffi::OsStr::from_bytes(s).to_owned())
            .collect()
    };
    let p = Path::new("/proc").join(pid.to_string());
    let mine = fs::metadata(&p).is_ok_and(|m| m.uid() == my_uid());
    let args = mine
        .then(|| {
            Some((
                split(fs::read(p.join("cmdline")).ok()?),
                split(fs::read(p.join("environ")).ok()?),
            ))
        })
        .flatten();
    let exe = fs::read_link(p.join("exe")).ok();
    // Exited, not reaped (for good where the first process reaps nothing): it uses nothing.
    let exited = || fs::read_to_string(p.join("stat")).is_ok_and(|s| crate::sys::exited_stat(&s));
    if exe.is_none() && exited() {
        return Proc {
            pid,
            exe,
            cwd: None,
            mine: false,
            args: None,
            open: Vec::new(),
        };
    }
    let open = match exe {
        None if !mine => files_named(split(fs::read(p.join("cmdline")).unwrap_or_default())),
        _ => Vec::new(),
    };
    Proc {
        pid,
        exe,
        cwd: fs::read_link(p.join("cwd")).ok(),
        mine,
        args,
        open,
    }
}

/// Every process's executable and the user's own processes' cwd, argv, environment and open
/// files, as far as they can be read.
#[cfg(windows)]
pub(crate) fn processes() -> io::Result<Vec<Proc>> {
    use crate::sys::winproc;
    let all = winproc::snapshot();
    if all.is_empty() {
        return Err(io::Error::other("the process list could not be read"));
    }
    let mine: HashSet<crate::sys::Pid> = all
        .iter()
        .map(|e| e.pid)
        .filter(|&pid| crate::sys::same_user(pid))
        .collect();
    let mut open: HashMap<crate::sys::Pid, Vec<PathBuf>> = HashMap::new();
    for (pid, f) in winproc::open_files(&mine) {
        open.entry(pid).or_default().push(f);
    }
    Ok(all
        .into_iter()
        .map(|e| Proc {
            open: open.remove(&e.pid).unwrap_or_default(),
            ..process(e.pid)
        })
        .collect())
}

/// Process `pid`'s executable, and its cwd, argv and environment if it is the user's, as far
/// as they can be read (nothing of a process that has gone).
#[cfg(windows)]
fn process(pid: crate::sys::Pid) -> Proc {
    use crate::sys::winproc;
    let mine = crate::sys::same_user(pid);
    let block = mine.then(|| winproc::block(pid, true)).flatten();
    Proc {
        pid,
        exe: winproc::image_path(pid),
        cwd: block.as_ref().and_then(|b| b.cwd.clone()),
        mine,
        args: block.map(|b| (b.args, b.env)),
        open: Vec::new(),
    }
}

/// The files the command line `argv` of a process of another user's names: a program it runs
/// from a target dir (a service's) is told by it, as Linux shows its executable and cwd to that
/// user alone.
#[cfg(any(target_os = "linux", test))]
fn files_named(argv: Vec<OsString>) -> Vec<PathBuf> {
    (argv.into_iter().map(PathBuf::from))
        .filter(|p| p.is_absolute())
        .collect()
}

static TRASH: AtomicU64 = AtomicU64::new(0);

/// A free `<dir>.mmrc-trash-<n>`.
pub(crate) fn trash_name(dir: &Path) -> PathBuf {
    loop {
        let n = TRASH.fetch_add(1, Ordering::Relaxed);
        let mut name = dir.as_os_str().to_owned();
        name.push(format!(".mmrc-trash-{n}"));
        let p = PathBuf::from(name);
        if fs::symlink_metadata(&p).is_err() {
            return p;
        }
    }
}

/// True for a `<name>.mmrc-trash-<n>` path.
fn is_trash(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned());
    name.as_deref()
        .and_then(|n| n.rsplit_once(".mmrc-trash-"))
        .is_some_and(|(stem, n)| {
            !stem.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
}

/// The reclaimed dirs not yet deleted (`<dir>/trash`, a line per dir: `P` or `R`, then its
/// path). A dir is journaled pending (`P`) before it is renamed into the trash and marked ready
/// (`R`) once checked there, so a delete cut short by an exit is finished later, and a reclaim
/// cut short is undone. Daemons sharing the state dir (one draining) take turns: every use is
/// under [`TrashJournal::lock`].
#[derive(Debug)]
pub struct TrashJournal {
    path: PathBuf,
    /// `<dir>/janitor.lock`, flocked by [`TrashJournal::lock`].
    lock_path: PathBuf,
    /// Threads of this daemon take turns before they flock.
    here: Mutex<()>,
    /// Trash dirs [`JournalLock::empty`] could not delete: why, and whether
    /// [`TrashJournal::take_stuck`] has reported it.
    stuck: Mutex<HashMap<PathBuf, (String, bool)>>,
    /// The janitor's: trash on a drive that hangs waits.
    drives: Option<Arc<Drives>>,
    /// Another daemon takes over: [`JournalLock::empty`] leaves the rest of the trash to it.
    stop: AtomicBool,
}

/// A journaled trash dir: ready to delete, or still being checked (pending).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Journaled {
    ready: bool,
    path: PathBuf,
}

/// The journal, held against every thread and daemon (see [`TrashJournal::lock`]).
pub struct JournalLock<'a> {
    journal: &'a TrashJournal,
    _here: MutexGuard<'a, ()>,
    _flock: fs::File,
}

impl TrashJournal {
    pub fn open(path: &Path) -> TrashJournal {
        TrashJournal {
            path: path.to_path_buf(),
            lock_path: path.with_file_name(JANITOR_LOCK),
            here: Mutex::new(()),
            stuck: Mutex::new(HashMap::new()),
            drives: None,
            stop: AtomicBool::new(false),
        }
    }

    /// Trash dirs that could not be deleted since the last call, and why: each reported once
    /// (until it is deleted and gets stuck again). They stay journaled and are retried.
    pub fn take_stuck(&self) -> Vec<(PathBuf, String)> {
        let mut stuck = lock(&self.stuck);
        let mut new: Vec<(PathBuf, String)> = (stuck.iter_mut())
            .filter(|(_, (_, told))| !*told)
            .map(|(p, (why, told))| {
                *told = true;
                (p.clone(), why.clone())
            })
            .collect();
        new.sort();
        new
    }

    /// The journal to oneself: an exclusive `flock` on `<dir>/janitor.lock`, waited for, so
    /// another daemon on the state dir neither edits the journal nor reclaims meanwhile.
    pub fn lock(&self) -> io::Result<JournalLock<'_>> {
        let here = lock(&self.here);
        let f = self.lock_file()?;
        loop {
            match crate::sys::flock(&f, crate::sys::LOCK_EX) {
                Ok(()) => break,
                Err(e) if e.kind() != io::ErrorKind::Interrupted => return Err(e),
                Err(_) => {}
            }
        }
        Ok(JournalLock {
            journal: self,
            _here: here,
            _flock: f,
        })
    }

    /// [`TrashJournal::lock`], given up after `wait`.
    fn lock_within(&self, wait: Duration) -> Option<JournalLock<'_>> {
        let until = Instant::now() + wait;
        loop {
            let here = match self.here.try_lock() {
                Ok(g) => Some(g),
                Err(std::sync::TryLockError::Poisoned(g)) => Some(g.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(here) = here {
                let f = self.lock_file().ok()?;
                if crate::sys::flock(&f, LOCK_EX | LOCK_NB).is_ok() {
                    return Some(JournalLock {
                        journal: self,
                        _here: here,
                        _flock: f,
                    });
                }
            }
            if Instant::now() >= until {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn lock_file(&self) -> io::Result<fs::File> {
        crate::sys::fs::no_follow(
            fs::File::options()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600),
        )
        .open(&self.lock_path)
    }

    /// The trash dirs journaled, pending or ready (none if the journal can't be locked).
    pub fn list(&self) -> Vec<PathBuf> {
        self.lock().map(|j| j.list()).unwrap_or_default()
    }

    /// See [`JournalLock::add`].
    pub fn add(&self, p: &Path) -> io::Result<()> {
        self.lock()?.add(p)
    }

    /// See [`JournalLock::ready`].
    pub fn ready(&self, p: &Path) -> io::Result<()> {
        self.lock()?.ready(p)
    }

    /// See [`JournalLock::empty`] (nothing if the journal can't be locked).
    pub fn empty(&self) -> u32 {
        match self.lock() {
            Ok(j) => j.empty(),
            Err(e) => {
                tracing::warn!("locking {}: {e}", self.lock_path.display());
                0
            }
        }
    }
}

impl JournalLock<'_> {
    fn read(&self) -> io::Result<Vec<Journaled>> {
        let text = match fs::read(&self.journal.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok(text
            .split(|&b| b == b'\n')
            .filter_map(|l| match l.split_first() {
                Some((&k @ (b'P' | b'R'), p)) if !p.is_empty() => Some(Journaled {
                    ready: k == b'R',
                    path: PathBuf::from(std::ffi::OsStr::from_bytes(p)),
                }),
                _ => None,
            })
            .collect())
    }

    fn write(&self, all: &[Journaled]) -> io::Result<()> {
        let mut body = Vec::new();
        for j in all {
            body.push(if j.ready { b'R' } else { b'P' });
            body.extend_from_slice(j.path.as_os_str().as_bytes());
            body.push(b'\n');
        }
        let path = &self.journal.path;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let res = fs::write(&tmp, body).and_then(|()| crate::sys::fs::rename(&tmp, path));
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// Change the journal with `f`. One that can't be read (out of file descriptors) is left as
    /// it is: the trash it lists would be forgotten, and never deleted.
    fn edit(&self, f: impl FnOnce(&mut Vec<Journaled>)) -> io::Result<()> {
        let mut all = self.read()?;
        f(&mut all);
        self.write(&all)
    }

    /// The trash dirs journaled, pending or ready (none if the journal can't be read).
    pub fn list(&self) -> Vec<PathBuf> {
        let all = self.read().unwrap_or_default();
        all.into_iter().map(|j| j.path).collect()
    }

    /// Journal `p` as pending (before a dir is renamed to it).
    pub fn add(&self, p: &Path) -> io::Result<()> {
        if p.as_os_str().as_bytes().contains(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a newline in the path",
            ));
        }
        self.edit(|all| {
            all.push(Journaled {
                ready: false,
                path: p.to_path_buf(),
            })
        })
    }

    /// Mark `p` ready to delete (checked in the trash).
    pub fn ready(&self, p: &Path) -> io::Result<()> {
        self.edit(|all| {
            for j in all.iter_mut().filter(|j| j.path == p) {
                j.ready = true;
            }
        })
    }

    /// Drop `p` from the journal (deleted, or put back).
    pub fn remove(&self, p: &Path) {
        if let Err(e) = self.edit(|all| all.retain(|j| j.path != p)) {
            tracing::warn!("writing {}: {e}", self.journal.path.display());
        }
    }

    /// Delete every ready trash dir, and put back every pending one (a reclaim an exit cut
    /// short: its dir goes back where it was, unless something is there now) but a prune's,
    /// which is deleted. Only a real `<name>.mmrc-trash-<n>`
    /// directory is deleted or moved; anything else is only dropped from the journal. One on a
    /// drive that hangs is kept for later. Returns how many were deleted.
    pub fn empty(&self) -> u32 {
        let mut deleted = 0;
        let all = self.read().unwrap_or_else(|e| {
            tracing::warn!("reading {}: {e}", self.journal.path.display());
            Vec::new()
        });
        for j in all {
            if self.journal.stop.load(Ordering::Relaxed) {
                break;
            }
            let p = &j.path;
            if (self.journal.drives.as_ref()).is_some_and(|d| d.hung(p)) {
                continue;
            }
            let done = match fs::symlink_metadata(p) {
                Ok(m) if m.is_dir() && is_trash(p) && !j.ready => {
                    let orig = trash_origin(p);
                    if crate::daemon::tidy::is_prune_trash(p) {
                        // A prune cut short: deleted, never put back into
                        // a target dir cargo may be building in; cargo rebuilds what is missing.
                        match self.journal.delete(p) {
                            Ok(()) => {
                                deleted += 1;
                                tracing::info!(
                                    "deleted {} (a prune of {} cut short)",
                                    p.display(),
                                    orig.display()
                                );
                            }
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                            Err(_) => continue,
                        }
                    } else if fs::symlink_metadata(&orig).is_err() && fs::rename(p, &orig).is_ok() {
                        tracing::info!("{} put back (its reclaim was cut short)", orig.display());
                    } else {
                        tracing::warn!("{} left alone (its reclaim was cut short)", p.display());
                    }
                    true
                }
                Ok(m) if m.is_dir() && is_trash(p) => match self.journal.delete(p) {
                    Ok(()) => {
                        deleted += 1;
                        true
                    }
                    Err(e) => e.kind() == io::ErrorKind::NotFound,
                },
                Ok(_) => {
                    tracing::warn!("{} is not a trash dir: left alone", p.display());
                    true
                }
                // Kept while it can't be told: unreadable, or the dir it was in is missing too
                // (its drive unplugged).
                Err(e) => {
                    e.kind() == io::ErrorKind::NotFound
                        && p.parent().is_some_and(|d| fs::symlink_metadata(d).is_ok())
                }
            };
            if done {
                self.remove(p);
            }
        }
        deleted
    }
}

impl TrashJournal {
    /// Delete trash dir `p`; one with a dir in it that can't be written (a read-only copy a
    /// build made) is made writable and deleted again. A failure is logged at
    /// most once a minute per dir and kept for [`TrashJournal::take_stuck`].
    fn delete(&self, p: &Path) -> io::Result<()> {
        let stop = &self.stop;
        let res = remove_unless(p, stop, TRASH_LEVELS).or_else(|e| {
            if e.kind() != io::ErrorKind::PermissionDenied {
                return Err(e);
            }
            make_writable(p);
            remove_unless(p, stop, TRASH_LEVELS)
        });
        // Not stuck: the next daemon goes on with it.
        if res.is_err() && stop.load(Ordering::Relaxed) {
            return res;
        }
        let mut stuck = lock(&self.stuck);
        match &res {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                crate::log::limited_for("janitor_trash", &p.to_string_lossy(), |n| {
                    tracing::warn!("deleting {}: {e}{}", p.display(), crate::log::more(n))
                });
                stuck
                    .entry(p.to_path_buf())
                    .or_insert_with(|| (e.to_string(), false));
            }
            _ => {
                stuck.remove(p);
            }
        }
        res
    }
}

/// How many levels of a trash dir [`remove_unless`] deletes entry by entry: down to a profile dir's
/// `deps`, `build` and `incremental`.
const TRASH_LEVELS: u32 = 3;

/// `fs::remove_dir_all(p)` that `stop` cuts short between the entries of its first `levels` levels:
/// a build dir of many gigabytes takes minutes, in which no other daemon could tidy.
fn remove_unless(p: &Path, stop: &AtomicBool, levels: u32) -> io::Result<()> {
    if levels == 0 {
        return fs::remove_dir_all(p);
    }
    for e in fs::read_dir(p)? {
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let e = e?;
        if e.file_type()?.is_dir() {
            remove_unless(&e.path(), stop, levels - 1)?;
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    fs::remove_dir_all(p)
}

/// Give the owner write and search permission on every dir under `p` (and `p`) they own,
/// following no link, so the dir can be deleted; on Windows, where some drives refuse to delete
/// them, read-only files lose that attribute. Errors are left to the delete that follows.
fn make_writable(p: &Path) {
    let mut todo = vec![p.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(m) = fs::symlink_metadata(&d) else {
            continue;
        };
        if !m.is_dir() || !crate::sys::fs::is_mine(&d) {
            continue;
        }
        if m.mode() & 0o700 != 0o700 {
            let _ = crate::sys::fs::set_mode(&d, m.mode() | 0o700);
        }
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else {
                continue;
            };
            if t.is_dir() {
                todo.push(e.path());
            } else if cfg!(windows) && t.is_file() {
                let _ = crate::sys::fs::set_mode(&e.path(), 0o600);
            }
        }
    }
}

/// The dir a `<dir>.mmrc-trash-<n>` was.
fn trash_origin(p: &Path) -> PathBuf {
    let s = p.as_os_str().as_bytes();
    let at = s
        .windows(b".mmrc-trash-".len())
        .rposition(|w| w == b".mmrc-trash-")
        .unwrap_or(s.len());
    PathBuf::from(std::ffi::OsStr::from_bytes(&s[..at]))
}

/// Reclaim target dir `r.dir`, with the trash journal held:
/// 1. refuse a dir that is not a plain cargo target dir ([`unsafe_to_reclaim`], `scan`) or
///    may hold what is not cargo's ([`holds_foreign`]): an `InvalidInput` error;
/// 2. take an exclusive non-blocking `flock` on every `.cargo-*lock` in it, at any depth;
/// 3. refuse while a process may use it ([`in_use`]: running from it, a cwd in it or in one of
///    its checkouts, a cargo naming it), looking twice [`PROCESS_RECHECK`] apart;
/// 4. journal `<dir>.mmrc-trash-<n>` as pending, rename the dir to it, and check the moved
///    dir again (locks created meanwhile, processes): if anything is in use, rename it back;
///    else mark it ready;
/// 5. release the locks.
///
/// `Ok(None)` if anything is in use or can't be checked (the dir is where it was);
/// `Some(bytes)` once it is in the trash, which [`JournalLock::empty`] deletes. If the journal
/// can't be written in step 4 (a full disk), the checked trash dir is deleted
/// at once instead, the locks still held.
pub fn reclaim(r: &TargetRecord, trash: &JournalLock<'_>) -> io::Result<Option<u64>> {
    let refuse = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not reclaiming {}: {why}", r.dir.display()),
        ))
    };
    if let Some(why) = unsafe_to_reclaim(r) {
        // Gone, or its drive is: there is nothing to refuse.
        fs::symlink_metadata(&r.dir)?;
        return refuse(why);
    }
    if holds_foreign(&r.dir)? {
        return refuse("it was there before cargo used it, and holds files that are not cargo's");
    }
    let found = match walk_target(&r.dir, true)? {
        Ok(s) => s,
        Err(why) => return refuse(why),
    };
    let mut held = Held::default();
    if !held.take(&found.locks)? {
        return Ok(None);
    }
    let checkouts: Vec<PathBuf> = r.checkouts.iter().map(|c| c.path.clone()).collect();
    if !idle_twice(std::slice::from_ref(&r.dir), &checkouts) {
        return Ok(None);
    }
    let t = trash_name(&r.dir);
    // The journal can't be written (a full disk, where reclaiming matters most): the
    // dir is reclaimed all the same, deleted at once under its locks.
    let journaled = match trash.add(&t) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => return Err(e),
        Err(e) => {
            crate::log::limited("janitor_unjournaled", |n| {
                tracing::warn!(
                    "writing the trash journal: {e}; reclaiming without it{}",
                    crate::log::more(n)
                )
            });
            false
        }
    };
    // Windows refuses to rename a dir with a file open in it: there the locks go first, and
    // the rename refused (a process opened a file in it meanwhile) leaves the dir in use.
    if cfg!(windows) {
        held.0.clear();
    }
    if let Err(e) = fs::rename(&r.dir, &t) {
        if journaled {
            trash.remove(&t);
        }
        if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied {
            return Ok(None);
        }
        return Err(e);
    }
    let still_free = match scan(&t) {
        Ok(Ok(again)) => held.take(&again.locks).unwrap_or(false),
        _ => false,
    } && matches!(in_use(&[t.clone(), r.dir.clone()], &checkouts), Ok(false));
    if !still_free {
        // Never deleted: out of the journal whether or not it goes back.
        if journaled {
            trash.remove(&t);
        }
        if let Err(e) = move_back(&t, &r.dir, held) {
            tracing::error!(
                "putting back {} (in use): {e}; it stays at {}",
                r.dir.display(),
                t.display()
            );
        }
        return Ok(None);
    }
    if !journaled {
        // Deleted now, the locks still held. An exit cut short leaves an unjournaled trash dir
        // of a recorded dir, which the next daemon deletes under these checks; a delete
        // that fails is journaled now that it freed something, or reported.
        if trash.journal.delete(&t).is_err()
            && trash.add(&t).and_then(|()| trash.ready(&t)).is_err()
        {
            tracing::error!(
                "reclaiming {}: {} could not be deleted nor journaled. Delete it by hand",
                r.dir.display(),
                t.display()
            );
        }
        drop(held);
        return Ok(Some(found.bytes));
    }
    if let Err(e) = trash.ready(&t) {
        // Unjournaled, it would never be deleted: put it back.
        trash.remove(&t);
        if let Err(back) = move_back(&t, &r.dir, held) {
            tracing::error!(
                "putting back {}: {back}; it stays at {}",
                r.dir.display(),
                t.display()
            );
        }
        return Err(e);
    }
    drop(held);
    Ok(Some(found.bytes))
}

/// Rename `t` back to `dir`, the dir it was. The locks `held` in it go first on Windows, which
/// refuses to rename a dir with a file open in it.
fn move_back(t: &Path, dir: &Path, held: Held) -> io::Result<()> {
    let held = (!cfg!(windows)).then_some(held);
    let res = crate::sys::fs::rename(t, dir);
    drop(held);
    res
}

/// Delete `t`, a trash dir of target dir `r.dir` that no journal names (a daemon's crash, or a
/// failed rename back), under the reclaim's checks: links, mounts and projects refuse it,
/// every lock in it is taken, and no process may use it. True if it went.
fn delete_orphan(t: &Path, r: &TargetRecord) -> io::Result<bool> {
    let found = match scan(t)? {
        Ok(s) => s,
        Err(why) => {
            tracing::info!("not deleting {}: {why}", t.display());
            return Ok(false);
        }
    };
    let mut held = Held::default();
    if !held.take(&found.locks)? {
        return Ok(false);
    }
    let checkouts: Vec<PathBuf> = r.checkouts.iter().map(|c| c.path.clone()).collect();
    if !idle_twice(&[t.to_path_buf()], &checkouts) {
        return Ok(false);
    }
    fs::remove_dir_all(t)?;
    Ok(true)
}

/// Where the janitor and the emergency report what they did on their own: the daemon's
/// `State::maintenance_event`, for `mmrc status`. One short line per event.
pub type MaintenanceFn = Arc<dyn Fn(String) + Send + Sync>;

/// A [`MaintenanceFn`], set once the daemon's state exists (nothing is reported before, nor in
/// tests without a daemon).
#[derive(Default)]
pub struct Maintenance(std::sync::OnceLock<MaintenanceFn>);

impl std::fmt::Debug for Maintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "Maintenance(set)"
        } else {
            "Maintenance(unset)"
        })
    }
}

impl Maintenance {
    /// Report to `f` from now on (the first call wins).
    pub fn set(&self, f: MaintenanceFn) {
        let _ = self.0.set(f);
    }

    /// Report `what`, if anyone listens.
    pub fn report(&self, what: String) {
        if let Some(f) = self.0.get() {
            f(what);
        }
    }
}

/// The pid in a leftover's name: `<stem>.mmrc-<pid>-<n>` and `<stem>.mmrc-tmp-<pid>-<n>`
/// (temp files written next to outputs), or `<pid>-<n>` for a file in `.mmrc-stamps/`.
fn leftover_pid(name: &str, in_stamps: bool) -> Option<i32> {
    let tail = if in_stamps {
        name
    } else {
        let at = name.rfind(".mmrc-")?;
        let t = &name[at + ".mmrc-".len()..];
        t.strip_prefix("tmp-").unwrap_or(t)
    };
    let (pid, n) = tail.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(n) {
        return None;
    }
    pid.parse::<i32>().ok().filter(|p| *p > 0)
}

/// True unless process `pid` certainly doesn't exist.
fn alive(pid: i32) -> bool {
    crate::sys::alive(pid)
}

/// Real (not linked) subdirectories of `d`.
fn subdirs(d: &Path) -> Vec<PathBuf> {
    fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// Remove, in target dir `target`, the temp files (`.mmrc-<pid>-<n>`,
/// `.mmrc-tmp-<pid>-<n>`) and stamps (`.mmrc-stamps/<pid>-<n>`) of processes that are
/// gone, last modified more than `older` ago. Only where mmrc writes is looked at: the
/// stamps dir, and each profile's (`<target>/<profile>/` or `<target>/<triple>/<profile>/`, one
/// with a `deps/` or a `build/`) `deps/`, `examples/`, `build/<pkg>-<hash>/` and, in cargo's
/// build-dir layout, `build/<pkg>/<hash>/out/` (see [`crate::daemon::tidy`]), without
/// descending further. Returns how many went.
pub fn sweep_leftovers(target: &Path, older: Duration) -> io::Result<u32> {
    let Some(cutoff) = SystemTime::now().checked_sub(older) else {
        return Ok(0);
    };
    fs::read_dir(target)?;
    let mut dirs = vec![(target.join(".mmrc-stamps"), true)];
    let top = subdirs(target);
    let profiles = top
        .iter()
        .cloned()
        .chain(top.iter().flat_map(|d| subdirs(d)))
        .filter(|p| {
            ["deps", "build"]
                .iter()
                .any(|d| fs::symlink_metadata(p.join(d)).is_ok_and(|m| m.is_dir()))
        });
    for p in profiles {
        dirs.push((p.join("deps"), false));
        dirs.push((p.join("examples"), false));
        for b in subdirs(&p.join("build")) {
            let units = subdirs(&b).into_iter().filter(|u| {
                u.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(tidy::is_hash)
            });
            dirs.extend(units.map(|u| (u.join("out"), false)));
            dirs.push((b, false));
        }
    }
    let mut removed = 0;
    for (d, in_stamps) in dirs {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Some(pid) = leftover_pid(&e.file_name().to_string_lossy(), in_stamps) else {
                continue;
            };
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| m < cutoff);
            if old && !alive(pid) && fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// One reclaimed target dir, or one target dir's pruned units: a JSON line in
/// `<dir>/janitor.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JanitorEvent {
    pub at_unix_ms: u64,
    pub dir: PathBuf,
    pub bytes: u64,
    /// `worktree gone` or `idle` (a reclaimed dir), `superseded units` (a prune).
    pub why: String,
    /// Units pruned (0 for a reclaimed dir).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub units: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// How long after a cargo's end what it took the place of goes ([`Janitor::ended_pass`]).
const ENDED_GRACE: Duration = Duration::from_millis(500);

/// Why a prune's event names its dir.
const WHY_PRUNED: &str = "superseded units";
/// The same, whatever the budget ([`Janitor::older_pass`]).
const WHY_OLDER: &str = "older or unused units";
/// The same, of units nothing superseded.
const WHY_UNUSED: &str = "units no recent build used";
/// The same, once a build has ended ([`Janitor::ended_pass`]).
const WHY_REPLACED: &str = "units a newer build replaced";
/// The names of pruned units a log line gives.
const NAMES_LOGGED: usize = 12;

/// The free space the janitor keeps on a volume of `volume` bytes: `min`, or 5% of the volume
/// if that is more.
pub fn janitor_free(min: u64, volume: Option<u64>) -> u64 {
    min.max(volume.map_or(0, |v| v / 100 * JANITOR_FREE_PERCENT))
}

/// Work waiting for the janitor's worker.
#[derive(Clone, Copy, Debug, Default)]
struct Work {
    reclaim: bool,
    trash: bool,
    sweep: bool,
    /// Trash dirs no journal names (at start).
    orphans: bool,
    /// A tidy pass.
    tidy: bool,
    /// A budget pass over the storage folder.
    budget: bool,
    /// The target dirs of builds that ended ([`Janitor::ended_pass`]).
    ended: bool,
}

/// A build running now ([`Janitor::build_seen`]).
#[derive(Debug, Default)]
struct RunningBuild {
    /// [`tidy::command_id`].
    command: u64,
    /// The target dirs it compiled into.
    dirs: std::collections::BTreeSet<PathBuf>,
}

impl Work {
    fn any(self) -> bool {
        self.reclaim
            || self.trash
            || self.sweep
            || self.orphans
            || self.tidy
            || self.budget
            || self.ended
    }

    fn merge(&mut self, o: Work) {
        self.reclaim |= o.reclaim;
        self.trash |= o.trash;
        self.sweep |= o.sweep;
        self.orphans |= o.orphans;
        self.tidy |= o.tidy;
        self.budget |= o.budget;
        self.ended |= o.ended;
    }
}

/// A workspace's dead units and their paths (profile dir, path relative to it).
#[derive(Clone, Debug, Default)]
struct DeadUnits {
    units: Vec<DeadUnit>,
    paths: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Debug)]
struct DeadUnit {
    /// As recorded.
    id: tidy::UnitId,
    /// Its profile dir, as the pass spells it.
    profile: Arc<Path>,
    /// It has files.
    files: bool,
}

impl DeadUnits {
    /// `units` of target dir `dir`, each with its profile dir as `dir` is spelled.
    fn new(dir: &Path, units: Vec<(tidy::UnitId, Arc<Path>)>) -> DeadUnits {
        if units.is_empty() {
            return DeadUnits::default();
        }
        let there: Vec<tidy::UnitId> = (units.iter())
            .map(|(id, p)| tidy::UnitId {
                profile_dir: p.clone(),
                ..id.clone()
            })
            .collect();
        let (paths, files) = tidy::unit_paths_told(dir, &there);
        DeadUnits {
            units: (units.into_iter().zip(files))
                .map(|((id, profile), files)| DeadUnit { id, profile, files })
                .collect(),
            paths,
        }
    }
}

/// Which units a pass lets go of: told again, of the records as they are then, once a cargo that
/// was in the way is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    /// [`tidy::replaced_units`]
    Replaced(Duration),
    /// [`tidy::dead_units`]
    Dead(Duration),
    /// [`tidy::unused_units`]
    Unused(Duration),
}

impl Rule {
    fn units(self, records: &[Arc<tidy::UnitRecord>], now: SystemTime) -> Vec<tidy::UnitId> {
        match self {
            Rule::Replaced(keep) => tidy::replaced_units(records, now, keep, &tidy::was_made),
            Rule::Dead(keep) => tidy::dead_units(records, now, keep),
            Rule::Unused(keep) => tidy::unused_units(records, now, keep),
        }
    }
}

/// A rule, and what the units it lets go of are called (`WHY_*`).
#[derive(Clone, Copy, Debug)]
struct Cause {
    rule: Rule,
    what: &'static str,
}

/// What a prune let go of.
#[derive(Debug, Default)]
struct Went {
    units: Vec<tidy::UnitId>,
    /// How many of them had files.
    files: u64,
    bytes: u64,
}

/// The most prunes that wait for a cargo at once: each has a thread.
const WAITS: usize = 4;

/// How often one waits its turn again where a program there was still in use, and how long
/// after.
const WAIT_TURNS: u32 = 20;
const WAIT_REST: Duration = Duration::from_secs(30);

/// How long after one was done none waits for the same profile dir.
const WAIT_AGAIN: Duration = Duration::from_secs(600);

/// How long one that has cargo's locks waits for what else it needs: a cargo stands still
/// meanwhile.
const WAIT_HOLDING: Duration = Duration::from_secs(2);

/// The prunes that wait for a cargo ([`Janitor::wait_for`]), by profile dir.
#[derive(Debug, Default)]
struct Waits {
    waiting: HashSet<PathBuf>,
    rests: HashMap<PathBuf, Instant>,
}

/// A prune that waits for the cargo in a profile dir.
struct Waiter {
    janitor: Weak<Janitor>,
    /// The target dir and the profile dir, as the pass spells them.
    dir: PathBuf,
    profile: PathBuf,
    /// The profile dir's lock files.
    locks: Vec<PathBuf>,
    /// The profile dir and the target dir as the units' records name them.
    recorded: HashSet<Arc<Path>>,
    roots: HashSet<PathBuf>,
    cause: Cause,
}

impl Waiter {
    fn run(self) {
        for turn in 0..WAIT_TURNS {
            if turn > 0 {
                std::thread::sleep(WAIT_REST);
            }
            // Not held while it waits, for hours maybe.
            let Some(held) = wait_for_locks(&self.locks) else {
                return;
            };
            let Some(j) = self.janitor.upgrade() else {
                return;
            };
            if j.prune_waited(&self, held) {
                return;
            }
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if let Some(j) = self.janitor.upgrade() {
            let mut w = lock(&j.waits);
            w.waiting.remove(&self.profile);
            (w.rests).insert(self.profile.clone(), Instant::now() + WAIT_AGAIN);
        }
    }
}

/// Wait in line for `locks`, as a cargo does, until all are held; `None` if they are gone. One
/// is waited for at a time with none held: two that wait for each other's would do so for good.
fn wait_for_locks(locks: &[PathBuf]) -> Option<Held> {
    let mut first = 0;
    loop {
        let p = locks.get(first)?;
        let f = match crate::sys::fs::no_follow(fs::File::options().read(true)).open(p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                first += 1;
                continue;
            }
            Err(_) => return None,
        };
        match crate::sys::flock(&f, LOCK_EX) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
        let id = crate::sys::fs::file_id_of(&f).ok()?;
        // Another file has its name now (`cargo clean`, and a build after it).
        if crate::sys::fs::link_id(p).ok() != Some(id) {
            continue;
        }
        let mut held = Held(HashMap::from([(id, f)]));
        let until = Instant::now() + WAIT_HOLDING;
        let busy = loop {
            let busy = (locks.iter())
                .position(|l| !matches!(held.take(std::slice::from_ref(l)), Ok(true)));
            if busy.is_none() || Instant::now() >= until {
                break busy;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        match busy {
            None => return Some(held),
            Some(i) => first = i,
        }
    }
}

/// All that units `d` hold: blocks shared with the store keep its blobs.
fn held(d: &DeadUnits) -> u64 {
    held_up_to(d, u64::MAX)
}

/// [`held`], or less once at least `enough` is counted.
fn held_up_to(d: &DeadUnits, enough: u64) -> u64 {
    let mut n = 0;
    for (p, rel) in &d.paths {
        if n >= enough {
            break;
        }
        n += budget::allocated_up_to(&p.join(rel), enough - n);
    }
    n
}

/// What a budget pass looks after on one drive: the storage folder, if it is there, and the
/// target dirs elsewhere that mmrc built into (a `--target-dir`, a project's own `target`).
/// Those are its workspaces.
struct Places {
    /// A path on the drive.
    at: PathBuf,
    /// The storage folder as passes name it, its real path, and as configured
    /// ([`real_folder`]).
    folder: Option<[PathBuf; 3]>,
    /// The target dirs elsewhere, as recorded, by each path that leads there; none in another.
    outside: HashMap<PathBuf, PathBuf>,
}

impl Places {
    /// Path `p` as the passes spell it, and the workspace it is in (or is).
    fn find(&self, p: &Path) -> Option<(PathBuf, PathBuf)> {
        if let Some(folder) = &self.folder
            && let Some(rel) = folder.iter().find_map(|s| p.strip_prefix(s).ok())
        {
            let p = folder[0].join(rel);
            let ws = budget::workspace_of(&folder[0], &p)?;
            return Some((p, ws));
        }
        if self.outside.is_empty() {
            return None;
        }
        let (at, dir) = p
            .ancestors()
            .find_map(|a| Some((a, self.outside.get(a)?)))?;
        let rel = p.strip_prefix(at).ok()?;
        Some((dir.join(rel), dir.clone()))
    }

    /// The target dirs elsewhere, as recorded.
    fn dirs(&self) -> Vec<PathBuf> {
        let all: std::collections::BTreeSet<&PathBuf> = self.outside.values().collect();
        all.into_iter().cloned().collect()
    }
}

/// `dir` is a pool's slot: its lease is beside it, which every run in it holds.
pub(crate) fn is_pool_slot(dir: &Path) -> bool {
    (dir.file_name().and_then(|n| n.to_str()))
        .and_then(|n| n.strip_prefix("slot-"))
        .is_some_and(|i| i.parse::<usize>().is_ok())
        && dir.with_extension("lock").is_file()
}

/// The lease of pool slot `dir`, to hold while it is reclaimed; `None` while a run has it.
pub(crate) fn slot_lease(dir: &Path) -> Option<fs::File> {
    let f = crate::pool::open_lock(&dir.with_extension("lock")).ok()?;
    crate::pool::flock(&f, LOCK_EX | LOCK_NB).then_some(f)
}

/// How idle a target dir must be to go from a drive short of space, until the drive has `until`
/// bytes free ([`Janitor::reclaim_pass`]).
struct Pressure {
    /// Its worktree gone.
    gone: Duration,
    idle: Duration,
    until: u64,
    /// Only the storage folder's own build dirs and pool slots.
    folder: bool,
}

/// `units` by the workspace of `places` they are in, as indexes into `cands`.
fn by_workspace(
    units: Vec<tidy::UnitId>,
    cands: &[budget::Candidate],
    places: &Places,
) -> Vec<DeadUnits> {
    let at: HashMap<&Path, usize> = (cands.iter().enumerate())
        .map(|(i, c)| (c.dir.as_path(), i))
        .collect();
    let mut mine: Vec<Vec<(tidy::UnitId, Arc<Path>)>> = vec![Vec::new(); cands.len()];
    for u in units {
        let Some((p, ws)) = places.find(&u.profile_dir) else {
            continue;
        };
        if let Some(&i) = at.get(ws.as_path()) {
            mine[i].push((u, p.into()));
        }
    }
    (mine.into_iter().zip(cands))
        .map(|(units, c)| DeadUnits::new(&c.dir, units))
        .collect()
}

/// What tells, without a walk, whether anything a periodic pass measures has changed: a pass
/// that finds it as the one before did has nothing to do.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Look {
    /// The requests served so far.
    pub(crate) requests: u64,
    /// The bytes the stores hold (what peers sent, too).
    pub(crate) stored: u64,
    /// The free bytes of the drive: what others write there, a build mmrc did not serve
    /// included.
    pub(crate) free: Option<u64>,
    pub(crate) at: SystemTime,
}

/// The free space of a drive as [`Look`] sees it may differ by less than this.
const FREE_DRIFT: u64 = 1 << 30;

impl Look {
    /// Nothing changed since `then`: no request, the stores as they were, the drive's free space
    /// within [`FREE_DRIFT`] (never if it can't be told), and `then` is less than
    /// [`budget::REWALK_EVERY`] ago.
    pub(crate) fn same(&self, then: &Look) -> bool {
        self.requests == then.requests
            && self.stored == then.stored
            && matches!((self.free, then.free), (Some(a), Some(b)) if a.abs_diff(b) < FREE_DRIFT)
            && (self.at.duration_since(then.at)).is_ok_and(|d| d < budget::REWALK_EVERY)
    }
}

/// The stores in the storage folder as a budget pass sees them (set once the daemon's state
/// exists).
pub struct StoreBudget {
    /// Whether what the folder's stores hold is known: their indexes are built.
    pub indexed: Box<dyn Fn() -> bool + Send + Sync>,
    /// The bytes the folder's stores hold, from their indexes.
    pub stored: Box<dyn Fn() -> u64 + Send + Sync>,
    /// The folder's stores, their blobs' unshared bytes measured again.
    pub usage: Box<dyn Fn() -> FolderStores + Send + Sync>,
    /// Hold their charged bytes to a cap (`None`: their own), evicting down to it in the
    /// background.
    pub limit: Box<dyn Fn(Option<u64>) + Send + Sync>,
}

impl std::fmt::Debug for StoreBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreBudget")
    }
}

/// What the tidy pass does: the config's keys over the daemon's options.
#[derive(Clone, Copy, Debug)]
struct TidySettings {
    /// The config's `tidy`.
    on: bool,
    unit_keep: Duration,
    /// See [`crate::daemon::server::OLDER_KEEP`].
    older_keep: Duration,
    gone_idle: Duration,
    /// Between tidy passes: `gone_idle_days` if it is set, else as in the storage folder.
    gone_outside: Duration,
    stale_idle: Duration,
    toolchain_keep: Duration,
}

/// What mmrc tidied over a week (`status`): bytes freed, target dirs reclaimed (under
/// pressure or not), and units pruned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tidied {
    pub bytes: u64,
    pub dirs: u64,
    pub units: u64,
}

/// How far back [`Janitor::week`] looks.
pub const WEEK: Duration = Duration::from_secs(7 * 86_400);

/// Every jsonl file in the state dir keeps its newest this many bytes: past it, it is rotated
/// to `<name>.1`.
pub const LOG_CAP: u64 = 10 << 20;

/// Runs the pressure order on the daemon's stores (their eviction, which hands over to the
/// janitor); set once the daemon's state exists.
pub type PressureFn = Arc<dyn Fn() + Send + Sync>;

/// The toolchains each configured peer reports now (`release (origin)` lines, as `status`
/// shows them), or `None` if one of them has not reported yet.
pub type PeerToolchainsFn = Arc<dyn Fn() -> Option<Vec<String>> + Send + Sync>;

#[derive(Debug, Default)]
struct Queue {
    pending: Work,
    /// A worker thread is running (it takes whatever is pending until nothing is).
    running: bool,
}

/// The target-dir janitor of a daemon.
pub struct Janitor {
    targets: Arc<Targets>,
    stats: Arc<Stats>,
    hooks: Hooks,
    /// `<dir>/janitor.jsonl`.
    log: PathBuf,
    /// Never inside a reclaimed dir: the state dir and the store roots at start (see
    /// [`Janitor::protected`]).
    protect: Vec<PathBuf>,
    /// The `[[store]]` roots of the config in force (a reload's are used at once, so they
    /// are protected at once).
    protect_live: Mutex<Vec<PathBuf>>,
    /// The storage folder (`Options::storage`): while it is missing (a drive unplugged), the
    /// target dirs recorded in it are not forgotten.
    storage: Option<PathBuf>,
    /// Other machines' checkouts copied here for their commands ([`crate::remote::run`]).
    trees: PathBuf,
    janitor_free: u64,
    target_idle: Duration,
    /// Puts ask for a reclaim at most this often (an emergency asks at once).
    trigger_every: Duration,
    /// The config's `janitor` (reclaiming target dirs; leftovers and trash are always cleaned).
    enabled: AtomicBool,
    /// The daemon is draining: no more work (the next daemon does it).
    stopped: AtomicBool,
    trash: TrashJournal,
    /// What prunes that waited for a cargo moved out: a journal of its own, for a pass holds
    /// the other for minutes, and a cargo stands still while they need it.
    waited: TrashJournal,
    waits: Mutex<Waits>,
    /// Itself, once it has a worker: for the threads that wait.
    me: OnceLock<Weak<Janitor>>,
    /// Drives fill faster than the pass under way frees them: it ends early, and a reclaim pass
    /// runs ([`Janitor::trigger`]).
    pressed: Arc<AtomicBool>,
    /// The builds running now, and the target dirs of those that ended since the last
    /// [`Janitor::ended_pass`].
    builds: Mutex<HashMap<u64, RunningBuild>>,
    ended: Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Held by a reclaim pass: they run one at a time.
    pass: Mutex<()>,
    queue: Mutex<Queue>,
    last_trigger: Mutex<Option<Instant>>,
    /// When each target dir was last swept for leftovers.
    swept: Mutex<HashMap<PathBuf, Instant>>,
    /// Target dirs a background reclaim refused: their last use then, and until when they are
    /// left alone (see [`REFUSED_RETRY`]).
    refusals: Mutex<HashMap<PathBuf, (SystemTime, Instant)>>,
    /// When [`Janitor::judge`] last found each target dir built.
    found_built: Mutex<HashMap<PathBuf, SystemTime>>,
    /// The timer's next budget pass waits until then ([`PASS_REST`]).
    rests_until: Mutex<Option<Instant>>,
    /// Reclaimed dirs are reported here (set once the daemon's state exists).
    maintenance: Maintenance,
    /// The state dir (its jsonl files, `installed-toolchains`).
    dir: PathBuf,
    /// The units requests named, for the tidy pass.
    units: Arc<Units>,
    /// The rustup toolchains requests and peers' jobs used.
    toolchains: ToolchainUses,
    tidy: Mutex<TidySettings>,
    /// The daemon's options' tidy settings, which config keys left unset fall back to.
    tidy_defaults: TidySettings,
    /// The tidy pass after the first build is armed (it runs once).
    first_build: AtomicBool,
    /// Passes in a row that ended with a volume short of `janitor_free` (doctor).
    low_streak: AtomicU32,
    /// The janitor's events of the last [`WEEK`]: (when, what).
    week: Mutex<VecDeque<(SystemTime, Tidied)>>,
    pressure: OnceLock<PressureFn>,
    peer_toolchains: OnceLock<PeerToolchainsFn>,
    /// The storage folder's budget (`None`: sized from its drive).
    storage_budget: Option<u64>,
    /// The config's `storage_share` and `cache_size_gb`, which size the budget and cap the
    /// store: a change queues a budget pass.
    budget_keys: Mutex<(u64, Option<u64>)>,
    /// Over budget, a superseded unit unused this long may be pruned.
    pressure_keep: Duration,
    /// See [`crate::daemon::server::UNUSED_KEEP`].
    unused_keep: Duration,
    /// See [`crate::daemon::server::WORKSPACE_IDLE`].
    workspace_idle: budget::Idle,
    /// The requests served when a budget pass was last asked for, and since when there were as
    /// many ([`Janitor::ages_out`]).
    served: Mutex<(u64, SystemTime)>,
    /// Over budget, how long a workspace must be idle to be reclaimed.
    budget_idle: budget::Idle,
    store_budget: OnceLock<StoreBudget>,
    /// The drives of the storage folder (or of the default store) and of what else it visits
    /// ([`Janitor::hung`]).
    drives: Arc<Drives>,
    /// The storage folder as the last budget pass left it.
    usage: Mutex<Option<FolderUsage>>,
    /// Its build dirs' and pools' sizes as the last budget pass measured them.
    sizes: Mutex<budget::Sizes>,
    /// Workspaces of the storage folder the janitor pruned in: when, and when cargo last
    /// built them before that ([`Janitor::built`]).
    touched: Mutex<HashMap<PathBuf, (SystemTime, Option<SystemTime>)>>,
    /// `touched` changed since [`PRUNED_FILE`] was written.
    touched_dirty: AtomicBool,
    /// The daemon drains and another may serve the state dir: the toolchain uses and the
    /// prune record are never written again ([`Janitor::stop`]).
    records_handed_over: AtomicBool,
    /// A budget pass runs now.
    budgeting: AtomicBool,
    /// What the last budget pass looked at, if it found the folder within its budget.
    looked: Mutex<Option<Look>>,
    /// The dirs [`Janitor::refused`] reported.
    told: Mutex<HashSet<PathBuf>>,
}

/// The prune record [`PRUNED_FILE`] holds (empty if it is missing, unreadable or stale).
fn read_pruned(path: &Path) -> HashMap<PathBuf, (SystemTime, Option<SystemTime>)> {
    let at = |ms: u64| std::time::UNIX_EPOCH + Duration::from_millis(ms);
    let rows: Vec<(String, u64, Option<u64>)> =
        crate::daemon::keep::load(path, PRUNED_KIND).unwrap_or_default();
    rows.into_iter()
        .take(PRUNED_MAX)
        .map(|(d, t, b)| (PathBuf::from(d), (at(t), b.map(at))))
        .collect()
}

impl std::fmt::Debug for Janitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Janitor")
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

impl Janitor {
    /// The janitor of a daemon with state dir `dir`; `enabled` is the config's `janitor`.
    pub fn new(
        dir: &Path,
        opts: &Options,
        enabled: bool,
        targets: Arc<Targets>,
        stats: Arc<Stats>,
    ) -> Janitor {
        let mut protect = vec![dir.to_path_buf(), opts.store_root.clone()];
        protect.extend(opts.store_overrides.iter().map(|(_, r)| r.clone()));
        let tidy_defaults = TidySettings {
            on: true,
            unit_keep: opts.unit_keep,
            older_keep: opts.older_keep,
            gone_idle: opts.gone_idle,
            gone_outside: opts.gone_idle.min(opts.workspace_idle.gone),
            stale_idle: opts.stale_idle,
            toolchain_keep: opts.toolchain_keep,
        };
        let drives = Drives::new(opts.drive_hung_after, opts.hooks.clone());
        let pressed = Arc::<AtomicBool>::default();
        let mut trash = TrashJournal::open(&dir.join(TRASH_FILE));
        trash.drives = Some(drives.clone());
        let mut waited = TrashJournal::open(&dir.join(WAITED_FILE));
        waited.lock_path = dir.join(WAITED_LOCK);
        waited.drives = Some(drives.clone());
        Janitor {
            targets,
            stats,
            hooks: opts.hooks.clone(),
            log: dir.join(JANITOR_LOG),
            protect,
            protect_live: Mutex::new(Vec::new()),
            storage: opts.storage.clone(),
            trees: crate::remote::run::trees_dir(&opts.scratch_root),
            janitor_free: opts.janitor_free,
            target_idle: opts.target_idle,
            trigger_every: opts.floor_recheck,
            enabled: AtomicBool::new(enabled),
            stopped: AtomicBool::new(false),
            trash,
            waited,
            waits: Mutex::default(),
            me: OnceLock::new(),
            pass: Mutex::new(()),
            queue: Mutex::new(Queue::default()),
            last_trigger: Mutex::new(None),
            swept: Mutex::new(HashMap::new()),
            refusals: Mutex::new(HashMap::new()),
            found_built: Mutex::default(),
            rests_until: Mutex::default(),
            maintenance: Maintenance::default(),
            dir: dir.to_path_buf(),
            units: Arc::new(Units::open(&dir.join(tidy::UNITS_FILE))),
            toolchains: ToolchainUses::open(&dir.join(TOOLCHAIN_USES)),
            tidy: Mutex::new(tidy_defaults),
            tidy_defaults,
            first_build: AtomicBool::new(false),
            low_streak: AtomicU32::new(0),
            week: Mutex::new(read_week(&dir.join(JANITOR_LOG), SystemTime::now())),
            pressure: OnceLock::new(),
            peer_toolchains: OnceLock::new(),
            storage_budget: opts.storage_budget,
            budget_keys: Mutex::new((budget::SHARE_PERCENT, None)),
            pressure_keep: opts.pressure_keep,
            unused_keep: opts.unused_keep,
            workspace_idle: opts.workspace_idle,
            served: Mutex::new((0, SystemTime::now())),
            budget_idle: opts.budget_idle,
            store_budget: OnceLock::new(),
            drives,
            usage: Mutex::new(None),
            sizes: Mutex::new(budget::Sizes::default().stop_on(pressed.clone())),
            pressed,
            builds: Mutex::default(),
            ended: Mutex::default(),
            touched: Mutex::new(read_pruned(&dir.join(PRUNED_FILE))),
            touched_dirty: AtomicBool::new(false),
            records_handed_over: AtomicBool::new(false),
            budgeting: AtomicBool::new(false),
            looked: Mutex::new(None),
            told: Mutex::default(),
        }
    }

    /// At daemon start: finish deleting what an earlier daemon reclaimed, and delete the trash
    /// of recorded dirs that no journal names.
    pub fn start(self: &Arc<Self>) {
        self.request(Work {
            trash: true,
            orphans: true,
            ..Work::default()
        });
    }

    /// The daemon is draining, before the next one can start: the janitor does no more
    /// work. A reclaim under way finishes; the trash it leaves is journaled for the next
    /// daemon. The records are saved once now, then are the next daemon's to write.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.trash.stop.store(true, Ordering::Relaxed);
        self.waited.stop.store(true, Ordering::Relaxed);
        self.targets.save_at_exit();
        self.save_at_exit();
        self.targets.hand_over();
        self.units.hand_over();
        self.records_handed_over.store(true, Ordering::Relaxed);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// A pass under way is to end: the daemon drains, or a drive needs space sooner than it
    /// gives any.
    fn cut_short(&self) -> bool {
        self.stopped() || self.pressed.load(Ordering::Relaxed)
    }

    /// Report reclaimed dirs to `f` (the daemon's maintenance events).
    pub fn set_maintenance(&self, f: MaintenanceFn) {
        self.maintenance.set(f);
    }

    /// Follow the config's `janitor` (a reload).
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    pub fn stats(&self) -> &Arc<Stats> {
        &self.stats
    }

    /// After a background eviction pass: reclaim under pressure, delete trash, sweep leftovers,
    /// on the worker.
    pub fn after_eviction(self: &Arc<Self>) {
        self.request(Work {
            reclaim: true,
            trash: true,
            sweep: true,
            // The store's first pass is over, so its index is built.
            budget: lock(&self.usage).is_none(),
            ..Work::default()
        });
    }

    /// After an eviction pass run on the caller's thread (`evict_now`, `mmrc clean`):
    /// reclaim under pressure here and now; the rest on the worker.
    pub fn run_now(self: &Arc<Self>) {
        self.reclaim_pass(true);
        self.request(Work {
            trash: true,
            sweep: true,
            ..Work::default()
        });
    }

    /// Free space ran low (a put found less than `janitor_free`, an emergency began, or
    /// [`crate::daemon::room`] saw it): reclaim on the worker now. Puts ask at most once per
    /// `floor_recheck`; `urgent` always, and ends the pass under way: measuring and pruning take
    /// minutes, whole idle dirs seconds.
    pub fn trigger(self: &Arc<Self>, urgent: bool) {
        {
            let mut last = lock(&self.last_trigger);
            if !urgent && last.is_some_and(|t| t.elapsed() < self.trigger_every) {
                return;
            }
            *last = Some(Instant::now());
        }
        if urgent {
            self.pressed.store(true, Ordering::Relaxed);
        }
        self.request(Work {
            reclaim: true,
            trash: true,
            ..Work::default()
        });
    }

    /// Queue `w` for the worker, starting it unless it runs (at most one, at low
    /// priority; it ends once nothing is pending).
    fn request(self: &Arc<Self>, w: Work) {
        if self.stopped() {
            return;
        }
        self.me.get_or_init(|| Arc::downgrade(self));
        {
            let mut q = lock(&self.queue);
            q.pending.merge(w);
            if q.running {
                return;
            }
            q.running = true;
        }
        let this = self.clone();
        let spawned = std::thread::Builder::new()
            .name("mmrc-janitor".into())
            .spawn(move || this.work());
        if spawned.is_err() {
            lock(&self.queue).running = false;
        }
    }

    /// The worker: reclaims first (they free space soonest), then trash, then leftovers.
    fn work(self: Arc<Self>) {
        /// A panic ends the worker: the next request starts another.
        struct Ended<'a>(&'a Janitor);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    lock(&self.0.queue).running = false;
                }
            }
        }
        let _ended = Ended(&self);
        // Not background priority: on a machine that is always busy no pass would ever end, and
        // its drive fills.
        crate::sys::low_priority_thread();
        loop {
            let w = {
                let mut q = lock(&self.queue);
                let w = std::mem::take(&mut q.pending);
                if !w.any() || self.stopped() {
                    q.running = false;
                    return;
                }
                w
            };
            if w.reclaim {
                self.pressed.store(false, Ordering::Relaxed);
                self.reclaim_pass(false);
            }
            if w.ended && !self.stopped() {
                self.ended_pass();
            }
            if w.tidy && !self.stopped() {
                self.tidy_pass();
            } else if w.budget && !self.stopped() && !self.within_budget_still() {
                let deleted = || {
                    let s = &self.stats;
                    [
                        &s.budget_units_pruned,
                        &s.budget_dirs_reclaimed,
                        &s.budget_bytes,
                    ]
                    .map(|n| n.load(Ordering::Relaxed))
                };
                let (began, before) = (Instant::now(), deleted());
                self.budget_pass();
                let rest = pass_rest(began.elapsed(), deleted() != before);
                *lock(&self.rests_until) = Some(Instant::now() + rest);
                if self.cut_short() {
                    // The rest once what cut it short is done.
                    lock(&self.queue).pending.budget = true;
                }
            }
            if w.trash && !self.stopped() {
                // Not while a reclaim pass runs: it would put back a dir being checked.
                let _one = lock(&self.pass);
                self.empty_trash();
                self.report_stuck();
            }
            if w.orphans && !self.stopped() {
                self.orphans_pass();
            }
            if w.sweep && !self.stopped() {
                self.sweep_pass();
            }
            self.drives.rest();
        }
    }

    /// Trash dirs of recorded target dirs (`<dir>.mmrc-trash-<n>` next to them) that no
    /// journal names: deleted under the reclaim's checks ([`delete_orphan`]).
    fn orphans_pass(&self) {
        let _one = lock(&self.pass);
        let journal = match self.trash.lock() {
            Ok(j) => j,
            Err(e) => {
                return crate::log::limited("janitor_journal", |n| {
                    tracing::warn!("locking the trash journal: {e}{}", crate::log::more(n))
                });
            }
        };
        let named: HashSet<PathBuf> = (journal.list().into_iter())
            .chain(self.waited.list())
            .collect();
        for r in self.targets.list() {
            let (Some(parent), Some(name)) = (r.dir.parent(), r.dir.file_name()) else {
                continue;
            };
            if self.out_of_reach(&r) {
                continue;
            }
            let mut prefix = name.to_owned();
            prefix.push(".mmrc-trash-");
            for e in fs::read_dir(parent).into_iter().flatten().flatten() {
                let t = e.path();
                let ours = e.file_name().as_bytes().starts_with(prefix.as_bytes())
                    && is_trash(&t)
                    && e.file_type().is_ok_and(|ft| ft.is_dir());
                if !ours || named.contains(&t) || self.stopped() {
                    continue;
                }
                match delete_orphan(&t, &r) {
                    Ok(true) => tracing::info!("deleted unjournaled trash {}", t.display()),
                    Ok(false) => {}
                    Err(e) => tracing::warn!("deleting {}: {e}", t.display()),
                }
            }
        }
    }

    /// Leftovers in every recorded target dir, and in `<dir>/stamps` (the stamps of compiles
    /// without a target dir), not swept within [`LEFTOVER_AGE`].
    fn sweep_pass(&self) {
        let mut list = self.targets.list();
        list.retain(|r| !self.out_of_reach(r));
        let gone: HashMap<PathBuf, bool> = list
            .iter()
            .map(|r| (r.dir.clone(), record_gone(r)))
            .collect();
        let stamps = self.dir.join("stamps");
        // No sweep time kept for a dir no longer recorded.
        let recorded: HashSet<PathBuf> = list
            .iter()
            .map(|r| r.dir.clone())
            .chain([stamps.clone()])
            .collect();
        lock(&self.swept).retain(|d, _| recorded.contains(d));
        for dir in recorded {
            if self.cut_short() {
                break;
            }
            let recent = lock(&self.swept)
                .get(&dir)
                .is_some_and(|t| t.elapsed() < LEFTOVER_AGE);
            if recent {
                continue;
            }
            match sweep_leftovers(&dir, LEFTOVER_AGE) {
                Ok(n) => {
                    self.stats
                        .leftovers_removed
                        .fetch_add(u64::from(n), Ordering::Relaxed);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && dir == stamps => {}
                // Kept while its volume is not mounted.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if gone.get(&dir).copied().unwrap_or(true) && !self.unplugged(&dir) {
                        self.targets.forget(&dir);
                        self.units.forget_dir(&dir);
                    }
                }
                Err(e) => {
                    crate::log::limited_for("janitor_leftovers", &dir.to_string_lossy(), |n| {
                        tracing::warn!("leftovers in {}: {e}{}", dir.display(), crate::log::more(n))
                    })
                }
            }
            lock(&self.swept).insert(dir, Instant::now());
        }
        self.targets.save_if_due();
    }

    /// The units requests named.
    pub fn units(&self) -> &Arc<Units> {
        &self.units
    }

    /// Follow the config (at start and at each reload): `janitor`, the tidy keys over the
    /// daemon's options, and `storage_share` and `cache_size_gb` (once a budget pass has run,
    /// a change to them queues another).
    pub fn set_config(self: &Arc<Self>, cfg: &crate::config::Config) {
        let keys = (cfg.storage_share(), cfg.cache_size_gb);
        let changed = std::mem::replace(&mut *lock(&self.budget_keys), keys) != keys;
        if changed && lock(&self.usage).is_some() {
            *lock(&self.looked) = None;
            *lock(&self.rests_until) = None;
            self.budget();
        }
        self.set_enabled(cfg.janitor());
        *lock(&self.protect_live) = cfg.store_overrides().into_iter().map(|(_, r)| r).collect();
        let d = self.tidy_defaults;
        *lock(&self.tidy) = TidySettings {
            on: cfg.tidy(),
            unit_keep: cfg.tidy_unit_keep().unwrap_or(d.unit_keep),
            older_keep: cfg.tidy_unit_keep().unwrap_or(d.older_keep),
            gone_idle: cfg.gone_idle().unwrap_or(d.gone_idle),
            gone_outside: cfg.gone_idle().unwrap_or(d.gone_outside),
            stale_idle: cfg.stale_idle().unwrap_or(d.stale_idle),
            toolchain_keep: d.toolchain_keep,
        };
    }

    /// Ask `w` whether the storage's drive hangs (the first call wins).
    pub fn set_drive(&self, w: Arc<crate::daemon::drive::DriveWatch>) {
        self.drives.set_storage(w);
    }

    /// `p` is on a drive that hangs: a pass that touched it would never end, nor do its work on
    /// other drives.
    pub(crate) fn hung(&self, p: &Path) -> bool {
        self.drives.hung(p)
    }

    /// No drive but the storage's is of interest for now ([`Drives::rest`]).
    pub(crate) fn rest_drives(&self) {
        self.drives.rest();
    }

    /// The dir of record `r` is on a drive that hangs, or a checkout of it is, which judging it
    /// reads.
    fn out_of_reach(&self, r: &TargetRecord) -> bool {
        self.hung(&r.dir) || r.checkouts.iter().any(|c| self.hung(&c.path))
    }

    /// `dir` is in the storage folder, which is missing now (its drive unplugged, or hanging):
    /// its record is kept for when the drive is back.
    fn unplugged(&self, dir: &Path) -> bool {
        self.hung(dir)
            || (self.storage.as_deref())
                .is_some_and(|s| dir.starts_with(s) && !crate::storage::is_ready(s))
    }

    /// What no reclaim may contain: the state dir (first), the store roots at start, and the
    /// `[[store]]` roots of the config in force.
    fn protected(&self) -> Vec<PathBuf> {
        let mut all = self.protect.clone();
        for r in lock(&self.protect_live).iter() {
            if !all.contains(r) {
                all.push(r.clone());
            }
        }
        all
    }

    /// [`Janitor::protected`], each also as its canonical path.
    fn protected_spellings(&self) -> Vec<PathBuf> {
        (self.protected().iter())
            .flat_map(|p| match self.hung(p) {
                true => vec![p.clone()],
                false => spellings(p),
            })
            .collect()
    }

    /// The records whose dirs are there, each with its dir's canonical path (the dir as
    /// recorded if that can't be read) and device, once the recorded devices are brought up to
    /// date. A
    /// record whose dir is gone for good is forgotten with its units ([`record_gone`]); one
    /// whose volume is not mounted, or hangs, is kept but left out, its dir in the second list.
    #[allow(clippy::type_complexity)]
    fn present(&self) -> (Vec<(TargetRecord, PathBuf, u64)>, Vec<PathBuf>) {
        let (mut present, mut away) = (Vec::new(), Vec::new());
        for r in self.targets.list() {
            if self.out_of_reach(&r) {
                away.push(r.dir);
                continue;
            }
            match fs::symlink_metadata(&r.dir) {
                Ok(m) => {
                    let dev = crate::sys::fs::stat_of(&r.dir, &m).map_or(0, |s| s.dev);
                    self.targets.set_dev(&r, dev);
                    let at = fs::canonicalize(&r.dir).unwrap_or_else(|_| r.dir.clone());
                    present.push((r, at, dev));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if record_gone(&r) && !self.unplugged(&r.dir) {
                        self.targets.forget(&r.dir);
                        self.units.forget_dir(&r.dir);
                    } else {
                        away.push(r.dir);
                    }
                }
                Err(_) => {}
            }
        }
        (present, away)
    }

    /// Run the pressure order with `f` (the daemon's store eviction) when a tidy pass leaves a
    /// volume short (the first call wins).
    pub fn set_pressure(&self, f: PressureFn) {
        let _ = self.pressure.set(f);
    }

    /// Ask `f` which toolchains the configured peers report (the first call wins).
    pub fn set_peer_toolchains(&self, f: PeerToolchainsFn) {
        let _ = self.peer_toolchains.set(f);
    }

    /// Queue a tidy pass on the worker (the watchdog's timer).
    pub fn tidy(self: &Arc<Self>) {
        self.request(Work {
            tidy: true,
            ..Work::default()
        });
    }

    /// Queue a budget pass over the storage folder on the worker (the watchdog's timer); none
    /// while one runs, which is the pass asked for, nor soon after a long one ([`PASS_REST`]).
    /// The worker leaves it out if nothing changed since the last
    /// ([`Janitor::within_budget_still`]).
    pub fn budget(self: &Arc<Self>) {
        let rests = lock(&self.rests_until).is_some_and(|t| Instant::now() < t);
        if rests || self.budgeting.load(Ordering::Relaxed) {
            return;
        }
        self.request(Work {
            budget: true,
            ..Work::default()
        });
    }

    /// Measure and hold the storage folder's stores through `b` (the first call wins), and
    /// queue the first budget pass.
    pub fn set_store_budget(self: &Arc<Self>, b: StoreBudget) {
        if self.store_budget.set(b).is_ok() {
            self.budget();
        }
    }

    /// The storage folder as the last budget pass left it (`None` before one, or without a
    /// folder).
    pub fn folder_usage(&self) -> Option<FolderUsage> {
        *lock(&self.usage)
    }

    /// A request of the cargo `cargo_pid` (0: unknown) arrived. The first arms one tidy pass,
    /// run once that cargo exits (at once if it can't be watched): a laptop that slept through
    /// the timer still tidies.
    pub fn first_build(self: &Arc<Self>, cargo_pid: u32) {
        if self.first_build.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak = Arc::downgrade(self);
        let pid = crate::sys::Pid::try_from(cargo_pid).unwrap_or(0);
        crate::daemon::procwatch::ProcWatch::global().on_exit(
            pid,
            Box::new(move || {
                if let Some(j) = weak.upgrade() {
                    j.tidy();
                }
            }),
        );
    }

    /// Build `build`, of cargo `cargo_pid`, compiles into `target` now: its command
    /// ([`tidy::command_id`], read once). When that cargo has exited, what the build took the
    /// place of there goes ([`Janitor::ended_pass`]).
    pub fn build_seen(self: &Arc<Self>, cargo_pid: u32, build: u64, target: &Path) -> u64 {
        let target = resolve_parents(target);
        if let Some(b) = lock(&self.builds).get_mut(&build) {
            b.dirs.insert(target);
            return b.command;
        }
        let argv = crate::farm::progress::argv_of(cargo_pid);
        let command = match crate::farm::progress::cwd_of(cargo_pid) {
            Some(cwd) if !argv.is_empty() => tidy::command_id(&cwd, &argv),
            _ => tidy::COMMAND_UNKNOWN,
        };
        let first = {
            let mut g = lock(&self.builds);
            let first = !g.contains_key(&build);
            let b = g.entry(build).or_default();
            b.command = command;
            b.dirs.insert(target);
            first
        };
        if first {
            let weak = Arc::downgrade(self);
            let ended = move || {
                if let Some(j) = weak.upgrade() {
                    let b = lock(&j.builds).remove(&build).unwrap_or_default();
                    lock(&j.ended).extend(b.dirs);
                    j.request(Work {
                        ended: true,
                        ..Work::default()
                    });
                }
            };
            let pid = crate::sys::Pid::try_from(cargo_pid).unwrap_or(0);
            let watch = crate::daemon::procwatch::ProcWatch::global();
            if watch.on_exit_unless_lost(pid, Box::new(ended)).is_none() {
                // The passes on the timer see to it.
                lock(&self.builds).remove(&build);
            }
        }
        command
    }

    /// Let go of the units that builds which ended took the place of, in their target dirs
    /// ([`tidy::replaced_units`]): at once, not after a time, so that a target dir holds one
    /// build of each thing. A dir another cargo builds in now is left to that one's end, or
    /// to [`Janitor::older_pass`].
    fn ended_pass(&self) {
        // What ran that cargo lets go of its pool slot, and ends, just after it.
        std::thread::sleep(ENDED_GRACE);
        let dirs = std::mem::take(&mut *lock(&self.ended));
        let s = *lock(&self.tidy);
        if !s.on || !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let now = SystemTime::now();
        let replaced = |records: &[Arc<tidy::UnitRecord>]| {
            let in_dirs = |r: &&Arc<tidy::UnitRecord>| {
                (r.id.profile_dir.ancestors()).any(|a| dirs.contains(a) && !self.hung(a))
            };
            let mine: Vec<_> = records.iter().filter(in_dirs).cloned().collect();
            tidy::replaced_units(&mine, now, s.older_keep, &tidy::was_made)
        };
        // Most builds take the place of nothing.
        if replaced(&self.units.list()).is_empty() {
            return;
        }
        let _one = lock(&self.pass);
        let Ok(journal) = self.trash.lock() else {
            return;
        };
        for p in self.places() {
            let units = replaced(&self.units_in(&p));
            let cause = Cause {
                rule: Rule::Replaced(s.older_keep),
                what: WHY_REPLACED,
            };
            self.prune_recorded(units, &p, &journal, cause, 0, &|| false);
        }
    }

    /// A request, or a peer's job, ran on toolchain `tc`.
    pub fn toolchain_used(&self, tc: &crate::toolchain::Toolchain) {
        self.toolchains.used(tc);
    }

    /// A request arrived with `tools`, rustc args `args` and `env`, whatever becomes of it: a
    /// passthrough (clippy's or rustdoc's wrapper, `MMRC_DISABLE`, an uncacheable compile)
    /// uses its toolchain too. Its rustup toolchain, where that can be told
    /// without running anything, counts as used (see [`ToolchainUses::used_by`]).
    pub fn request_toolchain(&self, tools: &[String], args: &[String], env: &[(String, String)]) {
        let programs = tools.iter().chain(args.first()).map(Path::new);
        self.toolchains
            .used_by(programs, crate::envutil::lookup(env, "RUSTUP_TOOLCHAIN"));
    }

    /// Write the units and the toolchain uses if they changed and are due (the daemon's timer:
    /// requests only change them in memory).
    pub fn save_records(&self) {
        if self.records_handed_over.load(Ordering::Relaxed) {
            return;
        }
        self.units.save_if_due();
        self.toolchains.save(false);
        self.save_pruned();
    }

    /// Save the units and the toolchain uses now (the daemon exits).
    pub fn save_at_exit(&self) {
        if self.records_handed_over.load(Ordering::Relaxed) {
            return;
        }
        self.units.save_at_exit();
        self.toolchains.save(true);
        self.save_pruned();
    }

    /// What was tidied over the last [`WEEK`] (dirs reclaimed under pressure included).
    pub fn week(&self) -> Tidied {
        let mut w = lock(&self.week);
        forget_before(&mut w, SystemTime::now());
        w.iter().fold(Tidied::default(), |a, (_, t)| Tidied {
            bytes: a.bytes.saturating_add(t.bytes),
            dirs: a.dirs + t.dirs,
            units: a.units + t.units,
        })
    }

    /// Tidy passes in a row that ended with a volume short of `janitor_free`: two or more
    /// means tidying can't keep up (doctor).
    pub fn low_streak(&self) -> u32 {
        self.low_streak.load(Ordering::Relaxed)
    }

    /// The config's `tidy`.
    pub fn tidy_on(&self) -> bool {
        lock(&self.tidy).on
    }

    /// One tidy pass: (1) reclaim without pressure, (2) prune dead units, (3)
    /// toolchains, all only with `tidy` on; then (4) logs, (5) the leftovers (old upgrade
    /// transfers and checkouts copied here too) and trash.
    /// A pass that leaves a volume short of `janitor_free` runs the pressure order at once.
    fn tidy_pass(self: &Arc<Self>) {
        let s = *lock(&self.tidy);
        // First: the steps below read every target dir, which takes minutes.
        self.budget_part(true);
        if s.on && !self.stopped() {
            self.tidy_targets(&s);
            if !self.stopped() {
                self.toolchains_pass(s.toolchain_keep);
            }
        }
        cap_logs(&self.dir, LOG_CAP);
        if !self.stopped() {
            self.budget_pass();
        }
        if !self.stopped() {
            {
                let _one = lock(&self.pass);
                self.empty_trash();
                self.report_stuck();
            }
            self.sweep_pass();
            crate::farm::upgrade_exchange::prune(&self.dir);
            if !self.hung(&self.trees) {
                crate::remote::run::prune(&self.trees, crate::remote::run::KEEP);
            }
        }
        if self.short_of_space() {
            self.low_streak.fetch_add(1, Ordering::Relaxed);
            if !self.stopped() {
                if let Some(f) = self.pressure.get() {
                    f();
                }
                self.reclaim_pass(false);
                if !self.hung(&self.trees) {
                    crate::remote::run::prune(&self.trees, crate::remote::run::KEEP_SHORT);
                }
            }
        } else {
            self.low_streak.store(0, Ordering::Relaxed);
        }
        self.targets.save_if_due();
        self.save_records();
        self.stats.tidy_passes.fetch_add(1, Ordering::Relaxed);
    }

    /// Steps (1) and (2) of a tidy pass, with the trash journal held: recorded target dirs
    /// whose worktree is gone and idle `gone_idle`, or idle `stale_idle`, are reclaimed
    /// ([`judge`], [`reclaim`]) unless the config says `janitor = false`; in the others, dead
    /// units and stale incremental dirs are pruned ([`tidy::prune_paths`]). A held lock or a
    /// file in use skips a dir this pass.
    fn tidy_targets(&self, s: &TidySettings) {
        let _one = lock(&self.pass);
        let journal = match self.trash.lock() {
            Ok(j) => j,
            Err(e) => {
                return crate::log::limited("janitor_journal", |n| {
                    tracing::warn!("locking the trash journal: {e}{}", crate::log::more(n))
                });
            }
        };
        let now = SystemTime::now();
        let (all, away) = self.present();
        let mut order: Vec<(TargetRecord, &Path)> = (all.iter())
            .map(|(r, at, _)| (related(r, at, &all), at.as_path()))
            .collect();
        order.sort_by_key(|(r, _)| r.last_used);
        let reclaim_on = self.enabled.load(Ordering::Relaxed);
        let protect = self.protected_spellings();
        let mut live = Vec::new();
        for (r, at) in order {
            if self.cut_short() {
                return;
            }
            // `janitor = false` keeps whole target dirs, tidying or not.
            let why = match self.judge(&r, now, s.gone_idle) {
                _ if !reclaim_on => None,
                Verdict::Reclaim(w @ "worktree gone") => Some(w),
                _ => matches!(self.judge(&r, now, s.stale_idle), Verdict::Reclaim(_))
                    .then_some("idle"),
            };
            let protected = protect
                .iter()
                .any(|p| p.starts_with(&r.dir) || p.starts_with(at));
            if let (Some(why), false) = (why, protected || self.left_alone(&r)) {
                match reclaim(&r, &journal) {
                    Ok(Some(bytes)) => {
                        self.reclaimed(&r, bytes, why, true);
                        continue;
                    }
                    Ok(None) => {
                        self.stats
                            .tidy_skipped_locked
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => self.not_reclaimed(&r, &e),
                }
            }
            if !protected {
                live.push(r.dir);
            }
        }
        // Records of profile dirs that are gone (`cargo clean`) go: the file stays bounded. Not
        // those of a recorded dir on a volume that is not mounted.
        let (present, gone): (Vec<_>, Vec<_>) = self.units.list().into_iter().partition(|u| {
            let p = &u.id.profile_dir;
            let missing =
                matches!(fs::symlink_metadata(p), Err(e) if e.kind() == io::ErrorKind::NotFound);
            !missing || away.iter().any(|d| p.starts_with(d))
        });
        self.units
            .forget(&gone.into_iter().map(|u| u.id.clone()).collect::<Vec<_>>());
        let dead = tidy::dead_units(&present, now, s.unit_keep);
        let cutoff = now.checked_sub(s.unit_keep);
        // Each dir's units: those in it and in no recorded dir nested in it, grouped once
        // (per dir, the whole pass was cubic in the number of dirs).
        let mut by_owner: HashMap<&Path, Vec<tidy::UnitId>> = HashMap::new();
        for u in &dead {
            if let Some(o) = owner_of(&u.profile_dir, &live) {
                by_owner.entry(o.as_path()).or_default().push(u.clone());
            }
        }
        for d in &live {
            if self.cut_short() {
                return;
            }
            if fs::symlink_metadata(d).is_err() {
                continue;
            }
            let mine = by_owner.remove(d.as_path()).unwrap_or_default();
            let mine = mine.into_iter().map(|u| (u.clone(), u.profile_dir));
            let mut dead = DeadUnits::new(d, mine.collect());
            if let Some(c) = cutoff {
                dead.paths.extend(tidy::stale_incremental(d, c));
            }
            let ws = self.dated_as(d);
            let before = self.built(&ws, budget::last_built(&ws));
            let cause = Cause {
                rule: Rule::Dead(s.unit_keep),
                what: WHY_PRUNED,
            };
            match self.prune_units(d, &dead, cause, &journal) {
                Ok(Some(went)) => {
                    self.pruned(d, went.files, went.bytes);
                    self.touch(ws, before);
                }
                Ok(None) => {}
                Err(e) => self.refused(d, &e),
            }
        }
    }

    /// Prune `dead` from target dir `dir`, those of each profile dir by themselves
    /// ([`tidy::prune_paths`]), and forget what went. Where a cargo is in the way, a prune
    /// waits for it ([`Janitor::wait_for`]). `None`: nothing went.
    fn prune_units(
        &self,
        dir: &Path,
        dead: &DeadUnits,
        cause: Cause,
        journal: &JournalLock<'_>,
    ) -> io::Result<Option<Went>> {
        // Dead, and nothing of them on disk.
        let on_disk: HashSet<&Path> = dead.paths.iter().map(|(p, _)| p.as_path()).collect();
        let none: Vec<tidy::UnitId> = (dead.units.iter())
            .filter(|u| !on_disk.contains(&*u.profile))
            .map(|u| u.id.clone())
            .collect();
        if !none.is_empty() {
            self.units.forget(&none);
        }
        if on_disk.is_empty() {
            return Ok(None);
        }
        let mut went: Option<Went> = None;
        let checkouts = self.checkouts_of(dir);
        let done = tidy::prune_paths(dir, &dead.paths, &checkouts, journal, &mut |profile| {
            let went = went.get_or_insert_default();
            let before = went.units.len();
            for u in dead.units.iter().filter(|u| *u.profile == *profile) {
                went.files += u64::from(u.files);
                went.units.push(u.id.clone());
            }
            self.units.forget(&went.units[before..]);
        })?;
        if !done.busy.is_empty() {
            self.stats
                .tidy_skipped_locked
                .fetch_add(1, Ordering::Relaxed);
        }
        for (profile, locks) in done.busy {
            self.wait_for(dir, dead, profile, locks, cause);
        }
        if let Some(w) = &mut went {
            w.bytes = done.bytes;
        }
        Ok(went)
    }

    /// Have a prune of what `cause` lets go of in profile dir `profile` of target dir `dir` wait
    /// in line for cargo's `locks` there, as the next cargo would: a dir that several agents
    /// build in is never found free. Only where that frees something worth it, one per profile
    /// dir, and none in a pool's slot, which others leave alone while it is in use.
    fn wait_for(
        &self,
        dir: &Path,
        dead: &DeadUnits,
        profile: PathBuf,
        locks: Vec<PathBuf>,
        cause: Cause,
    ) {
        let Some(me) = self.me.get().filter(|_| self.may_wait()) else {
            return;
        };
        let Ok(rel) = profile.strip_prefix(dir) else {
            return;
        };
        if locks.is_empty() || is_pool_slot(dir) {
            return;
        }
        let depth = rel.components().count();
        let mine = DeadUnits {
            units: Vec::new(),
            paths: (dead.paths.iter().filter(|(p, _)| *p == profile))
                .cloned()
                .collect(),
        };
        let least = self.worth(dir);
        if held_up_to(&mine, least) < least {
            return;
        }
        let recorded: HashSet<Arc<Path>> = (dead.units.iter())
            .filter(|u| *u.profile == *profile)
            .map(|u| u.id.profile_dir.clone())
            .collect();
        {
            let mut w = lock(&self.waits);
            let now = Instant::now();
            w.rests.retain(|_, until| *until > now);
            if w.waiting.len() >= WAITS
                || w.rests.contains_key(&profile)
                || !w.waiting.insert(profile.clone())
            {
                return;
            }
        }
        let waiter = Waiter {
            janitor: me.clone(),
            dir: dir.to_path_buf(),
            profile,
            locks,
            roots: (recorded.iter())
                .filter_map(|p| Some(p.ancestors().nth(depth)?.to_path_buf()))
                .collect(),
            recorded,
            cause,
        };
        // Dropped if no thread can be had: it waits no more.
        let _ = std::thread::Builder::new()
            .name("mmrc-prune-wait".into())
            .spawn(move || waiter.run());
    }

    /// Prunes may wait for a cargo, and do their work after.
    fn may_wait(&self) -> bool {
        !self.stopped() && self.enabled.load(Ordering::Relaxed) && self.tidy_on()
    }

    /// The prune `w` waited for: its profile dir's locks are `held`. What goes is told again, for
    /// builds have run since. False if it is to wait again: a program there is in use.
    fn prune_waited(&self, w: &Waiter, mut held: Held) -> bool {
        if !self.may_wait() || self.hung(&w.dir) {
            return true;
        }
        let records: Vec<Arc<tidy::UnitRecord>> = (self.units.list().into_iter())
            .filter(|r| (r.id.profile_dir.ancestors()).any(|a| w.roots.contains(a)))
            .collect();
        let now = SystemTime::now();
        let profile: Arc<Path> = w.profile.as_path().into();
        let units = (w.cause.rule.units(&records, now).into_iter())
            .filter(|u| w.recorded.contains(&u.profile_dir))
            .map(|u| (u, profile.clone()));
        let dead = DeadUnits::new(&w.dir, units.collect());
        let rels: Vec<&Path> = dead.paths.iter().map(|(_, rel)| rel.as_path()).collect();
        if rels.is_empty() {
            return true;
        }
        let Some(journal) = self.waited.lock_within(WAIT_HOLDING) else {
            return false;
        };
        let checkouts = self.checkouts_of(&w.dir);
        let moved = tidy::prune_profile(&w.dir, &w.profile, &rels, &mut held, &checkouts, &journal);
        let trash = match moved {
            Ok(Some(t)) => t,
            Ok(None) => return false,
            Err(e) => {
                self.refused(&w.dir, &e);
                return true;
            }
        };
        let units: Vec<tidy::UnitId> = dead.units.iter().map(|u| u.id.clone()).collect();
        self.units.forget(&units);
        // The next cargo's turn.
        drop(held);
        drop(journal);
        crate::sys::low_priority_thread();
        self.touch(self.dated_as(&w.dir), Some(now));
        let went = Went {
            files: dead.units.iter().filter(|u| u.files).count() as u64,
            bytes: tidy::trashed_bytes(&trash, &rels),
            units,
        };
        self.budget_pruned(&w.dir, &went, w.cause.what);
        match self.waited.delete(&trash) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {}
            _ => {
                if let Ok(j) = self.waited.lock() {
                    j.remove(&trash);
                }
            }
        }
        true
    }

    /// Delete what the journals list ([`JournalLock::empty`]); of the waiting prunes', only
    /// what an earlier daemon or a failure left, while none is under way.
    fn empty_trash(&self) {
        self.trash.empty();
        if lock(&self.waits).waiting.is_empty() {
            self.waited.empty();
        }
    }

    /// [`judge`], of a record that says idle also by what is on disk: a build mmrc did not serve
    /// (`MMRC_DISABLE=1`, another wrapper) leaves the record as it was, and changes the dirs.
    fn judge(&self, r: &TargetRecord, now: SystemTime, idle: Duration) -> Verdict {
        let v = judge(r, now, idle);
        if v == Verdict::Keep {
            return v;
        }
        let given = |built: Option<SystemTime>| match built {
            Some(t) if t > r.last_used => judge(
                &TargetRecord {
                    last_used: t,
                    ..r.clone()
                },
                now,
                idle,
            ),
            _ => v,
        };
        // Built no earlier than was found before: no walk where that keeps it.
        let known = lock(&self.found_built).get(&r.dir).copied();
        if known.is_some() && given(known) == Verdict::Keep {
            return Verdict::Keep;
        }
        let built = self.built(&self.dated_as(&r.dir), budget::last_built(&r.dir));
        if let Some(t) = built {
            let mut all = lock(&self.found_built);
            if all.len() >= PRUNED_MAX {
                all.clear();
            }
            all.insert(r.dir.clone(), t);
        }
        given(built)
    }

    /// What the prune record names target dir `d` as: its storage-folder workspace, else `d`.
    fn dated_as(&self, d: &Path) -> PathBuf {
        self.workspace_in_folder(d)
            .unwrap_or_else(|| d.to_path_buf())
    }

    /// When cargo last built storage-folder workspace (or target dir) `ws`, its dirs' newest time being
    /// `newest` ([`budget::Sizes::newest`], [`budget::last_built`]): `newest`, unless it is no
    /// later than the janitor's last prune there ([`budget::SETTLE`] after it), whose moves
    /// changed those dirs; then the time before that prune.
    fn built(&self, ws: &Path, newest: Option<SystemTime>) -> Option<SystemTime> {
        match lock(&self.touched).get(ws) {
            Some(&(at, before)) if newest.is_some_and(|n| n <= at + budget::SETTLE) => {
                before.or(newest)
            }
            _ => newest,
        }
    }

    /// The janitor pruned in storage-folder workspace (or target dir) `ws` just now, which cargo last built
    /// at `before`.
    fn touch(&self, ws: PathBuf, before: Option<SystemTime>) {
        let mut t = lock(&self.touched);
        if t.len() >= PRUNED_MAX && !t.contains_key(&ws) {
            let oldest = t
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(d, _)| d.clone());
            if let Some(d) = oldest {
                t.remove(&d);
            }
        }
        t.insert(ws, (SystemTime::now(), before));
        self.touched_dirty.store(true, Ordering::Relaxed);
    }

    /// Write the prune record if it changed since it was last written.
    fn save_pruned(&self) {
        if !self.touched_dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let ms = |t: SystemTime| {
            t.duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        };
        let rows: Vec<(String, u64, Option<u64>)> = lock(&self.touched)
            .iter()
            .filter_map(|(d, (at, before))| {
                Some((d.to_str()?.to_string(), ms(*at), before.map(ms)))
            })
            .collect();
        let path = self.dir.join(PRUNED_FILE);
        if let Err(e) = crate::daemon::keep::save(&path, PRUNED_KIND, &rows) {
            self.touched_dirty.store(true, Ordering::Relaxed);
            tracing::debug!("writing {}: {e}", path.display());
        }
    }

    /// The storage folder's workspace target dir `d` is (or is in), named as a budget pass
    /// names it (under the folder's real path, [`real_folder`]).
    fn workspace_in_folder(&self, d: &Path) -> Option<PathBuf> {
        let configured = self.storage.as_ref()?;
        let (storage, real) = real_folder(configured);
        let p = [&storage, &real, configured]
            .iter()
            .find_map(|s| d.strip_prefix(s).ok())
            .map(|rel| storage.join(rel))?;
        budget::workspace_of(&storage, &p)
    }

    /// The storage folder as a [`Look`] sees it now (without one, only the requests). `None`
    /// while it is missing or its drive hangs.
    fn look(&self) -> Option<Look> {
        let Some(storage) = self.storage.as_deref() else {
            return Some(Look {
                requests: self.stats.requests.load(Ordering::Relaxed),
                stored: 0,
                free: Some(0),
                at: SystemTime::now(),
            });
        };
        if self.hung(storage) || !crate::storage::is_ready(storage) {
            return None;
        }
        Some(Look {
            requests: self.stats.requests.load(Ordering::Relaxed),
            stored: (self.store_budget.get()?.stored)(),
            free: self.free(storage),
            at: SystemTime::now(),
        })
    }

    /// The last budget pass found the folder within its budget, and nothing changed since
    /// ([`Look::same`]), nor has anything grown old enough to go: on an idle machine a pass would
    /// read every build dir again for nothing.
    fn within_budget_still(&self) -> bool {
        let then = *lock(&self.looked);
        then.is_some_and(|then| {
            (self.look()).is_some_and(|now| now.same(&then) && !self.ages_out(then.at, now.at))
        })
    }

    /// Something the last builds used may have come of the age at which it goes
    /// ([`Janitor::older_pass`]) after `then`, up to `now`.
    fn ages_out(&self, then: SystemTime, now: SystemTime) -> bool {
        let requests = self.stats.requests.load(Ordering::Relaxed);
        let since = {
            let mut s = lock(&self.served);
            if s.0 != requests {
                *s = (requests, now);
            }
            s.1
        };
        let older = lock(&self.tidy).older_keep;
        [older, older.max(self.unused_keep)]
            .iter()
            .any(|&k| !k.is_zero() && since + k > then && since + k <= now)
    }

    /// What passes look after, drive by drive ([`Places`]), that of the storage folder first.
    /// Of the target dirs elsewhere those the janitor may touch at all: recorded, there, marked
    /// by cargo, holding nothing of mmrc's; not the checkouts of other machines' commands, which
    /// have rules of their own.
    fn places(&self) -> Vec<Places> {
        let ready = |s: &Path| !self.hung(s) && crate::storage::is_ready(s);
        let folder = (self.storage.as_deref()).filter(|s| ready(s)).map(|c| {
            let (storage, real) = real_folder(c);
            [storage, real, c.to_path_buf()]
        });
        let mut theirs: Vec<PathBuf> = self.storage.iter().cloned().collect();
        theirs.extend(folder.iter().flatten().cloned());
        theirs.push(self.trees.clone());
        let mut all: Vec<(Option<u64>, Places)> = Vec::new();
        if let Some(f) = folder {
            all.push((
                crate::sys::fs::device(&f[0]).ok(),
                Places {
                    at: f[0].clone(),
                    folder: Some(f),
                    outside: HashMap::new(),
                },
            ));
        }
        let mut protect = self.protected_spellings();
        protect.extend(theirs.iter().cloned());
        let (present, _) = self.present();
        let dirs: Vec<&(TargetRecord, PathBuf, u64)> = (present.iter())
            .filter(|(r, at, _)| {
                let both = [r.dir.as_path(), at.as_path()];
                !(theirs.iter()).any(|t| both.iter().any(|d| d.starts_with(t)))
                    && !(protect.iter()).any(|p| both.iter().any(|d| p.starts_with(d)))
                    && unsafe_to_reclaim(r).is_none()
            })
            .collect();
        // The outermost, by where they are: one dir may be recorded by several paths.
        let real: HashMap<&Path, &Path> = (dirs.iter())
            .map(|(r, at, _)| (at.as_path(), r.dir.as_path()))
            .collect();
        for (r, at, dev) in &dirs {
            if at.ancestors().skip(1).any(|a| real.contains_key(a)) {
                continue;
            }
            let i = match all.iter().position(|(d, _)| *d == Some(*dev)) {
                Some(i) => i,
                None => {
                    let outside = HashMap::new();
                    let (at, folder) = (r.dir.clone(), None);
                    all.push((
                        Some(*dev),
                        Places {
                            at,
                            folder,
                            outside,
                        },
                    ));
                    all.len() - 1
                }
            };
            let dir = real[at.as_path()];
            for p in [at, &r.dir] {
                all[i].1.outside.insert(p.clone(), dir.to_path_buf());
            }
        }
        all.into_iter().map(|(_, p)| p).collect()
    }

    /// What a prune or a reclaim on the drive of `at` must free to be worth it.
    fn worth(&self, at: &Path) -> u64 {
        (self.storage_budget)
            .or_else(|| store::volume_bytes(at))
            .map_or(0, budget::prune_least)
    }

    /// Reclaim the target dirs of `places` outside the storage folder whose worktree is gone, or
    /// that nobody built in for `stale_idle_days`. A tidy pass does so too, but once a day, and
    /// thousands of throwaway dirs fill a drive in less. Dirs that hold next to nothing together
    /// ([`budget::prune_least`]) are left to it: each reclaim looks at every process.
    fn outside_pass(&self, places: &Places, journal: &JournalLock<'_>) {
        let s = *lock(&self.tidy);
        if !s.on || !self.enabled.load(Ordering::Relaxed) || places.outside.is_empty() {
            return;
        }
        let worth = self.worth(&places.at);
        let now = SystemTime::now();
        let dirs: HashSet<PathBuf> = places.dirs().into_iter().collect();
        let (all, _) = self.present();
        let mut mine: Vec<TargetRecord> = (all.iter())
            .filter(|(r, ..)| dirs.contains(&r.dir) && !is_pool_slot(&r.dir))
            .map(|(r, at, _)| related(r, at, &all))
            .filter(|r| !self.left_alone(r))
            .collect();
        mine.sort_by_key(|r| r.last_used);
        let idle: Vec<(TargetRecord, &'static str)> = (mine.into_iter())
            .filter_map(|r| {
                let why = match self.judge(&r, now, s.gone_outside) {
                    Verdict::Reclaim(w @ "worktree gone") => w,
                    _ => match self.judge(&r, now, s.stale_idle) {
                        Verdict::Reclaim(w) => w,
                        Verdict::Keep => return None,
                    },
                };
                Some((r, why))
            })
            .collect();
        let mut held = 0;
        let enough = (idle.iter()).any(|(r, _)| {
            held += budget::allocated_up_to(&r.dir, worth - held);
            held >= worth
        });
        if !enough {
            return;
        }
        for (r, why) in idle {
            if self.cut_short() {
                return;
            }
            match reclaim(&r, journal) {
                Ok(Some(bytes)) => {
                    self.reclaimed(&r, bytes, why, true);
                    journal.empty();
                }
                Ok(None) => {
                    self.leave_alone(&r, BUSY_RETRY);
                    self.stats
                        .tidy_skipped_locked
                        .fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => self.not_reclaimed(&r, &e),
            }
        }
    }

    /// Let go, whatever the budget, of what has a newer build and what no build uses: in the
    /// workspaces of `places`, the units whose place a newer build took (left there by
    /// [`Janitor::ended_pass`]: another cargo was building) and units unused for
    /// [`crate::daemon::server::UNUSED_KEEP`]. The records tell them: nothing is measured.
    fn older_pass(&self, places: &Places, journal: &JournalLock<'_>) {
        let s = *lock(&self.tidy);
        if !s.on || self.cut_short() {
            return;
        }
        let at = &places.at;
        let drive = store::volume_bytes(at);
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let (records, now) = (self.units_in(places), SystemTime::now());
        let cause = Cause {
            rule: Rule::Replaced(s.older_keep),
            what: WHY_REPLACED,
        };
        let units = cause.rule.units(&records, now);
        self.prune_recorded(units, places, journal, cause, 0, &|| false);
        let unused = budget::unit_keep_on_drive(self.unused_keep, drive, self.free(at));
        let unused = unused.max(s.older_keep);
        let cause = Cause {
            rule: Rule::Unused(unused),
            what: WHY_OLDER,
        };
        let units = cause.rule.units(&self.units_in(places), now);
        self.prune_recorded(units, places, journal, cause, self.worth(at), &|| false);
    }

    /// A budget pass over the storage folder ([`crate::daemon::budget`]): measure its store,
    /// pools and build dirs and, over its budget, free the cheapest bytes first, down to
    /// [`budget::low_water`]: (1) workspaces whose checkout is gone, then those not built for
    /// long; (2) superseded units of the workspaces left
    /// (kept: those unused lately, of each profile dir's newest build, superseded by nothing,
    /// or their inputs; see [`tidy::dead_units`]), least recently used workspace first, those
    /// that hold next to nothing left out ([`budget::prune_least`]); (3)
    /// the store's coldest entries, down to [`budget::store_share`]; (4) workspaces idle a
    /// shorter while; (5) units of the workspaces left that no late build used
    /// ([`tidy::unused_units`]); (6) more of the store. The store's cap is held to what the rest leaves of
    /// the budget (also under it), so it is lowered once, at the end. Prunes and reclaims
    /// are those of a tidy pass, under every lock and
    /// in-use check ([`tidy::prune_paths`], [`reclaim`]); a pool slot's is also under its
    /// lease. With `janitor = false`, no workspace is reclaimed.
    ///
    /// Target dirs elsewhere on the folder's drive are workspaces too, and count toward the
    /// budget ([`Places`]), but step (4) takes them only from a nearly full drive
    /// ([`budget::short_of_reserve`]). Those on other drives are in no budget: only what is old
    /// goes there ([`Janitor::older_pass`], [`Janitor::outside_pass`]).
    fn budget_pass(&self) {
        self.budget_part(false);
    }

    /// [`Janitor::budget_pass`], or only what it does before it measures (`unmeasured`).
    fn budget_part(&self, unmeasured: bool) {
        if self.stopped() {
            return;
        }
        // The last figures stay while its drive hangs.
        if self.storage.as_deref().is_some_and(|s| self.hung(s)) {
            return;
        }
        let ready = (self.storage.as_deref()).is_some_and(crate::storage::is_ready);
        if !ready {
            *lock(&self.usage) = None;
        } else if self.store_budget.get().is_none() {
            return;
        }
        let _one = lock(&self.pass);
        // Before anything is measured: what changes during the pass is the next one's.
        let looked = self.look();
        *lock(&self.looked) = None;
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Relaxed);
            }
        }
        self.budgeting.store(true, Ordering::Relaxed);
        let _running = Running(&self.budgeting);
        let mut sizes = lock(&self.sizes);
        let journal = match self.trash.lock() {
            Ok(j) => j,
            Err(e) => {
                return crate::log::limited("janitor_journal", |n| {
                    tracing::warn!("locking the trash journal: {e}{}", crate::log::more(n))
                });
            }
        };
        journal.empty();
        // Measuring takes minutes where many builds run: what a drive lacks does not wait.
        let places = self.places();
        for p in &places {
            self.older_pass(p, &journal);
            self.outside_pass(p, &journal);
            self.prune_unmeasured(p, &journal);
        }
        let Some((places, [storage, ..])) =
            (places.first()).and_then(|p| Some((p, p.folder.as_ref()?)))
        else {
            // No budget to keep, and nothing else to do before something is built again.
            if !unmeasured && !self.cut_short() {
                *lock(&self.looked) = looked;
            }
            return;
        };
        // Nor for the stores' indexes, which take as long after a restart. What follows does, and
        // is asked for again once the first eviction pass, which waits for them, is over
        // ([`Janitor::after_eviction`]), and by the timer.
        let Some(sb) = (self.store_budget.get()).filter(|sb| !unmeasured && (sb.indexed)()) else {
            return;
        };
        let now = SystemTime::now();
        let measuring = Instant::now();
        let m = sizes.measure_with(storage, &places.dirs(), now);
        let measuring = measuring.elapsed();
        if self.cut_short() {
            return;
        }
        {
            let mut t = lock(&self.touched);
            let before = t.len();
            t.retain(|d, _| !d.starts_with(storage) || m.workspaces.iter().any(|w| &w.dir == d));
            if t.len() != before {
                self.touched_dirty.store(true, Ordering::Relaxed);
            }
        }
        let mut su = (sb.usage)();
        let store = su.bytes;
        let used = store + m.build + m.pools + m.outside;
        let share = lock(&self.budget_keys).0;
        let drive = store::volume_bytes(storage);
        let budget = match self.storage_budget {
            Some(b) => b,
            None => match (drive, self.free(storage)) {
                (Some(v), Some(f)) => budget::auto_budget(v, f, used, share),
                // No budget can be told: the stores' own caps hold.
                _ => return (sb.limit)(None),
            },
        };
        let goal = budget::goal(used, budget);
        let over = used > budget;
        if over || measuring > Duration::from_secs(60) {
            tracing::info!(
                "storage: {used} of {budget} bytes (store {store}, build dirs {}, pools {}, \
                 target dirs elsewhere {}), measured in {:.1} s",
                m.build,
                m.pools,
                m.outside,
                measuring.as_secs_f64()
            );
        }
        let enabled = self.enabled.load(Ordering::Relaxed);
        let protect = self.protected_spellings();
        // Each workspace with the records of target dirs in it, merged.
        let (all, _) = self.present();
        let mut cands: Vec<budget::Candidate> = Vec::new();
        let mut records: Vec<(Vec<PathBuf>, Option<TargetRecord>)> = Vec::new();
        let mut builds: Vec<Option<SystemTime>> = Vec::new();
        let mut of_ws: HashMap<PathBuf, Vec<&TargetRecord>> = HashMap::new();
        for (r, at, _) in &all {
            let by = [at, &r.dir].map(|p| places.find(p).map(|(_, ws)| ws));
            let [a, b] = by;
            for ws in a.iter().chain(b.as_ref().filter(|b| a.as_ref() != Some(b))) {
                of_ws.entry(ws.clone()).or_default().push(r);
            }
        }
        for w in &m.workspaces {
            let mine = of_ws.remove(&w.dir).unwrap_or_default();
            // Its last use: recorded, or cargo's last change to it (a build mmrc did not
            // serve, or a fresh one that ran no compile).
            let built = self.built(&w.dir, sizes.newest(&w.dir, budget::LAST_BUILT_DEPTH));
            builds.push(built);
            let merged = (built.is_some() || !mine.is_empty()).then(|| {
                let mut checkouts: Vec<CheckoutUse> = Vec::new();
                for c in mine.iter().flat_map(|r| &r.checkouts) {
                    if !checkouts.iter().any(|k| k.path == c.path) {
                        checkouts.push(c.clone());
                    }
                }
                TargetRecord {
                    dir: w.dir.clone(),
                    dev: crate::sys::fs::lstat(&w.dir).ok().map(|st| st.dev),
                    checkouts,
                    last_used: (mine.iter().map(|r| r.last_used))
                        .chain(built)
                        .max()
                        .unwrap_or(UNIX_EPOCH),
                }
            });
            cands.push(budget::Candidate {
                dir: w.dir.clone(),
                bytes: w.bytes,
                last_used: merged.as_ref().map(|r| r.last_used),
                gone: merged.as_ref().is_some_and(|r| {
                    !r.checkouts.is_empty() && r.checkouts.iter().all(checkout_gone)
                }),
                superseded: 0,
            });
            records.push((mine.iter().map(|r| r.dir.clone()).collect(), merged));
        }
        let pool_slot = |i: usize| m.workspaces[i].pool_slot;
        let outside = |i: usize| m.workspaces[i].outside;
        /// What all but the stores hold.
        struct Left {
            build: u64,
            pools: u64,
            outside: u64,
        }
        impl Left {
            fn all(&self) -> u64 {
                self.build + self.pools + self.outside
            }
        }
        let mut left = Left {
            build: m.build,
            pools: m.pools,
            outside: m.outside,
        };
        let take = |i: usize, n: u64, left: &mut Left| {
            let part = match (pool_slot(i), outside(i)) {
                (true, _) => &mut left.pools,
                (_, true) => &mut left.outside,
                _ => &mut left.build,
            };
            *part = part.saturating_sub(n);
        };
        // Superseded units of each workspace.
        let superseded = Cause {
            rule: Rule::Dead(self.pressure_keep),
            what: WHY_PRUNED,
        };
        let mut dead: Vec<DeadUnits> = vec![DeadUnits::default(); cands.len()];
        // Where a prune is not worth its walks and locks.
        let mut little: Vec<bool> = vec![false; cands.len()];
        let mut order = budget::Order::default();
        let present = || self.units_in(places);
        if over {
            let units = superseded.rule.units(&present(), now);
            dead = by_workspace(units, &cands, places);
            for (i, d) in dead.iter().enumerate().filter(|(_, d)| !d.units.is_empty()) {
                cands[i].superseded = (d.paths.iter())
                    .map(|(p, rel)| sizes.bytes_of(&p.join(rel), now))
                    .sum();
                let least = budget::prune_least(budget);
                little[i] = held_up_to(d, least) < least;
            }
            let free = self.free(storage);
            let idle = self.budget_idle.on_drive(drive, free);
            order = budget::order(&cands, now, &idle);
            // A project's own target dir holds the programs its user runs: over the budget it
            // goes after a day, sooner only if the drive needs the space.
            let short = drive.zip(free);
            if !short.is_some_and(|(v, f)| budget::short_of_reserve(v, f).is_some()) {
                order.last.retain(|&i| !outside(i));
            }
        } else if lock(&self.tidy).on {
            order = budget::order(&cands, now, &self.workspace_idle);
            // Elsewhere `stale_idle_days` says when ([`Janitor::outside_pass`]).
            order.stale.retain(|&(i, _)| !outside(i));
        }
        let reclaim_some = |steps: &[(usize, &'static str)],
                            cands: &[budget::Candidate],
                            store_now: u64,
                            left: &mut Left| {
            for &(i, why) in steps {
                if (over && left.all() + store_now <= goal) || self.cut_short() || !enabled {
                    return;
                }
                let (dirs, Some(rec)) = &records[i] else {
                    continue;
                };
                if protect.iter().any(|p| p.starts_with(&rec.dir)) {
                    continue;
                }
                // Next to nothing in it (an emptied slot): the looks at every process that a
                // reclaim takes would hold up those that free something.
                let least = budget::prune_least(budget);
                if self.left_alone(rec) || budget::allocated_up_to(&rec.dir, least) < least {
                    continue;
                }
                // A pool slot is reclaimed under its lease, which every run of it holds.
                let lease = match pool_slot(i) || is_pool_slot(&rec.dir) {
                    true => match slot_lease(&rec.dir) {
                        Some(f) => Some(f),
                        None => {
                            self.stats
                                .tidy_skipped_locked
                                .fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    },
                    false => None,
                };
                match reclaim(rec, &journal) {
                    Ok(Some(bytes)) => {
                        take(i, cands[i].bytes, left);
                        for d in dirs {
                            self.targets.forget(d);
                            self.units.forget_dir(d);
                        }
                        self.budget_reclaimed(&rec.dir, bytes, why);
                        journal.empty();
                    }
                    Ok(None) => {
                        self.leave_alone(rec, BUSY_RETRY);
                        self.stats
                            .tidy_skipped_locked
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => self.not_reclaimed(rec, &e),
                }
                drop(lease);
            }
        };
        reclaim_some(&order.stale, &cands, store, &mut left);
        // Prune units `d` of workspace `i`: whether they went.
        let prune_in = |(i, d): (usize, &DeadUnits),
                        cause: Cause,
                        cands: &mut [budget::Candidate],
                        sizes: &mut budget::Sizes,
                        left: &mut Left|
         -> bool {
            let dir = cands[i].dir.clone();
            match self.prune_units(&dir, d, cause, &journal) {
                Ok(Some(went)) => {
                    self.budget_pruned(&dir, &went, cause.what);
                    journal.empty();
                    // Measured again: a pruned file with another hard link left in the
                    // workspace (cargo's uplifted output) freed nothing.
                    let still = sizes.bytes_of(&dir, now).min(cands[i].bytes);
                    take(i, cands[i].bytes - still, left);
                    cands[i].bytes = still;
                    self.touch(dir, builds[i]);
                    return true;
                }
                Ok(None) => {}
                Err(e) => self.refused(&dir, &e),
            }
            false
        };
        if over {
            for &i in &order.prune {
                if left.all() + store <= goal || self.cut_short() {
                    break;
                }
                if !little[i] {
                    let d = (i, &dead[i]);
                    let (c, s) = (&mut cands, &mut sizes);
                    prune_in(d, superseded, c, s, &mut left);
                }
            }
        }
        // Blobs whose clones went are the store's alone now.
        let mut counted = m.build + m.pools + m.outside;
        let mut recount = |su: &mut FolderStores, now: u64| {
            if now < std::mem::replace(&mut counted, now) {
                *su = (sb.usage)();
            }
        };
        if over && left.all() + store > goal && !order.last.is_empty() {
            recount(&mut su, left.all());
            // The store's coldest entries go first (the cap below), down to its share.
            let least = su.bytes.min(su.shared() + budget::store_share(su.own));
            let last: Vec<(usize, &'static str)> = (order.last.iter())
                .map(|&i| (i, budget::WHY_LAST))
                .collect();
            reclaim_some(&last, &cands, least, &mut left);
        }
        // What is left is in use, but most of what a workspace in use holds may not be.
        let least = |su: &FolderStores| su.bytes.min(su.shared() + budget::store_share(su.own));
        if over && !self.cut_short() {
            recount(&mut su, left.all());
        }
        if over && enabled && left.all() + least(&su) > goal && !self.cut_short() {
            let keep = budget::unit_keep_on_drive(self.pressure_keep, drive, self.free(storage));
            let cause = Cause {
                rule: Rule::Unused(keep),
                what: WHY_UNUSED,
            };
            let units = cause.rule.units(&present(), now);
            let mut unused: Vec<(u64, usize, DeadUnits)> = (by_workspace(units, &cands, places)
                .into_iter())
            .enumerate()
            .filter(|(_, d)| !d.units.is_empty())
            .map(|(i, d)| (held(&d), i, d))
            .filter(|(n, ..)| *n >= budget::prune_least(budget))
            .collect();
            // The most first: each takes the workspace's locks.
            unused.sort_by_key(|(n, i, _)| (std::cmp::Reverse(*n), *i));
            // Most of it is shared with the store, which has it to itself then: told by
            // measuring that again, after each part of the budget worth it.
            let mut unshared = 0;
            for (n, i, d) in &unused {
                if left.all() + least(&su) <= goal || self.cut_short() {
                    break;
                }
                let (d, c, s) = ((*i, d), &mut cands, &mut sizes);
                if prune_in(d, cause, c, s, &mut left) {
                    unshared += n;
                }
                if unshared >= budget / 50 {
                    unshared = 0;
                    su = (sb.usage)();
                }
            }
            if unshared > 0 {
                su = (sb.usage)();
            }
        }
        if self.pressed.load(Ordering::Relaxed) {
            // Cut short: what was measured since is worth nothing.
            return;
        }
        recount(&mut su, left.all());
        let shared = su.shared();
        let cap = budget::store_cap(goal, left.all() + shared, su.own, su.ceiling);
        (sb.limit)(Some(cap));
        let store_now = su.bytes.min(cap + shared);
        self.report_stuck();
        self.targets.save_if_due();
        *lock(&self.usage) = Some(FolderUsage {
            budget,
            auto: self.storage_budget.is_none(),
            share: if self.storage_budget.is_none() {
                share
            } else {
                0
            },
            drive: drive.unwrap_or(0),
            store: store_now,
            store_cap: Some(cap + shared),
            pools: left.pools,
            build: left.build,
            workspaces: m.workspaces.iter().filter(|w| !w.outside).count() as u64,
            outside: left.outside,
            outside_dirs: m.workspaces.iter().filter(|w| w.outside).count() as u64,
            measured_unix_ms: now
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        });
        if !over {
            *lock(&self.looked) = looked;
        }
        self.stats.budget_passes.fetch_add(1, Ordering::Relaxed);
    }

    /// The checkouts built into `dir`, where a cargo that runs may still use what is in it. Not
    /// of a pool's slot, whose lease tells that: a cargo of the same checkout may have another
    /// slot.
    fn checkouts_of(&self, dir: &Path) -> Vec<PathBuf> {
        if is_pool_slot(dir) {
            return Vec::new();
        }
        (self.targets.list().into_iter())
            .filter(|r| r.dir.starts_with(dir) || dir.starts_with(&r.dir))
            .flat_map(|r| r.checkouts.into_iter().map(|c| c.path))
            .collect()
    }

    /// The units recorded in the workspaces of `places` whose profile dir is there.
    fn units_in(&self, places: &Places) -> Vec<Arc<tidy::UnitRecord>> {
        let mut there: HashMap<Arc<Path>, bool> = HashMap::new();
        (self.units.list().into_iter())
            .filter(|u| {
                let p = &u.id.profile_dir;
                *(there.entry(p.clone())).or_insert_with(|| places.find(p).is_some() && p.is_dir())
            })
            .collect()
    }

    /// On a nearly full drive ([`budget::short_of_reserve`]), prune the units no recent build
    /// used ([`tidy::unused_units`]) from the workspaces of `places`, those with
    /// most of them first, until the drive has its reserve again. The records tell them:
    /// nothing is measured.
    fn prune_unmeasured(&self, places: &Places, journal: &JournalLock<'_>) {
        let at = &places.at;
        let Some(drive) = store::volume_bytes(at) else {
            return;
        };
        let reserve = budget::reserve(drive);
        let free = self.free(at);
        let short = free.is_some_and(|f| budget::short_of_reserve(drive, f).is_some());
        if !short || !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let keep = budget::unit_keep_on_drive(self.pressure_keep, Some(drive), free);
        let cause = Cause {
            rule: Rule::Unused(keep),
            what: WHY_UNUSED,
        };
        let units = cause.rule.units(&self.units_in(places), SystemTime::now());
        self.prune_recorded(units, places, journal, cause, self.worth(at), &|| {
            self.free(at).is_none_or(|f| f >= reserve)
        });
    }

    /// Prune `units` from the workspaces of `places` they are in, those with most
    /// of them first, until `enough`. One where they hold less than `least` is left.
    fn prune_recorded(
        &self,
        units: Vec<tidy::UnitId>,
        places: &Places,
        journal: &JournalLock<'_>,
        cause: Cause,
        least: u64,
        enough: &dyn Fn() -> bool,
    ) {
        let mut in_ws: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for u in &units {
            if let Some((_, ws)) = places.find(&u.profile_dir) {
                *in_ws.entry(ws).or_default() += 1;
            }
        }
        let mut most: Vec<(usize, PathBuf)> = in_ws.into_iter().map(|(ws, n)| (n, ws)).collect();
        most.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let cands: Vec<budget::Candidate> = (most.into_iter())
            .map(|(_, dir)| budget::Candidate {
                dir,
                bytes: 0,
                last_used: None,
                gone: false,
                superseded: 0,
            })
            .collect();
        for (c, d) in cands.iter().zip(by_workspace(units, &cands, places)) {
            if self.cut_short() || enough() {
                return;
            }
            if d.units.is_empty() || held_up_to(&d, least) < least {
                continue;
            }
            let built = self.built(&c.dir, budget::last_built(&c.dir));
            match self.prune_units(&c.dir, &d, cause, journal) {
                Ok(Some(went)) => {
                    self.budget_pruned(&c.dir, &went, cause.what);
                    journal.empty();
                    self.touch(c.dir.clone(), built);
                }
                Ok(None) => {}
                Err(e) => self.refused(&c.dir, &e),
            }
        }
    }

    /// Count, report and log units pruned from workspace `dir`: `what` they are called.
    fn budget_pruned(&self, dir: &Path, went: &Went, what: &'static str) {
        let (n, bytes) = (went.files, went.bytes);
        self.stats
            .budget_units_pruned
            .fetch_add(n, Ordering::Relaxed);
        self.stats.budget_bytes.fetch_add(bytes, Ordering::Relaxed);
        tracing::info!(
            "storage: pruned {n} {what} in {} ({bytes} bytes): {}",
            dir.display(),
            tidy::some_names(&went.units, NAMES_LOGGED)
        );
        self.maintenance
            .report(format!("pruned {n} {what} in {}", dir.display()));
        self.event(dir, bytes, what, n);
    }

    /// Record workspace `dir` reclaimed over budget (`bytes` freed), and why.
    fn budget_reclaimed(&self, dir: &Path, bytes: u64, why: &str) {
        self.stats
            .budget_dirs_reclaimed
            .fetch_add(1, Ordering::Relaxed);
        self.stats.budget_bytes.fetch_add(bytes, Ordering::Relaxed);
        tracing::info!(
            "storage: reclaimed {} ({bytes} bytes, {why})",
            dir.display()
        );
        self.maintenance
            .report(format!("reclaimed {} ({why})", dir.display()));
        self.event(dir, bytes, why, 0);
    }

    /// Log (once a minute per dir) why `dir` was not reclaimed or pruned; when it is for what
    /// it holds, also report it, once (`status`, `doctor`).
    fn refused(&self, dir: &Path, e: &io::Error) {
        // For what it holds: it stays so until the user does something.
        if e.kind() == io::ErrorKind::InvalidInput && lock(&self.told).insert(dir.to_path_buf()) {
            self.maintenance.report(e.to_string());
        }
        crate::log::limited_for("janitor_refused", &dir.to_string_lossy(), |n| {
            tracing::info!("tidying {}: {e}{}", dir.display(), crate::log::more(n))
        })
    }

    /// Count, report and log `n` units with files pruned from target dir `dir` (`bytes` freed,
    /// stale incremental dirs included).
    fn pruned(&self, dir: &Path, n: u64, bytes: u64) {
        self.stats.tidy_units_pruned.fetch_add(n, Ordering::Relaxed);
        self.stats.tidy_bytes.fetch_add(bytes, Ordering::Relaxed);
        tracing::info!(
            "tidying: pruned {n} superseded units in {} ({bytes} bytes)",
            dir.display()
        );
        self.maintenance
            .report(format!("pruned {n} superseded units in {}", dir.display()));
        self.event(dir, bytes, WHY_PRUNED, n);
    }

    /// Step (3) of a tidy pass: each toolchain mmrc installed for matching
    /// ([`INSTALLED_TOOLCHAINS`]) that no request or peer's job used within `keep` is
    /// uninstalled with `rustup toolchain uninstall`, unless it is rustup's default, an
    /// override, a toolchain a configured peer reports now, used since the step began, or in
    /// use by a live process (its dir checked as a target dir is). Nothing is
    /// removed while that can't all be told (a peer that has not reported, rustup missing or
    /// failing, its dir not found). A user's own toolchains are never named in the file, so
    /// never removed.
    fn toolchains_pass(&self, keep: Duration) {
        let file = self.dir.join(INSTALLED_TOOLCHAINS);
        let installed = read_installed(&file);
        if installed.is_empty() {
            return;
        }
        let stale = stale_toolchains(&installed, &self.toolchains.last(), SystemTime::now(), keep);
        if stale.is_empty() {
            return;
        }
        let Some(peers) = self.peer_toolchains.get().map_or(Some(Vec::new()), |f| f()) else {
            return;
        };
        let peer_names: Vec<&str> = peers
            .iter()
            .flat_map(|l| l.split(|c: char| c.is_whitespace() || c == '(' || c == ')'))
            .filter(|w| !w.is_empty())
            .collect();
        let Some(rustup) = find_rustup() else {
            return;
        };
        let Some(default) = rustup_lines(&rustup, &["default"]) else {
            return;
        };
        let Some(overrides) = rustup_lines(&rustup, &["override", "list"]) else {
            return;
        };
        let mut kept: Vec<&str> = default
            .iter()
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        kept.extend(
            (overrides.iter())
                .filter(|l| !l.trim().eq_ignore_ascii_case("no overrides"))
                .filter_map(|l| l.split_whitespace().last()),
        );
        kept.extend(peer_names);
        let home = rustup_home();
        for name in stale {
            if self.stopped() {
                return;
            }
            if kept
                .iter()
                .any(|k| toolchain_base(k) == toolchain_base(&name))
            {
                continue;
            }
            // Right before: not used meanwhile (a request or a peer's job since the step
            // began), and no live process runs from it or in it. A toolchain whose
            // dir can't be found is kept: nothing could be checked.
            let now = SystemTime::now();
            let used_lately = self.toolchains.last().iter().any(|(n, t)| {
                toolchain_base(n) == toolchain_base(&name)
                    && now.duration_since(*t).map_or(true, |d| d <= keep)
            });
            let Some(dir) = home.as_deref().and_then(|h| toolchain_dir(h, &name)) else {
                continue;
            };
            if used_lately || !idle_twice(std::slice::from_ref(&dir), &[]) {
                crate::log::limited("janitor_toolchain_busy", |n| {
                    tracing::info!("toolchain {name} is in use: kept{}", crate::log::more(n))
                });
                continue;
            }
            match run_rustup(&rustup, &["toolchain", "uninstall", &name]) {
                Ok(_) => {
                    if let Err(e) = forget_installed(&file, &name) {
                        tracing::warn!("writing {}: {e}", file.display());
                    }
                    self.stats
                        .tidy_toolchains_removed
                        .fetch_add(1, Ordering::Relaxed);
                    tracing::info!("tidying: uninstalled toolchain {name} (unused)");
                    self.maintenance
                        .report(format!("uninstalled toolchain {name} (unused)"));
                }
                Err(e) => crate::log::limited("janitor_toolchain", |n| {
                    tracing::warn!("uninstalling toolchain {name}: {e}{}", crate::log::more(n))
                }),
            }
        }
    }

    /// A volume of a store or of a recorded target dir has less than `janitor_free` free.
    pub(crate) fn short_of_space(&self) -> bool {
        let mut probes: Vec<PathBuf> = self.protected()[1..].to_vec();
        probes.extend(self.targets.list().into_iter().map(|r| r.dir));
        probes.retain(|p| !self.hung(p));
        let mut devices = HashSet::new();
        probes.into_iter().any(|p| {
            let Some(at) = p.ancestors().find(|a| fs::metadata(a).is_ok()) else {
                return false;
            };
            let Ok(dev) = crate::sys::fs::device(at) else {
                return false;
            };
            if !devices.insert(dev) {
                return false;
            }
            self.free(at)
                .is_some_and(|f| f < janitor_free(self.janitor_free, store::volume_bytes(at)))
        })
    }

    /// Free bytes on the volume holding `p`: from the hooks if they say, else `statvfs`.
    fn free(&self, p: &Path) -> Option<u64> {
        self.hooks
            .free_bytes(p)
            .unwrap_or_else(|| store::free_bytes(p))
    }

    /// The steps of [`Janitor::reclaim_pass`] on a drive of `volume` bytes with `free` free.
    fn pressure_steps(&self, volume: Option<u64>, free: u64, gone_idle: Duration) -> Vec<Pressure> {
        let b = self.budget_idle;
        let mut steps = Vec::new();
        if let Some(v) = volume.filter(|v| budget::short_of_reserve(*v, free).is_some()) {
            steps.push(Pressure {
                gone: b.gone,
                idle: b.stale,
                until: budget::reserve(v),
                folder: false,
            });
        }
        steps.push(Pressure {
            gone: self.target_idle.min(gone_idle),
            idle: self.target_idle,
            until: janitor_free(self.janitor_free, volume),
            folder: false,
        });
        if let Some(v) = volume.filter(|v| free < janitor_free(0, Some(*v))) {
            let short = b.on_drive(volume, Some(free));
            for (idle, folder) in [(b.last, false), (short.last, true)] {
                steps.push(Pressure {
                    gone: b.gone.min(idle),
                    idle,
                    until: v / 100 * budget::LOW_PERCENT,
                    folder,
                });
            }
        }
        steps
    }

    /// On each volume short of space, reclaim recorded target dirs, least recently used first,
    /// by how idle they are ([`Janitor::judge`]), harder the less is free:
    /// 1. with less than 10% of it free ([`budget::short_of_reserve`]), as a storage folder over
    ///    its budget does: ten minutes with the worktree gone, else a day, until 15% is free;
    /// 2. with less than `janitor_free` free: `target_idle`, or `gone_idle` if that is less and
    ///    the worktree is gone, until that is free;
    /// 3. with less than 5% free, where builds begin to be held back
    ///    ([`budget::compiles_on`]): an hour, then ten minutes for the storage folder's own build
    ///    dirs and pool slots, until 10% is free.
    ///
    /// Each reclaimed dir
    /// is deleted at once and the volume's free space read again: a dir frees
    /// less than its files' sizes when they share blocks with the store's (clones) or other
    /// links. A record's use is the latest of its own and those of recorded dirs nested in it or
    /// holding it; its checkouts are theirs too. Unless `retry_all` (`mmrc clean`), a dir
    /// refused lately is left alone (see [`REFUSED_RETRY`], [`BUSY_RETRY`]).
    fn reclaim_pass(&self, retry_all: bool) {
        if !self.enabled.load(Ordering::Relaxed) || self.stopped() {
            return;
        }
        let _one = lock(&self.pass);
        // Another daemon on the state dir (draining) waits, and so does this one for it.
        let journal = match self.trash.lock() {
            Ok(j) => j,
            Err(e) => {
                return crate::log::limited("janitor_journal", |n| {
                    tracing::warn!("locking the trash journal: {e}{}", crate::log::more(n))
                });
            }
        };
        let (all, _) = self.present();
        lock(&self.refusals).retain(|_, (_, until)| Instant::now() < *until);
        let mut volumes: BTreeMap<u64, Vec<(TargetRecord, &Path)>> = BTreeMap::new();
        for (r, at, dev) in &all {
            volumes
                .entry(*dev)
                .or_default()
                .push((related(r, at, &all), at.as_path()));
        }
        let now = SystemTime::now();
        let gone_idle = lock(&self.tidy).gone_idle;
        let protect = self.protected_spellings();
        for mut records in volumes.into_values() {
            let probe = records[0].0.dir.clone();
            let Some(mut free) = self.free(&probe) else {
                continue;
            };
            let steps = self.pressure_steps(store::volume_bytes(&probe), free, gone_idle);
            records.sort_by_key(|(r, _)| r.last_used);
            let mut went: HashSet<&Path> = HashSet::new();
            let each = (steps.iter()).flat_map(|s| records.iter().map(move |r| (s, r)));
            for (step, (r, at)) in each {
                if self.stopped() {
                    break;
                }
                if free >= step.until
                    || went.contains(r.dir.as_path())
                    || step.folder && self.workspace_in_folder(&r.dir).is_none()
                {
                    continue;
                }
                if !retry_all && self.left_alone(r) {
                    continue;
                }
                let why = match self.judge(r, now, step.gone) {
                    Verdict::Reclaim(w @ "worktree gone") => w,
                    _ => match self.judge(r, now, step.idle) {
                        Verdict::Reclaim(w) => w,
                        Verdict::Keep => continue,
                    },
                };
                if protect
                    .iter()
                    .any(|p| p.starts_with(&r.dir) || p.starts_with(at))
                {
                    crate::log::limited_for("janitor_state", &r.dir.to_string_lossy(), |n| {
                        tracing::warn!(
                            "not reclaiming {}: it holds mmrc's state{}",
                            r.dir.display(),
                            crate::log::more(n)
                        )
                    });
                    continue;
                }
                // A run in a pool slot holds its lease between two builds too.
                let slot = is_pool_slot(&r.dir);
                let lease = slot.then(|| slot_lease(&r.dir)).flatten();
                if slot && lease.is_none() {
                    self.leave_alone(r, BUSY_RETRY);
                    continue;
                }
                let done = reclaim(r, &journal);
                drop(lease);
                match done {
                    Ok(Some(bytes)) => {
                        went.insert(&r.dir);
                        lock(&self.refusals).remove(&r.dir);
                        self.reclaimed(r, bytes, why, false);
                        journal.empty();
                        self.report_stuck();
                        // Read beside it: the dir is gone.
                        let beside = r.dir.parent().unwrap_or(&r.dir);
                        free = self.free(beside).unwrap_or(free.saturating_add(bytes));
                    }
                    Ok(None) => self.leave_alone(r, BUSY_RETRY),
                    Err(e) => self.not_reclaimed(r, &e),
                }
            }
        }
        self.targets.save_if_due();
    }

    /// Whether `r` was refused lately and not used since ([`REFUSED_RETRY`], [`BUSY_RETRY`]):
    /// no pass looks into it again so soon.
    fn left_alone(&self, r: &TargetRecord) -> bool {
        let all = lock(&self.refusals);
        (all.get(&r.dir))
            .is_some_and(|(used, until)| r.last_used <= *used && Instant::now() < *until)
    }

    /// See [`Janitor::left_alone`]: for `long` from now.
    fn leave_alone(&self, r: &TargetRecord, long: Duration) {
        lock(&self.refusals).insert(r.dir.clone(), (r.last_used, Instant::now() + long));
    }

    /// Target dir `r` was not reclaimed, and why.
    fn not_reclaimed(&self, r: &TargetRecord, e: &io::Error) {
        // One that is not there (it, or its drive) is no news: nothing to say, nor to look into
        // again soon.
        let gone = e.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(&r.dir).is_err();
        if gone || e.kind() == io::ErrorKind::InvalidInput {
            self.leave_alone(r, REFUSED_RETRY);
        }
        if !gone {
            self.refused(&r.dir, e);
        }
    }

    /// Report each trash dir that could not be deleted, once (`status`, `doctor`).
    fn report_stuck(&self) {
        let stuck = [&self.trash, &self.waited].map(TrashJournal::take_stuck);
        for (p, why) in stuck.into_iter().flatten() {
            self.maintenance.report(format!(
                "cannot delete {} ({why}): it is retried. Delete it by hand if it stays",
                p.display()
            ));
        }
    }

    /// Record a reclaimed dir: forget it (and its units), count it (as tidying, or under
    /// pressure), log it and append its event.
    fn reclaimed(&self, r: &TargetRecord, bytes: u64, why: &str, tidying: bool) {
        self.targets.forget(&r.dir);
        self.units.forget_dir(&r.dir);
        if tidying {
            self.stats
                .tidy_dirs_reclaimed
                .fetch_add(1, Ordering::Relaxed);
            self.stats.tidy_bytes.fetch_add(bytes, Ordering::Relaxed);
            tracing::info!(
                "tidying: reclaimed target dir {} ({bytes} bytes, {why})",
                r.dir.display()
            );
        } else {
            self.stats
                .janitor_reclaimed_dirs
                .fetch_add(1, Ordering::Relaxed);
            self.stats
                .janitor_reclaimed_bytes
                .fetch_add(bytes, Ordering::Relaxed);
            tracing::info!(
                "low on disk space: reclaimed target dir {} ({bytes} bytes, {why})",
                r.dir.display()
            );
        }
        self.maintenance
            .report(format!("reclaimed target dir {} ({why})", r.dir.display()));
        self.event(&r.dir, bytes, why, 0);
    }

    /// Append an event to `<dir>/janitor.jsonl` and count it in the week's tidying.
    fn event(&self, dir: &Path, bytes: u64, why: &str, units: u64) {
        let now = SystemTime::now();
        let event = JanitorEvent {
            at_unix_ms: now
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            dir: dir.to_path_buf(),
            bytes,
            why: why.to_string(),
            units,
        };
        {
            let mut w = lock(&self.week);
            w.push_back((now, tidied_by(&event)));
            forget_before(&mut w, now);
        }
        let res = serde_json::to_vec(&event)
            .map_err(io::Error::other)
            .and_then(|mut line| {
                line.push(b'\n');
                fs::File::options()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(&self.log)?
                    .write_all(&line)
            });
        if let Err(e) = res {
            tracing::warn!("writing {}: {e}", self.log.display());
        }
    }
}

/// Record `r` (its dir's canonical path `at`) as the janitor judges it: its last use the latest
/// of its own and those of recorded dirs (of `all`, each with its canonical path) that are it
/// under another spelling, nested in it or holding it, and their checkouts its too. Compared
/// by canonical path: `/tmp/t` and `/private/tmp/t` are one dir.
fn related(r: &TargetRecord, at: &Path, all: &[(TargetRecord, PathBuf, u64)]) -> TargetRecord {
    let mut eff = r.clone();
    for (o, o_at, _) in all {
        if o.dir != r.dir && (o_at.starts_with(at) || at.starts_with(o_at)) {
            eff.last_used = eff.last_used.max(o.last_used);
            eff.checkouts.extend(o.checkouts.iter().cloned());
        }
    }
    eff
}

/// The longest of `dirs` holding `p`.
fn owner_of<'a>(p: &Path, dirs: &'a [PathBuf]) -> Option<&'a PathBuf> {
    dirs.iter()
        .filter(|d| p.starts_with(d))
        .max_by_key(|d| d.as_os_str().len())
}

/// What an event adds to the week's tidying.
fn tidied_by(e: &JanitorEvent) -> Tidied {
    Tidied {
        bytes: e.bytes,
        dirs: u64::from(e.units == 0),
        units: e.units,
    }
}

/// Drop what is older than [`WEEK`] before `now` from the front of `w` (oldest first).
fn forget_before(w: &mut VecDeque<(SystemTime, Tidied)>, now: SystemTime) {
    while w
        .front()
        .is_some_and(|(at, _)| now.duration_since(*at).is_ok_and(|d| d > WEEK))
    {
        w.pop_front();
    }
}

/// The events of the last [`WEEK`] before `now` in `log` and its rotated `<log>.1`, oldest
/// first.
fn read_week(log: &Path, now: SystemTime) -> VecDeque<(SystemTime, Tidied)> {
    let mut rotated = log.as_os_str().to_owned();
    rotated.push(".1");
    let mut out: Vec<(SystemTime, Tidied)> = Vec::new();
    for f in [PathBuf::from(rotated), log.to_path_buf()] {
        let text = fs::read_to_string(&f).unwrap_or_default();
        for line in text.lines() {
            let Ok(e) = serde_json::from_str::<JanitorEvent>(line) else {
                continue;
            };
            let at = UNIX_EPOCH + Duration::from_millis(e.at_unix_ms);
            if now.duration_since(at).is_ok_and(|d| d <= WEEK) {
                out.push((at, tidied_by(&e)));
            }
        }
    }
    out.sort_by_key(|(at, _)| *at);
    out.into()
}

/// Step (4) of a tidy pass: every `*.jsonl` file in `dir` over `cap` bytes is rotated to
/// `<name>.1` (replacing the previous one), so it keeps its newest `cap` bytes or more.
pub fn cap_logs(dir: &Path, cap: u64) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let big =
            e.file_type().is_ok_and(|t| t.is_file()) && e.metadata().is_ok_and(|m| m.len() > cap);
        if name.as_bytes().ends_with(b".jsonl") && big {
            let mut rotated = name.clone();
            rotated.push(".1");
            if let Err(err) = fs::rename(e.path(), dir.join(rotated)) {
                tracing::warn!("rotating {}: {err}", e.path().display());
            }
        }
    }
}

/// `<dir>/installed-toolchains`: a line per toolchain mmrc installed for matching,
/// `<unix seconds> <rustup name>`, appended where it was installed (setup, and the daemon's
/// consented sync to a peer). Only these are ever uninstalled.
pub const INSTALLED_TOOLCHAINS: &str = "installed-toolchains";

/// `<dir>/toolchain-uses`: when requests and peers' jobs last used each rustup toolchain
/// (`<unix seconds> <rustup name>` per line).
pub const TOOLCHAIN_USES: &str = "toolchain-uses";

/// A line of [`INSTALLED_TOOLCHAINS`] for `name` installed at `at`.
pub fn installed_line(name: &str, at: SystemTime) -> String {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    format!("{secs} {name}")
}

/// Append to `<dir>/installed-toolchains` that mmrc installed rustup toolchain `name`
/// now (on this machine).
pub fn record_installed(dir: &Path, name: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut f = fs::File::options()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join(INSTALLED_TOOLCHAINS))?;
    writeln!(f, "{}", installed_line(name, SystemTime::now()))
}

/// The (install time, name) lines of an installed-toolchains file; a line without a time
/// counts as installed when the file was last written.
fn read_installed(file: &Path) -> Vec<(SystemTime, String)> {
    let Ok(text) = fs::read_to_string(file) else {
        return Vec::new();
    };
    let written = fs::metadata(file)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now());
    text.lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let (a, b) = (w.next()?, w.next());
            Some(match (a.parse::<u64>(), b) {
                (Ok(secs), Some(name)) => {
                    (UNIX_EPOCH + Duration::from_secs(secs), name.to_string())
                }
                _ => (written, a.to_string()),
            })
        })
        .collect()
}

/// The toolchains of `installed` ((install time, name) lines) whose latest install and latest
/// use (`uses`) are both more than `keep` before `now`, one name per toolchain: a toolchain
/// installed again (a line per install) counts from its latest.
fn stale_toolchains(
    installed: &[(SystemTime, String)],
    uses: &HashMap<String, SystemTime>,
    now: SystemTime,
    keep: Duration,
) -> Vec<String> {
    let mut latest: Vec<(&str, SystemTime)> = Vec::new();
    for (at, name) in installed {
        match latest
            .iter_mut()
            .find(|(n, _)| toolchain_base(n) == toolchain_base(name))
        {
            Some((_, t)) => *t = (*t).max(*at),
            None => latest.push((name, *at)),
        }
    }
    latest
        .into_iter()
        .filter(|(name, at)| {
            let used = (uses.iter())
                .filter(|(n, _)| toolchain_base(n) == toolchain_base(name))
                .map(|(_, t)| *t)
                .fold(*at, SystemTime::max);
            now.duration_since(used).is_ok_and(|d| d > keep)
        })
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Rewrite the installed-toolchains file `file` without `name`.
fn forget_installed(file: &Path, name: &str) -> io::Result<()> {
    let text = fs::read_to_string(file)?;
    let kept: String = text
        .lines()
        .filter(|l| {
            !l.split_whitespace()
                .any(|w| toolchain_base(w) == toolchain_base(name))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    let tmp = file.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, kept).and_then(|()| crate::sys::fs::rename(&tmp, file))
}

/// A rustup toolchain name without this host's `-<triple>` suffix (`1.92.0-aarch64-apple-darwin`
/// is `1.92.0`).
fn toolchain_base(name: &str) -> &str {
    let t = crate::remote::server::host_triple();
    name.strip_suffix(t.as_str())
        .and_then(|n| n.strip_suffix('-'))
        .unwrap_or(name)
}

/// rustup's home: `$RUSTUP_HOME`, else `~/.rustup`.
fn rustup_home() -> Option<PathBuf> {
    std::env::var_os("RUSTUP_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".rustup")))
}

/// The dir of toolchain `name` in rustup home `home`: `toolchains/<name>`, or
/// `toolchains/<name>-<host>` for a name without the host. `None` if neither is a real dir.
fn toolchain_dir(home: &Path, name: &str) -> Option<PathBuf> {
    let host = crate::remote::server::host_triple();
    [name.to_string(), format!("{name}-{host}")]
        .into_iter()
        .map(|n| home.join("toolchains").join(n))
        .find(|d| fs::symlink_metadata(d).is_ok_and(|m| m.is_dir()))
}

/// The `rustup` the daemon runs: the first on its `PATH`, else `$CARGO_HOME/bin/rustup` or
/// `~/.cargo/bin/rustup`.
fn find_rustup() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(crate::sys::fs::exe_name("rustup")));
    let home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")))
        .map(|c| c.join("bin").join(crate::sys::fs::exe_name("rustup")));
    on_path.chain(home).find(|p| p.is_file())
}

/// Run `rustup <args>` (through `spawn::output`): its stdout, or why it failed.
fn run_rustup(rustup: &Path, args: &[&str]) -> Result<String, String> {
    let spec = crate::spawn::Spec {
        program: rustup.to_path_buf(),
        args: args.iter().map(OsString::from).collect(),
        env: std::env::vars_os().collect(),
        cwd: Some(PathBuf::from("/")),
    };
    let out = crate::spawn::output(&spec).map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// The lines `rustup <args>` prints, or `None` if it fails.
fn rustup_lines(rustup: &Path, args: &[&str]) -> Option<Vec<String>> {
    let out = run_rustup(rustup, args).ok()?;
    Some(out.lines().map(str::to_string).collect())
}

#[derive(Debug, Default)]
struct Uses {
    /// Each sysroot's rustup toolchain name (`None`: not a rustup toolchain).
    names: HashMap<PathBuf, Option<String>>,
    last: HashMap<String, SystemTime>,
    dirty: bool,
    saved_at: Option<Instant>,
}

/// When requests and peers' jobs last used each rustup toolchain, kept in
/// `<dir>/toolchain-uses` (written at most once a [`SAVE_EVERY`], and at exit).
#[derive(Debug)]
pub struct ToolchainUses {
    path: PathBuf,
    inner: Mutex<Uses>,
    /// Held while the file is written: a save at exit waits for one under way, which has
    /// already taken the uses it found (marked clean), so it returns with them on disk.
    writing: Mutex<()>,
}

impl ToolchainUses {
    pub fn open(path: &Path) -> ToolchainUses {
        let mut last = HashMap::new();
        for line in fs::read_to_string(path).unwrap_or_default().lines() {
            let mut w = line.split_whitespace();
            if let (Some(Ok(secs)), Some(name)) = (w.next().map(str::parse::<u64>), w.next()) {
                last.insert(name.to_string(), UNIX_EPOCH + Duration::from_secs(secs));
            }
        }
        ToolchainUses {
            path: path.to_path_buf(),
            inner: Mutex::new(Uses {
                last,
                ..Uses::default()
            }),
            writing: Mutex::new(()),
        }
    }

    /// Toolchain `tc` was used now.
    pub fn used(&self, tc: &crate::toolchain::Toolchain) {
        let known = lock(&self.inner).names.get(&tc.sysroot).cloned();
        let name = match known {
            Some(n) => n,
            None => {
                let n = match crate::toolchain::origin(tc) {
                    crate::toolchain::ToolchainOrigin::Rustup { toolchain } => Some(toolchain),
                    _ => None,
                };
                lock(&self.inner)
                    .names
                    .insert(tc.sysroot.clone(), n.clone());
                n
            }
        };
        if let Some(name) = name {
            self.used_name(name);
        }
    }

    /// The rustup toolchains a request names without running anything were used now: the one
    /// each absolute path of `programs` (its tools; a workspace wrapper's rustc) is inside
    /// (`<rustup home>/toolchains/<name>/...`, links resolved), and `rustup_toolchain`, the
    /// `RUSTUP_TOOLCHAIN` rustup's proxies set (a name, not a path).
    pub fn used_by<'a>(
        &self,
        programs: impl Iterator<Item = &'a Path>,
        rustup_toolchain: Option<&str>,
    ) {
        let mut names: Vec<String> = programs
            .filter(|p| p.is_absolute())
            .filter_map(rustup_toolchain_of)
            .collect();
        names.extend(
            rustup_toolchain
                .filter(|n| !n.is_empty() && !n.contains('/'))
                .map(str::to_string),
        );
        for name in names {
            self.used_name(name);
        }
    }

    /// Rustup toolchain `name` was used now.
    fn used_name(&self, name: String) {
        let now = SystemTime::now();
        let mut i = lock(&self.inner);
        let fresh = i
            .last
            .get(&name)
            .is_some_and(|t| now.duration_since(*t).is_ok_and(|d| d < SAVE_EVERY));
        if !fresh {
            i.last.insert(name, now);
            i.dirty = true;
        }
    }

    /// Each toolchain's last use.
    pub fn last(&self) -> HashMap<String, SystemTime> {
        lock(&self.inner).last.clone()
    }

    /// Write the file if something changed and it is due (at exit: now), merged with what is
    /// in it: the latest use of each toolchain, so a daemon sharing the state dir (one
    /// draining) loses none of the other's uses.
    fn save(&self, at_exit: bool) {
        let due =
            |i: &Uses| i.dirty && (at_exit || i.saved_at.is_none_or(|t| t.elapsed() >= SAVE_EVERY));
        // Checked before waiting on a write under way: the timer never queues behind the file.
        if !at_exit && !due(&lock(&self.inner)) {
            return;
        }
        // One writer at a time, and at exit after the one under way (it read and wrote the
        // file without the uses lock: returning before it lands would lose its uses).
        let _one = if at_exit {
            lock(&self.writing)
        } else {
            match self.writing.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return,
            }
        };
        let mut last = {
            let mut i = lock(&self.inner);
            if !due(&i) {
                return;
            }
            i.dirty = false;
            i.saved_at = Some(Instant::now());
            i.last.clone()
        };
        for (name, t) in ToolchainUses::open(&self.path).last() {
            let e = last.entry(name).or_insert(t);
            *e = (*e).max(t);
        }
        let mut lines: Vec<String> = last.iter().map(|(n, t)| installed_line(n, *t)).collect();
        lines.sort();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        if let Err(e) =
            fs::write(&tmp, text).and_then(|()| crate::sys::fs::rename(&tmp, &self.path))
        {
            let _ = fs::remove_file(&tmp);
            lock(&self.inner).dirty = true;
            crate::log::limited("toolchain_uses_save", |n| {
                tracing::warn!("saving {}: {e}{}", self.path.display(), crate::log::more(n))
            });
        }
    }
}

/// Storage folder `configured` by its real path, as budget passes name what is in it
/// (without a Windows path's `\\?\` prefix), and that real path as the filesystem returns it.
fn real_folder(configured: &Path) -> (PathBuf, PathBuf) {
    let real = fs::canonicalize(configured).unwrap_or_else(|_| configured.to_path_buf());
    (crate::sys::fs::simplified(&real), real)
}

/// The rustup toolchain program `p` belongs to: its real path is
/// `<rustup home>/toolchains/<name>/<dir>/<program>`.
fn rustup_toolchain_of(p: &Path) -> Option<String> {
    let real = fs::canonicalize(p).ok()?;
    let root = real.parent()?.parent()?;
    match crate::toolchain::origin_at(&real, root) {
        crate::toolchain::ToolchainOrigin::Rustup { toolchain } => Some(toolchain),
        _ => None,
    }
}

/// Bytes per second the scrubber reads in a store of `total` bytes: a full pass per `period`,
/// at most `rate` (and at least 1).
pub fn scrub_rate(rate: u64, period: Duration, total: u64) -> u64 {
    let secs = period.as_secs_f64().max(1e-3);
    let spread = (total as f64 / secs).ceil() as u64;
    spread.clamp(1, rate.max(1))
}

/// The blob scrubber: each second ([`Scrubber::tick`]), each open store gets a step whose
/// budget is its rate ([`scrub_rate`]). A step reads whole blobs, so it may overshoot: the
/// overshoot is owed, and later steps wait it out, so the average stays within the rate.
#[derive(Debug)]
pub struct Scrubber {
    rate: u64,
    period: Duration,
    /// Each store's cursor and credit (bytes it may read now; negative while owed).
    stores: HashMap<PathBuf, (ScrubCursor, i128)>,
    /// When each store's cursor was last written ([`CURSOR_EVERY`]).
    saved: HashMap<PathBuf, Instant>,
}

/// The scrubber's cursor is written at most this often: a restart reads again what it went
/// over since.
const CURSOR_EVERY: Duration = Duration::from_secs(300);

impl Scrubber {
    pub fn new(opts: &Options) -> Scrubber {
        Scrubber {
            rate: opts.scrub_rate,
            period: opts.scrub_period,
            stores: HashMap::new(),
            saved: HashMap::new(),
        }
    }

    /// One second's scrubbing of `store` (nothing until its index is built). A corrupt blob
    /// counts in `scrub_corrupt`.
    pub fn tick(&mut self, store: &Store, stats: &Stats) {
        if !store.indexed() {
            return;
        }
        let (cursor, credit) = self
            .stores
            .entry(store.root().to_path_buf())
            .or_insert_with(|| (store.load_scrub_cursor(), 0));
        let rate = i128::from(scrub_rate(self.rate, self.period, store.bytes()));
        *credit = (*credit + rate).min(rate);
        if *credit <= 0 {
            return;
        }
        let before = *cursor;
        match store.scrub_step(*credit as u64, cursor) {
            Ok(r) => {
                *credit -= i128::from(r.bytes);
                stats
                    .scrub_corrupt
                    .fetch_add(u64::from(r.corrupt), Ordering::Relaxed);
                let due =
                    (self.saved.get(store.root())).is_none_or(|t| t.elapsed() >= CURSOR_EVERY);
                if *cursor != before && (due || r.wrapped) {
                    self.saved
                        .insert(store.root().to_path_buf(), Instant::now());
                    if let Err(e) = store.save_scrub_cursor(cursor) {
                        tracing::warn!(
                            "saving the scrub cursor of {}: {e}",
                            store.root().display()
                        );
                    }
                }
            }
            Err(e) => crate::log::limited_for("scrub", &store.root().to_string_lossy(), |n| {
                tracing::warn!(
                    "scrubbing {}: {e}{}",
                    store.root().display(),
                    crate::log::more(n)
                )
            }),
        }
    }

    /// Forget stores no longer open.
    pub fn retain(&mut self, open: &HashSet<PathBuf>) {
        self.stores.retain(|root, _| open.contains(root));
        self.saved.retain(|root, _| open.contains(root));
    }
}

/// Run the calling thread at background priority: `QOS_CLASS_BACKGROUND` on macOS (throttled
/// CPU and I/O), the lowest nice value elsewhere. Best effort. Not with the test hooks: tests
/// wait for what these threads do, for minutes where the machine is busy.
pub fn background_priority() {
    if !cfg!(feature = "test-hooks") {
        crate::sys::background_thread();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    /// A cargo-looking target dir `<root>/<name>` with a `debug/.cargo-lock` and some output.
    fn target(root: &Path, name: &str) -> PathBuf {
        let t = root.join(name);
        fs::create_dir_all(t.join("debug/deps")).unwrap();
        fs::write(
            t.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n",
        )
        .unwrap();
        fs::write(t.join("debug/.cargo-lock"), "").unwrap();
        fs::write(t.join("debug/deps/libx.rlib"), vec![7u8; 1000]).unwrap();
        t
    }

    fn checkout(path: &Path, ago: Duration) -> CheckoutUse {
        CheckoutUse {
            path: path.to_path_buf(),
            dev: crate::sys::fs::device(path).ok(),
            last_used: SystemTime::now() - ago,
        }
    }

    fn record(dir: &Path, co: &Path, ago: Duration) -> TargetRecord {
        TargetRecord {
            dir: dir.to_path_buf(),
            dev: crate::sys::fs::lstat(dir).ok().map(|s| s.dev),
            checkouts: vec![checkout(co, ago)],
            last_used: SystemTime::now() - ago,
        }
    }

    /// Hold an exclusive `flock` on `p`, as a building cargo does.
    fn hold(p: &Path) -> fs::File {
        let f = fs::File::options().read(true).write(true).open(p).unwrap();
        // SAFETY: flock on a descriptor we own.
        assert_eq!(crate::sys::flock_rc(&f, crate::sys::LOCK_EX), 0);
        f
    }

    fn journal(td: &Path) -> TrashJournal {
        TrashJournal::open(&td.join("trash"))
    }

    /// Reclaimed, waiting out a moment where another test's fork briefly shares a lock's
    /// descriptor (refusing then is the safe answer).
    fn reclaimed(r: &TargetRecord, j: &TrashJournal) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match reclaim(r, &j.lock().unwrap()).unwrap() {
                Some(b) => return b,
                None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                None => panic!("never reclaimed {}", r.dir.display()),
            }
        }
    }

    /// Not reclaimed, and still whole.
    fn refused(r: &TargetRecord, j: &TrashJournal) {
        let got = reclaim(r, &j.lock().unwrap());
        assert!(!matches!(got, Ok(Some(_))), "reclaimed: {got:?}");
        assert!(r.dir.join("debug/deps/libx.rlib").is_file(), "touched");
        assert!(j.list().is_empty(), "journaled: {:?}", j.list());
    }

    /// The scrubber writes its cursor as it starts, then only now and then.
    #[test]
    fn the_scrub_cursor_is_not_written_each_step() {
        let td = tempfile::tempdir().unwrap();
        let s = Store::open(&td.path().join("s"), u64::MAX).unwrap();
        for i in 0..8u8 {
            let p = td.path().join("b");
            fs::write(&p, vec![i; 1000]).unwrap();
            s.put_blob(&p).unwrap();
        }
        while !s.indexed() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut opts = Options::for_paths(&crate::test_util::state_paths(td.path()));
        opts.scrub_rate = 1000;
        opts.scrub_period = Duration::from_secs(1);
        let mut scrubber = Scrubber::new(&opts);
        let stats = Stats::default();
        scrubber.tick(&s, &stats);
        let first = s.load_scrub_cursor();
        assert_ne!(first, ScrubCursor::default());
        scrubber.tick(&s, &stats);
        scrubber.tick(&s, &stats);
        assert_ne!(scrubber.stores[s.root()].0, first, "went on");
        assert_eq!(s.load_scrub_cursor(), first, "written again");
    }

    /// Trash on a drive that is unplugged stays journaled, and is deleted when it is back;
    /// trash gone from a dir that is there is dropped.
    #[test]
    fn trash_on_a_missing_drive_stays_journaled() {
        let td = tempfile::tempdir().unwrap();
        let (drive, away) = (td.path().join("drive"), td.path().join("away"));
        let trash = drive.join("t.mmrc-trash-7");
        fs::create_dir_all(&trash).unwrap();
        let j = journal(td.path());
        for p in [&trash, &drive.join("u.mmrc-trash-8")] {
            j.add(p).unwrap();
            j.ready(p).unwrap();
        }
        fs::rename(&drive, &away).unwrap();
        assert_eq!(j.empty(), 0);
        assert_eq!(j.list().len(), 2);
        fs::rename(&away, &drive).unwrap();
        assert_eq!(j.empty(), 1);
        assert!(!trash.exists() && j.list().is_empty());
    }

    /// Another user's process is told by its command line where its executable can't be read.
    #[test]
    fn another_users_service_keeps_the_dir_it_runs_from() {
        let service = |argv: &[&str]| Proc {
            pid: 7,
            open: files_named(argv.iter().map(OsString::from).collect()),
            ..Proc::default()
        };
        let dirs = [PathBuf::from("/srv/app/target")];
        let used = |p: Proc| uses(&dirs, &[], vec![p], |_| Proc::default());
        assert!(used(service(&[
            "/srv/app/target/release/app",
            "--port",
            "80"
        ])));
        assert!(used(service(&[
            "/usr/bin/env",
            "/srv/app/target/release/app"
        ])));
        assert!(!used(service(&["/srv/app/run", "target/release/app"])));
    }

    /// A dir of the user's that `CARGO_TARGET_DIR` named (cargo's info file, not its tag) goes
    /// only if nothing at its top is anyone else's.
    #[test]
    fn a_dir_with_the_users_files_is_kept() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let j = journal(td.path());
        let named = |name: &str, tag: Option<&str>| {
            let t = target(td.path(), name);
            fs::remove_file(t.join("CACHEDIR.TAG")).unwrap();
            fs::write(t.join(".rustc_info.json"), "{}").unwrap();
            fs::create_dir_all(t.join("wasm32-unknown-unknown/release/.fingerprint")).unwrap();
            fs::create_dir_all(t.join("tmp")).unwrap();
            if let Some(tag) = tag {
                fs::write(t.join("CACHEDIR.TAG"), tag).unwrap();
            }
            t
        };
        let file = named("file", None);
        fs::write(file.join("measurements.csv"), "1").unwrap();
        let dir = named("dir", None);
        fs::create_dir_all(dir.join("doc")).unwrap();
        fs::write(dir.join("doc/thesis.txt"), "1").unwrap();
        // Another tool's cache tag says nothing about the rest.
        let sig = "Signature: 8a477f597d28d172789f06886806bc55\n";
        let other = named("other", Some(sig));
        fs::write(other.join("measurements.csv"), "1").unwrap();
        for t in [&file, &dir, &other] {
            refused(&record(t, &co, 40 * DAY), &j);
        }
        let ours = named("ours", None);
        // What mmrc's build-script trampoline leaves there on a drive other than its own.
        fs::write(ours.join(".mmrc-trampoline-2e3a-5c27-6b30-261e"), "x").unwrap();
        fs::create_dir_all(ours.join(".mmrc-stamps")).unwrap();
        assert!(reclaimed(&record(&ours, &co, 40 * DAY), &j) > 0);
        let made = named("made", Some(&format!("{sig}# tag created by cargo.\n")));
        fs::write(made.join("report.html"), "1").unwrap();
        assert!(reclaimed(&record(&made, &co, 40 * DAY), &j) > 0);
    }

    #[test]
    fn judge_idle_and_worktree_gone() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = td.path().join("t");
        let now = SystemTime::now();
        let idle = 3 * DAY;
        assert_eq!(
            judge(&record(&t, &co, 4 * DAY), now, idle),
            Verdict::Reclaim("idle")
        );
        assert_eq!(
            judge(&record(&t, &co, Duration::from_secs(3600)), now, idle),
            Verdict::Keep
        );
        // A worktree: `.git` is a file naming `<repo>/.git/worktrees/co`.
        let gitdir = td.path().join("repo/.git/worktrees/co");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(co.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        let old = record(&t, &co, 4 * DAY);
        assert_eq!(judge(&old, now, idle), Verdict::Reclaim("idle"));
        fs::remove_dir_all(&gitdir).unwrap();
        assert_eq!(judge(&old, now, idle), Verdict::Reclaim("worktree gone"));
        // Gone, but used recently: kept.
        let recent = record(&t, &co, Duration::from_secs(60));
        assert_eq!(judge(&recent, now, idle), Verdict::Keep);
        // The repository itself is not there (another volume, unmounted): not known gone.
        fs::remove_dir_all(td.path().join("repo")).unwrap();
        assert_eq!(judge(&old, now, idle), Verdict::Reclaim("idle"));
        // The checkout is gone from a mounted volume.
        let gone_co = td.path().join("co-gone");
        fs::create_dir_all(&gone_co).unwrap();
        let gone = record(&t, &gone_co, 4 * DAY);
        fs::remove_dir_all(&gone_co).unwrap();
        assert_eq!(judge(&gone, now, idle), Verdict::Reclaim("worktree gone"));
        // Its volume is unmounted (it was on another device than what is left): not gone.
        let mut unmounted = gone.clone();
        unmounted.checkouts[0].dev = unmounted.checkouts[0].dev.map(|d| d.wrapping_add(1));
        assert_eq!(judge(&unmounted, now, idle), Verdict::Reclaim("idle"));
        // One checkout gone, another present: not gone.
        let mut shared = gone.clone();
        shared.checkouts.push(checkout(&co, 4 * DAY));
        assert_eq!(judge(&shared, now, idle), Verdict::Reclaim("idle"));
    }

    /// Told to stop, the janitor leaves the rest of its trash, journaled, to the next daemon.
    #[test]
    fn trash_is_left_to_the_next_daemon_at_once() {
        let td = tempfile::tempdir().unwrap();
        let t = trash_name(&td.path().join("target"));
        fs::create_dir_all(t.join("debug/deps/a")).unwrap();
        fs::write(t.join("debug/deps/a/f"), b"x").unwrap();
        let old = TrashJournal::open(&td.path().join("trash"));
        old.add(&t).unwrap();
        old.ready(&t).unwrap();
        old.stop.store(true, Ordering::Relaxed);
        assert_eq!(old.empty(), 0);
        assert!(old.delete(&t).is_err());
        assert!(old.take_stuck().is_empty(), "cut short, not stuck");
        assert!(t.join("debug/deps/a/f").exists());
        let next = TrashJournal::open(&td.path().join("trash"));
        assert_eq!(next.list(), std::slice::from_ref(&t));
        assert_eq!(next.empty(), 1);
        assert!(!t.exists());
    }

    #[test]
    fn reclaim_refuses_held_cargo_lock() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let r = record(&t, &co, 4 * DAY);
        let held = hold(&t.join("debug/.cargo-lock"));
        refused(&r, &j);
        drop(held);
        // A `--target` build's lock, one level deeper, counts too.
        fs::create_dir_all(t.join("aarch64-apple-darwin/debug")).unwrap();
        let deep = t.join("aarch64-apple-darwin/debug/.cargo-build-lock");
        fs::write(&deep, "").unwrap();
        let held = hold(&deep);
        refused(&r, &j);
        drop(held);
        let bytes = reclaimed(&r, &j);
        assert!(bytes >= 1000, "{bytes}");
        assert!(!t.exists(), "still there");
        let trash = j.list();
        assert_eq!(trash.len(), 1, "{trash:?}");
        assert!(trash[0].is_dir());
        assert_eq!(j.empty(), 1);
        assert!(!trash[0].exists());
        assert!(j.list().is_empty());
        assert!(co.is_dir());
    }

    /// A pool slot (`<pools>/<ck>/slot-<i>`, the target dir the janitor records) is
    /// reclaimed while its `slot-<i>.cargo-home` link beside it names the real `CARGO_HOME`
    /// (here a temp stand-in, holding a package, and cargo-named locks held as by a busy cargo),
    /// and nothing reaches through the link: the home is whole, its bytes are not counted, and
    /// the link is not trash.
    #[test]
    fn pool_slot_reclaimed_beside_its_cargo_home_link() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let home = td.path().join("real-cargo-home");
        let pkg = home.join("registry/src/index-0123456789abcdef/dep-0.1.0");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("Cargo.toml"), "[package]\nname = \"dep\"\n").unwrap();
        fs::write(home.join(".package-cache"), "").unwrap();
        fs::write(home.join(".cargo-lock"), "").unwrap();
        let busy = (
            hold(&home.join(".package-cache")),
            hold(&home.join(".cargo-lock")),
        );
        let base = td.path().join("pools/0123456789abcdef");
        let slot = target(&base, "slot-0");
        fs::write(base.join("slot-0.lock"), "").unwrap();
        let link = base.join("slot-0.cargo-home");
        crate::sys::fs::symlink(&home, &link).unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let r = record(&slot, &co, 30 * DAY);
        assert!(matches!(
            judge(&r, SystemTime::now(), DAY),
            Verdict::Reclaim(_)
        ));
        // What the slot's own files free, walked alone.
        let expected = walk_target(&slot, true).unwrap().unwrap().bytes;

        assert_eq!(reclaimed(&r, &j), expected, "only the slot's bytes");
        assert!(!slot.exists());
        assert!(!is_trash(&link));
        assert_eq!(j.empty(), 1);
        assert_eq!(
            fs::read_link(&link).unwrap(),
            home,
            "the link is left alone"
        );
        assert!(pkg.join("Cargo.toml").is_file(), "the home is whole");
        assert!(base.join("slot-0.lock").is_file());
        drop(busy);
    }

    /// A copy of `sleep` at `exe`, run for a minute with cwd `cwd`.
    fn sleeper(exe: &Path, cwd: &Path) -> std::process::Child {
        sleeper_with(exe, cwd, std::process::Stdio::null())
    }

    /// [`sleeper`], with `stdin` open.
    fn sleeper_with(exe: &Path, cwd: &Path, stdin: std::process::Stdio) -> std::process::Child {
        // A copy of this test binary running `sleep_a_minute` (copies of system binaries are
        // killed at launch on recent macOS).
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::copy(std::env::current_exe().unwrap(), exe).unwrap();
        let child = std::process::Command::new(exe)
            .args([
                "--exact",
                "daemon::janitor::tests::sleep_a_minute",
                "--ignored",
                "--test-threads=1",
                "-q",
            ])
            .env(SLEEPER, "1")
            .current_dir(cwd)
            .stdin(stdin)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Up and running (not killed at launch).
        let deadline = Instant::now() + Duration::from_secs(30);
        while !processes().unwrap().iter().any(|p| {
            p.exe.as_deref() == Some(exe) || p.exe.as_deref() == exe.canonicalize().ok().as_deref()
        }) {
            assert!(Instant::now() < deadline, "the sleeper never ran");
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    /// Set for [`sleep_a_minute`] run as [`sleeper`].
    const SLEEPER: &str = "T28_JANITOR_SLEEPER";

    /// Not a test: what [`sleeper`] runs.
    #[test]
    #[ignore = "a helper process of the janitor's process tests"]
    fn sleep_a_minute() {
        if std::env::var_os(SLEEPER).is_some() {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// Cargo holds no lock while a test binary or `cargo run` program runs: a program
    /// running from the dir keeps it.
    #[test]
    fn reclaim_refuses_dir_a_program_runs_from() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let mut child = sleeper(&t.join("debug/deps/app_test-0123"), td.path());
        let r = record(&t, &co, 4 * DAY);
        refused(&r, &j);
        let _ = child.kill();
        let _ = child.wait();
        reclaimed(&r, &j);
    }

    /// A process whose cwd is inside the dir keeps it, and so does one whose cwd is in one of
    /// its checkouts (a `cargo test` between two test binaries).
    #[test]
    fn reclaim_refuses_dir_holding_a_cwd() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(co.join("src")).unwrap();
        let t = target(td.path(), "t");
        let r = record(&t, &co, 4 * DAY);
        let mut child = sleeper(&td.path().join("bin/sleeper"), &t.join("debug"));
        refused(&r, &j);
        let _ = child.kill();
        let _ = child.wait();
        let mut child = sleeper(&td.path().join("bin/sleeper2"), &co.join("src"));
        refused(&r, &j);
        let _ = child.kill();
        let _ = child.wait();
        reclaimed(&r, &j);
    }

    /// A nested build's lock four levels down (trybuild's
    /// `<t>/tests/trybuild/debug/.cargo-lock`) keeps the dir.
    #[test]
    fn reclaim_refuses_nested_lock_four_deep() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let nested = t.join("tests/trybuild/debug");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join(".cargo-lock"), "").unwrap();
        // trybuild's generated project is not a project of the user's.
        fs::create_dir_all(t.join("tests/trybuild/mycrate")).unwrap();
        fs::write(t.join("tests/trybuild/mycrate/Cargo.toml"), "").unwrap();
        let r = record(&t, &co, 4 * DAY);
        let held = hold(&nested.join(".cargo-lock"));
        refused(&r, &j);
        drop(held);
        reclaimed(&r, &j);
    }

    /// A symlinked profile dir keeps the dir, whether or not a build holds a lock behind
    /// the link, and nothing behind it is touched.
    #[test]
    fn reclaim_refuses_symlinked_profile_dir() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let outside = td.path().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join(".cargo-lock"), "").unwrap();
        let t = target(td.path(), "t");
        crate::sys::fs::symlink(&outside, t.join("release")).unwrap();
        let r = record(&t, &co, 4 * DAY);
        let held = hold(&outside.join(".cargo-lock"));
        refused(&r, &j);
        drop(held);
        refused(&r, &j);
        assert!(outside.join(".cargo-lock").is_file());
    }

    /// A link to a file inside a target dir is unlinked, never followed: the file it names
    /// stays, and isn't counted.
    #[test]
    fn reclaim_never_follows_file_links_out() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let outside = td.path().join("precious");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), vec![1u8; 50_000]).unwrap();
        let t = target(td.path(), "t");
        crate::sys::fs::symlink(outside.join("keep.txt"), t.join("debug/deps/link-file")).unwrap();
        let r = record(&t, &co, 4 * DAY);
        let bytes = reclaimed(&r, &j);
        assert!(bytes < 50_000, "followed a link: {bytes} bytes");
        assert_eq!(j.empty(), 1);
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap().len(), 50_000);

        // A target dir that is itself a link is refused, and its target untouched.
        let real = target(td.path(), "real");
        let link = td.path().join("linked");
        crate::sys::fs::symlink(&real, &link).unwrap();
        let e = reclaim(&record(&link, &co, 4 * DAY), &j.lock().unwrap()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(real.join("debug/deps/libx.rlib").is_file());
        assert!(link.symlink_metadata().is_ok());
    }

    /// Only cargo target dirs, and never one holding its checkout or a project at any depth,
    /// except where tools generate projects.
    #[test]
    fn reclaim_refuses_what_is_not_a_target_dir() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let plain = td.path().join("plain");
        fs::create_dir_all(plain.join("debug")).unwrap();
        fs::write(plain.join("file"), "x").unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let e = reclaim(&record(&plain, &co, 4 * DAY), &j.lock().unwrap()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(plain.join("file").is_file());
        let t = target(td.path(), "outer");
        let inner = t.join("checkout");
        fs::create_dir_all(&inner).unwrap();
        let e = reclaim(&record(&t, &inner, 4 * DAY), &j.lock().unwrap()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
        assert!(inner.is_dir());
        fs::remove_dir_all(&t).unwrap();
        for marker in [
            "Cargo.toml",
            "proj/Cargo.toml",
            ".git",
            "repo/.git",
            "a/b/c/repo/.git/HEAD",
            "debug/x/y/Cargo.toml",
            // Not a unit dir of the build-dir layout: `<hash>` is no hash.
            "debug/build/x/y/out/Cargo.toml",
            // A cargo home, its sources pruned: only its caches, locks and credentials.
            "cargo-home/.package-cache",
            "cargo-home/.global-cache",
            "cargo-home/credentials.toml",
            "cargo-home/credentials",
            "cargo-home/.crates.toml",
            "cargo-home/.crates2.json",
            ".package-cache-mutate",
        ] {
            let t = target(td.path(), "mixed");
            let m = t.join(marker);
            fs::create_dir_all(m.parent().unwrap()).unwrap();
            fs::write(&m, "").unwrap();
            let e = reclaim(&record(&t, &co, 4 * DAY), &j.lock().unwrap()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{marker}: {e}");
            assert!(m.exists());
            fs::remove_dir_all(&t).unwrap();
        }
        // Generated projects: `cargo package`, CARGO_TARGET_TMPDIR, trybuild, OUT_DIR.
        for marker in [
            "package/x-0.1.0/Cargo.toml",
            "tmp/fixture/.git/HEAD",
            "tests/trybuild/x/Cargo.toml",
            "debug/build/x-0123/out/vendored/Cargo.toml",
            // The build-dir layout's OUT_DIR.
            "debug/build/x/0123abcd0123abcd/out/vendored/Cargo.toml",
            // A test suite's cargo home under CARGO_TARGET_TMPDIR.
            "tmp/cargo-home/.package-cache",
        ] {
            let t = target(td.path(), "generated");
            let m = t.join(marker);
            fs::create_dir_all(m.parent().unwrap()).unwrap();
            fs::write(&m, "").unwrap();
            reclaimed(&record(&t, &co, 4 * DAY), &j);
            j.empty();
        }
        assert!(reclaim(&record(Path::new("/"), &co, 4 * DAY), &j.lock().unwrap()).is_err());
        assert!(
            reclaim(
                &record(Path::new("relative/t"), &co, 4 * DAY),
                &j.lock().unwrap()
            )
            .is_err()
        );
        assert!(j.list().is_empty());
    }

    /// A reclaim counts what deleting the dir frees, not its files' apparent
    /// sizes: a file hard-linked twice inside it (cargo's uplifted outputs) once, one with a link
    /// outside it not at all, nor (on APFS) one whose blocks a clone outside it shares.
    #[test]
    fn reclaim_counts_bytes_freed_not_apparent() {
        const LEN: usize = 1 << 20;
        const LINKED: usize = 10_000;
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let outside = td.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        // Uplifted: `debug/app` and `debug/deps/app-<hash>` are one file.
        fs::write(t.join("debug/deps/app-0123abcd"), vec![1u8; LINKED]).unwrap();
        fs::hard_link(t.join("debug/deps/app-0123abcd"), t.join("debug/app")).unwrap();
        // Shared with a file outside the dir: deleting the dir frees none of it.
        fs::write(outside.join("shared"), vec![2u8; LEN]).unwrap();
        fs::hard_link(outside.join("shared"), t.join("debug/deps/libshared.rlib")).unwrap();
        #[cfg(target_os = "macos")]
        {
            let blob = outside.join("blob");
            fs::write(&blob, vec![3u8; LEN]).unwrap();
            let restored = t.join("debug/deps/librestored.rlib");
            crate::fsutil::clone_file_raw(&blob, &restored).unwrap();
            for p in [&blob, &restored] {
                fs::File::open(p).unwrap().sync_all().unwrap();
            }
        }
        let bytes = reclaimed(&record(&t, &co, 4 * DAY), &j);
        // The rest (the helper's small files) is a few blocks at most.
        assert!(
            (LINKED as u64..LINKED as u64 + (64 << 10)).contains(&bytes),
            "counted {bytes} bytes"
        );
        j.empty();
    }

    /// A cargo stand-in: `bash` with argv[0] `cargo`, run with cwd `cwd`, `args` after a script
    /// that sleeps a minute, and `env` added. It stays a shell process (two commands:
    /// no exec), so its argv and environment are what the janitor reads.
    fn fake_cargo(
        td: &Path,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &Path)],
    ) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        // `bash` itself, called `cargo` (argv[0]): copies of system binaries are killed at
        // launch on recent macOS.
        let _ = td;
        let mut c = std::process::Command::new("/bin/bash");
        c.arg0("cargo")
            .args(["-c", "sleep 60; true", "cargo"])
            .args(args)
            .current_dir(cwd);
        for (k, v) in env {
            c.env(k, v);
        }
        c.spawn().unwrap()
    }

    /// Between the test binaries of `cargo test --manifest-path`, or before
    /// `cargo run` execs its program, the only live process is cargo, its exe and cwd outside.
    /// Its `--manifest-path` (in a checkout of the dir), `--target-dir`, a workspace whose
    /// `target` is the dir, or `CARGO_TARGET_DIR` (where the environment can be read) keeps
    /// the dir.
    #[test]
    fn reclaim_refuses_dir_an_outside_cargo_uses() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(co.join("crates/a")).unwrap();
        let elsewhere = td.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let t = target(td.path(), "t");
        let r = record(&t, &co, 4 * DAY);
        let manifest = co.join("crates/a/Cargo.toml");
        let target_dir = format!("--target-dir={}", t.display());
        let [as_target, as_build] =
            ["target", "build"].map(|k| format!("build.{k}-dir=\"{}\"", t.display()));
        let joined = format!("--config={as_build}");
        let cases: [&[&str]; 6] = [
            &["test", "--manifest-path", manifest.to_str().unwrap()],
            &["run", "--manifest-path", "../co/Cargo.toml"],
            &["test", target_dir.as_str()],
            &["test", "--config", as_target.as_str()],
            &["test", "--config", as_build.as_str()],
            &["test", joined.as_str()],
        ];
        for args in cases {
            let mut child = fake_cargo(td.path(), &elsewhere, args, &[]);
            refused(&r, &j);
            let _ = child.kill();
            let _ = child.wait();
        }
        // A workspace whose `target` is the dir, cwd in a member, the workspace no recorded
        // checkout.
        let ws = td.path().join("ws");
        let t2 = target(&ws, "target");
        fs::create_dir_all(ws.join("member")).unwrap();
        let r2 = record(&t2, &co, 4 * DAY);
        let mut child = fake_cargo(td.path(), &ws.join("member"), &["test"], &[]);
        refused(&r2, &j);
        let _ = child.kill();
        let _ = child.wait();
        // CARGO_TARGET_DIR, from a workspace that is no checkout of the dir: seen only where
        // the environment can be read (Linux; macOS hides other processes' environments, and
        // the rules above are what keep a dir there).
        let w2 = td.path().join("w2");
        fs::create_dir_all(&w2).unwrap();
        let mut child = fake_cargo(
            td.path(),
            &w2,
            &["nextest", "run"],
            &[("CARGO_TARGET_DIR", &t)],
        );
        let w2_real = w2.canonicalize().unwrap();
        let env_seen = processes().unwrap().iter().any(|p| {
            p.cwd.as_deref() == Some(w2_real.as_path())
                && p.args.as_ref().is_some_and(|(_, env)| !env.is_empty())
        });
        if env_seen {
            refused(&r, &j);
        }
        let _ = child.kill();
        let _ = child.wait();
        // A cargo for another checkout and target dir: no claim on this one.
        let other = td.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let other_manifest = other.join("Cargo.toml");
        let mut child = fake_cargo(
            td.path(),
            &elsewhere,
            &["test", "--manifest-path", other_manifest.to_str().unwrap()],
            &[],
        );
        reclaimed(&r, &j);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// A `[[store]]` root a reload added is protected like the start-up ones:
    /// an idle target dir holding it is not reclaimed (and is reclaimed once the reload drops
    /// it again).
    #[cfg(feature = "test-hooks")]
    #[test]
    fn store_root_added_by_reload_is_protected() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        let co = td.path().join("co");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let store = t.join("mmrc-store");
        fs::create_dir_all(&store).unwrap();
        built_at(&t, SystemTime::now() - 4 * DAY);
        let file = state.join(TARGETS_FILE);
        let saved = SavedTargets {
            clean: true,
            records: vec![record(&t, &co, 4 * DAY)],
        };
        fs::write(
            &file,
            postcard::to_extend(&saved, vec![TARGETS_FORMAT]).unwrap(),
        )
        .unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let opts = Options::for_paths(&paths);
        opts.hooks.set_free_bytes(Arc::new(|_| Some(0)));
        let janitor = Arc::new(Janitor::new(
            &state,
            &opts,
            true,
            Arc::new(Targets::open(&file)),
            Arc::default(),
        ));
        let with_store = crate::config::Config {
            store: vec![crate::config::StoreOverride {
                mount: td.path().to_path_buf(),
                root: store.clone(),
            }],
            ..crate::config::Config::default()
        };
        janitor.set_config(&with_store);
        janitor.run_now();
        assert!(
            store.is_dir(),
            "reclaimed the target dir holding a live store"
        );
        janitor.set_config(&crate::config::Config::default());
        janitor.run_now();
        assert!(
            !t.exists(),
            "the store's removal from the config was not followed"
        );
    }

    /// Once its daemon drains, the janitor does no work (the next daemon on the
    /// state dir does).
    #[cfg(feature = "test-hooks")]
    #[test]
    fn stopped_janitor_does_nothing() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        let co = td.path().join("co");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        built_at(&t, SystemTime::now() - 4 * DAY);
        let file = state.join(TARGETS_FILE);
        let saved = SavedTargets {
            clean: true,
            records: vec![record(&t, &co, 4 * DAY)],
        };
        fs::write(
            &file,
            postcard::to_extend(&saved, vec![TARGETS_FORMAT]).unwrap(),
        )
        .unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let opts = Options::for_paths(&paths);
        opts.hooks.set_free_bytes(Arc::new(|_| Some(0)));
        let janitor = || {
            Arc::new(Janitor::new(
                &state,
                &opts,
                true,
                Arc::new(Targets::open(&file)),
                Arc::default(),
            ))
        };
        let stopped = janitor();
        stopped.stop();
        stopped.run_now();
        assert!(
            t.join("debug/deps/libx.rlib").is_file(),
            "a stopped janitor reclaimed"
        );
        let running = janitor();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        running.set_maintenance(Arc::new(move |what| lock(&seen).push(what)));
        running.run_now();
        assert!(!t.exists(), "a running janitor did not reclaim");
        // One maintenance event (for `mmrc status`), naming the dir and why.
        assert_eq!(
            *lock(&events),
            [format!("reclaimed target dir {} (idle)", t.display())]
        );
    }

    /// A folder a pass found within its budget is measured again only once something may have
    /// changed it: a request, the stores' bytes, the drive's free space, or time. One over its
    /// budget is measured again each time.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn an_idle_folder_within_its_budget_is_not_measured_again() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let storage = crate::storage::owned_in(td.path());
        crate::storage::make_owned(&storage).unwrap();
        crate::storage::mark_ready(&storage).unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let (free, stored) = (
            Arc::new(AtomicU64::new(1 << 40)),
            Arc::new(AtomicU64::new(5)),
        );
        let janitor = |budget: u64| {
            let mut opts = Options::for_paths(&paths);
            opts.storage = Some(storage.clone());
            opts.storage_budget = Some(budget);
            let f = free.clone();
            opts.hooks
                .set_free_bytes(Arc::new(move |_| Some(f.load(Ordering::Relaxed))));
            let targets = Arc::new(Targets::open(&state.join(TARGETS_FILE)));
            let j = Janitor::new(&state, &opts, true, targets, Arc::default());
            let s = stored.clone();
            let set = j.store_budget.set(StoreBudget {
                indexed: Box::new(|| true),
                stored: Box::new(move || s.load(Ordering::Relaxed)),
                usage: Box::new(|| FolderStores {
                    bytes: 5,
                    ..FolderStores::default()
                }),
                limit: Box::new(|_| ()),
            });
            assert!(set.is_ok());
            j
        };
        let j = janitor(1 << 30);
        assert!(!j.within_budget_still(), "never measured");
        j.budget_pass();
        assert!(j.within_budget_still());
        let changes: [fn(&Janitor, &AtomicU64, &AtomicU64); 4] = [
            |j, _, _| {
                j.stats.requests.fetch_add(1, Ordering::Relaxed);
            },
            |_, stored, _| {
                stored.fetch_add(1, Ordering::Relaxed);
            },
            |_, _, free| {
                free.fetch_sub(FREE_DRIFT, Ordering::Relaxed);
            },
            |_, _, free| {
                free.fetch_add(FREE_DRIFT, Ordering::Relaxed);
            },
        ];
        for change in changes {
            change(&j, &stored, &free);
            assert!(!j.within_budget_still(), "a change went unseen");
            j.budget_pass();
            assert!(j.within_budget_still());
        }
        free.fetch_sub(FREE_DRIFT / 2, Ordering::Relaxed);
        assert!(j.within_budget_still(), "a small drift");
        let now = j.look().unwrap();
        let later = Look {
            at: now.at + budget::REWALK_EVERY,
            ..now
        };
        assert!(!later.same(&now), "long ago");
        assert!(!Look { free: None, ..now }.same(&now), "free space unknown");
        let over = janitor(1);
        over.budget_pass();
        assert!(!over.within_budget_still(), "over its budget");
    }

    /// The sweep times kept are those of recorded target dirs, plus the state dir's
    /// `stamps` (swept too), whose time is always kept.
    #[test]
    fn sweep_times_forgotten_with_their_record() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let (a, b) = (target(td.path(), "a"), target(td.path(), "b"));
        let targets = Arc::new(Targets::open(&state.join(TARGETS_FILE)));
        targets.seen(&a, None);
        targets.seen(&b, None);
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let janitor = Janitor::new(
            &state,
            &Options::for_paths(&paths),
            true,
            targets.clone(),
            Arc::default(),
        );
        let stamps = state.join("stamps");
        let swept = |j: &Janitor| -> HashSet<PathBuf> { lock(&j.swept).keys().cloned().collect() };
        janitor.sweep_pass();
        assert_eq!(
            swept(&janitor),
            HashSet::from([a.clone(), b.clone(), stamps.clone()])
        );
        targets.forget(&b);
        janitor.sweep_pass();
        assert_eq!(swept(&janitor), HashSet::from([a, stamps]));
    }

    /// A prune changes a workspace's dirs; until cargo builds there again, the workspace is
    /// dated by its build before the prune, and after that by the new build.
    #[test]
    fn a_prune_leaves_a_workspace_dated_by_its_build() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let targets = Arc::new(Targets::open(&state.join(TARGETS_FILE)));
        let janitor = Janitor::new(
            &state,
            &Options::for_paths(&paths),
            true,
            targets,
            Arc::default(),
        );
        let ws = td.path().join("build/aa/0123");
        let month = Duration::from_secs(30 * 86_400);
        let built = SystemTime::now() - month;
        assert_eq!(janitor.built(&ws, Some(built)), Some(built));
        janitor.touch(ws.clone(), Some(built));
        // Its dirs as the prune left them.
        let now = SystemTime::now();
        assert_eq!(janitor.built(&ws, Some(now)), Some(built));
        // Built again later.
        let later = now + budget::SETTLE + Duration::from_secs(5);
        assert_eq!(janitor.built(&ws, Some(later)), Some(later));
    }

    /// The prune record outlasts a restart: the next daemon's janitor still dates a pruned
    /// workspace by its build, not by the prune's moves. A corrupt record is ignored.
    #[test]
    fn the_prune_record_outlasts_a_restart() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let open = || {
            Janitor::new(
                &state,
                &Options::for_paths(&paths),
                true,
                Arc::new(Targets::open(&state.join(TARGETS_FILE))),
                Arc::default(),
            )
        };
        let ws = td.path().join("build/aa/0123");
        let built = SystemTime::now() - Duration::from_secs(30 * 86_400);
        let first = open();
        first.touch(ws.clone(), Some(built));
        first.save_records();
        drop(first);
        let now = SystemTime::now();
        let next = open();
        let got = next.built(&ws, Some(now)).unwrap();
        let off = got.duration_since(built).unwrap_or_else(|e| e.duration());
        assert!(off < Duration::from_millis(1), "{got:?} vs {built:?}");
        std::fs::write(state.join(PRUNED_FILE), b"not a record").unwrap();
        assert_eq!(open().built(&ws, Some(now)), Some(now));
    }

    /// Date `d` and every dir in it to `t`, as if cargo last built there then.
    fn built_at(d: &Path, t: SystemTime) {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.file_type().unwrap().is_dir() {
                built_at(&e.path(), t);
            }
        }
        if let Ok(f) = fs::File::open(d) {
            f.set_modified(t).unwrap();
        }
    }

    /// A target dir whose record is old but that was built since without mmrc is not idle;
    /// what the janitor's own prune changed in it is no build.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_build_mmrc_did_not_serve_counts_as_use() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let ts: Vec<PathBuf> = (["built", "pruned", "idle"].iter())
            .map(|n| target(td.path(), n))
            .collect();
        let records = ts.iter().map(|t| record(t, &co, 40 * DAY)).collect();
        let j = janitor_with(td.path(), records, |_| Some(1 << 40));
        let now = SystemTime::now();
        built_at(&ts[0], now);
        built_at(&ts[1], now);
        j.touch(ts[1].clone(), Some(now - 40 * DAY));
        j.tidy_pass();
        let left: Vec<bool> = ts.iter().map(|t| t.exists()).collect();
        assert_eq!(left, [true, false, false]);
    }

    /// On a drive with nothing free a target dir goes after an hour, one whose worktree is gone
    /// after ten minutes; what was built in just now stays.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn on_a_full_drive_dirs_go_after_an_hour() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let minute = Duration::from_secs(60);
        let (mut dirs, mut records) = (Vec::new(), Vec::new());
        for (name, removed, ago, goes) in [
            ("gone", true, 20 * minute, true),
            ("gone-just-now", true, minute, false),
            ("idle", false, 90 * minute, true),
            ("used", false, 30 * minute, false),
        ] {
            let d = target(td.path(), name);
            let mut r = record(&d, &co, ago);
            if removed {
                r.checkouts[0].path = td.path().join("removed");
            }
            records.push(r);
            dirs.push((d, goes));
        }
        let j = janitor_with(td.path(), records, |_| Some(0));
        j.reclaim_pass(false);
        for (d, goes) in dirs {
            assert_eq!(!d.exists(), goes, "{}", d.display());
        }
    }

    /// A budget pass ends at once when a drive needs space now, so that what frees whole dirs
    /// does not wait for it; the next pass does what it left.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_pass_makes_way_for_an_urgent_reclaim() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let mut r = record(&t, &co, DAY / 2);
        r.checkouts[0].path = td.path().join("removed");
        let mut j = janitor_with(td.path(), vec![r], |_| Some(1 << 50));
        Arc::get_mut(&mut j).unwrap().storage_budget = Some(1000);
        j.pressed.store(true, Ordering::Relaxed);
        j.budget_pass();
        assert!(t.is_dir());
        assert!(!j.within_budget_still(), "taken for done");
        j.pressed.store(false, Ordering::Relaxed);
        j.budget_pass();
        assert!(!t.exists());
        assert!(j.within_budget_still());
    }

    /// The less of a drive is free, the less idle the dirs that go; none go from one with room.
    #[test]
    fn a_fuller_drive_is_cleaned_harder() {
        const GB: u64 = 1_000_000_000;
        let td = tempfile::tempdir().unwrap();
        let j = bare_janitor(td.path());
        // Minutes idle with the worktree gone, and else; until so much is free.
        let steps = |free: u64| -> Vec<(u64, u64, u64)> {
            (j.pressure_steps(Some(1000 * GB), free, DAY).iter())
                .filter(|s| free < s.until)
                .map(|s| (s.gone.as_secs() / 60, s.idle.as_secs() / 60, s.until / GB))
                .collect()
        };
        assert!(steps(500 * GB).is_empty() && steps(110 * GB).is_empty());
        assert_eq!(steps(90 * GB), [(10, 1440, 150)]);
        let hard = steps(40 * GB);
        assert_eq!(hard[2..], [(10, 60, 100), (10, 10, 100)]);
    }

    /// A volume mounted under another device number (after a restart) is the same volume: the
    /// record follows, so a worktree removed later is still seen to be gone.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn recorded_devices_follow_the_volume() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let mut r = record(&t, &co, 2 * DAY);
        r.dev = r.dev.map(|d| d.wrapping_add(1));
        r.checkouts[0].dev = r.dev;
        let j = janitor_with(td.path(), vec![r], |_| Some(1 << 40));
        j.present();
        fs::remove_dir(&co).unwrap();
        let r = &j.targets.list()[0];
        assert_eq!(r.dev, crate::sys::fs::device(&t).ok());
        assert_eq!(
            judge(r, SystemTime::now(), DAY),
            Verdict::Reclaim("worktree gone")
        );
    }

    /// A panic in a pass ends that worker only: the next pass runs.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_panic_does_not_stop_the_janitor() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let j = janitor_with(td.path(), vec![record(&t, &co, DAY / 2)], |_| Some(0));
        let ran = Arc::new(AtomicU64::new(0));
        let r = ran.clone();
        j.set_pressure(Arc::new(move || {
            if r.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("a pass that panics (expected by this test)");
            }
        }));
        for n in 1..=2 {
            let deadline = Instant::now() + Duration::from_secs(20);
            j.tidy();
            while ran.load(Ordering::SeqCst) < n || (n == 1 && lock(&j.queue).running) {
                assert!(Instant::now() < deadline, "pass {n} never ran");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// The state dir's logs are capped with tidying turned off as well.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn logs_are_capped_with_tidying_off() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor_with(td.path(), vec![], |_| Some(1 << 40));
        lock(&j.tidy).on = false;
        let log = td.path().join("state/janitor.jsonl");
        fs::File::create(&log)
            .unwrap()
            .set_len(LOG_CAP + 1)
            .unwrap();
        j.tidy_pass();
        assert!(!log.exists());
        assert!(td.path().join("state/janitor.jsonl.1").exists());
    }

    /// A dir due to go that is kept for what it holds is reported, once.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_kept_dir_is_reported_once() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        crate::sys::fs::symlink(&co, t.join("debug/link")).unwrap();
        let j = janitor_with(td.path(), vec![record(&t, &co, 40 * DAY)], |_| {
            Some(1 << 40)
        });
        let said = Arc::new(Mutex::new(Vec::new()));
        let s = said.clone();
        j.set_maintenance(Arc::new(move |w| lock(&s).push(w)));
        j.tidy_pass();
        j.tidy_pass();
        let said = lock(&said).clone();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("a link to a directory"), "{said:?}");
        assert!(t.exists());
    }

    /// A janitor on state dir `<td>/state` whose records are `records`, with volumes reporting
    /// what `free` says.
    #[cfg(feature = "test-hooks")]
    fn janitor_with(
        td: &Path,
        records: Vec<TargetRecord>,
        free: impl Fn(&Path) -> Option<u64> + Send + Sync + 'static,
    ) -> Arc<Janitor> {
        let state = td.join("state");
        fs::create_dir_all(&state).unwrap();
        for r in &records {
            built_at(&r.dir, r.last_used);
        }
        let file = state.join(TARGETS_FILE);
        let saved = SavedTargets {
            clean: true,
            records,
        };
        fs::write(
            &file,
            postcard::to_extend(&saved, vec![TARGETS_FORMAT]).unwrap(),
        )
        .unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let opts = Options::for_paths(&paths);
        opts.hooks.set_free_bytes(Arc::new(free));
        Arc::new(Janitor::new(
            &state,
            &opts,
            true,
            Arc::new(Targets::open(&file)),
            Arc::default(),
        ))
    }

    /// While the storage's drive hangs, a pass leaves the target dirs on it alone, their records
    /// kept, and still reclaims those elsewhere.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_hanging_drive_does_not_stop_the_other_drives_passes() {
        use crate::daemon::drive::DriveWatch;
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let drive = td.path().join("drive");
        fs::create_dir_all(&drive).unwrap();
        let (there, here) = (target(&drive, "t"), target(td.path(), "t"));
        let records = vec![record(&there, &co, 5 * DAY), record(&here, &co, 5 * DAY)];
        let j = janitor_with(td.path(), records, |_| Some(0));
        let (answer, asked) = std::sync::mpsc::channel::<()>();
        let asked = Mutex::new(asked);
        let hooks = Hooks::default();
        hooks.on(
            crate::daemon::hooks::HookPoint::DriveAsked,
            Arc::new(move || {
                let _ = lock(&asked).recv();
            }),
        );
        let w = DriveWatch::new(drive.clone(), Duration::from_millis(100), hooks);
        w.start();
        j.set_drive(w);
        assert_eq!(j.present().1, std::slice::from_ref(&there));
        j.reclaim_pass(false);
        assert!(there.is_dir(), "touched on a drive that hangs");
        assert!(!here.exists(), "not reclaimed on another drive");
        drop(answer);
        let began = Instant::now();
        while there.exists() {
            assert!(began.elapsed() < Duration::from_secs(20), "never reclaimed");
            std::thread::sleep(Duration::from_millis(10));
            j.reclaim_pass(false);
        }
    }

    /// A drive besides the storage's that hangs holds up no other's work: what is on it, trash
    /// included, waits, and so does a dir whose checkout is on it.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_second_drive_that_hangs_does_not_stop_the_janitor() {
        use crate::daemon::drive::DriveWatch;
        let td = tempfile::tempdir().unwrap();
        let drive = td.path().join("drive");
        let (co, co_there) = (td.path().join("co"), drive.join("co"));
        fs::create_dir_all(&co).unwrap();
        fs::create_dir_all(&co_there).unwrap();
        let (there, here, built_there) = (
            target(&drive, "t"),
            target(td.path(), "t"),
            target(td.path(), "u"),
        );
        let records = vec![
            record(&there, &co, 5 * DAY),
            record(&here, &co, 5 * DAY),
            record(&built_there, &co_there, 5 * DAY),
        ];
        let j = janitor_with(td.path(), records, |_| Some(0));
        let trash = drive.join("old.mmrc-trash-1");
        fs::create_dir(&trash).unwrap();
        j.trash.add(&trash).unwrap();
        j.trash.ready(&trash).unwrap();
        let (answer, asked) = std::sync::mpsc::channel::<()>();
        let asked = Mutex::new(asked);
        let hooks = Hooks::default();
        hooks.on(
            crate::daemon::hooks::HookPoint::DriveAsked,
            Arc::new(move || {
                let _ = lock(&asked).recv();
            }),
        );
        let w = DriveWatch::new(drive.clone(), Duration::from_millis(100), hooks);
        w.start();
        j.drives.watch(w);
        j.reclaim_pass(false);
        assert!(!here.exists(), "not reclaimed on another drive");
        assert!(there.is_dir() && built_there.is_dir() && trash.is_dir());
        assert_eq!(j.trash.list(), std::slice::from_ref(&trash), "forgotten");
        drop(answer);
        let began = Instant::now();
        while there.exists() || built_there.exists() || trash.exists() {
            assert!(began.elapsed() < Duration::from_secs(20), "never reclaimed");
            std::thread::sleep(Duration::from_millis(10));
            j.reclaim_pass(false);
        }
    }

    /// Under pressure, each reclaimed dir is deleted at once and free space read
    /// again; the pass goes on while the volume is still short (deleting a dir whose files
    /// share their blocks with the store frees nothing), and stops once it is not.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn reclaim_pass_measures_what_it_freed() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let want = janitor_free(
            crate::daemon::server::JANITOR_FREE,
            store::volume_bytes(td.path()),
        );
        // Nothing freed: both idle dirs go.
        let (a, b) = (target(td.path(), "a"), target(td.path(), "b"));
        let records = vec![record(&a, &co, 5 * DAY), record(&b, &co, 4 * DAY)];
        let j = janitor_with(td.path(), records, move |_| Some(want - 1));
        j.reclaim_pass(false);
        assert!(!a.exists() && !b.exists(), "stopped while still short");
        assert!(j.trash.list().is_empty(), "the trash waits");
        // Deleting the first frees enough: the second stays.
        let (c, d) = (target(td.path(), "c"), target(td.path(), "d"));
        let records = vec![record(&c, &co, 5 * DAY), record(&d, &co, 4 * DAY)];
        let gone = c.clone();
        let half = store::volume_bytes(td.path()).unwrap() / 2;
        let j = janitor_with(td.path(), records, move |_| {
            Some(if gone.exists() { want - 1 } else { half })
        });
        j.reclaim_pass(false);
        assert!(!c.exists(), "the oldest idle dir kept");
        assert!(
            d.join("debug/deps/libx.rlib").is_file(),
            "reclaimed with room enough"
        );
    }

    /// A background pass leaves alone a dir it refused lately (for what it holds,
    /// or in use) rather than walking it again every few seconds under steady pressure;
    /// `mmrc clean` (`run_now`) tries it again at once.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn refused_dirs_left_alone_by_background_passes() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let (proj, busy) = (target(td.path(), "proj"), target(td.path(), "busy"));
        fs::write(proj.join("Cargo.toml"), "").unwrap();
        let held = hold(&busy.join("debug/.cargo-lock"));
        let records = vec![record(&proj, &co, 5 * DAY), record(&busy, &co, 4 * DAY)];
        let j = janitor_with(td.path(), records, |_| Some(0));
        j.reclaim_pass(false);
        assert!(proj.is_dir() && busy.is_dir());
        // Both could go now, but a background pass doesn't look again so soon.
        fs::remove_file(proj.join("Cargo.toml")).unwrap();
        drop(held);
        j.reclaim_pass(false);
        assert!(
            proj.join("debug/deps/libx.rlib").is_file(),
            "a refused dir walked again at once"
        );
        assert!(
            busy.join("debug/deps/libx.rlib").is_file(),
            "a busy dir walked again at once"
        );
        j.run_now();
        assert!(!proj.exists() && !busy.exists(), "mmrc clean left them");
    }

    /// What every pass asks before it looks into a dir: whether it was refused lately, and not
    /// used since. A drive's error is no refusal.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_refused_dir_is_left_alone_until_used_or_long_after() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let j = janitor_with(td.path(), Vec::new(), |_| Some(u64::MAX));
        let t = record(&target(td.path(), "t"), &co, 50 * DAY);
        assert!(!j.left_alone(&t));
        j.not_reclaimed(&t, &io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(!j.left_alone(&t));
        j.not_reclaimed(&t, &io::Error::from(io::ErrorKind::InvalidInput));
        assert!(j.left_alone(&t));
        assert!(!j.left_alone(&record(&t.dir, &co, DAY)), "used since");
        j.leave_alone(&t, Duration::ZERO);
        assert!(!j.left_alone(&t), "long enough ago");

        // One that is gone (a pool's slot, a drive taken off) is reported to nobody.
        let said = Arc::new(Mutex::new(Vec::new()));
        let seen = said.clone();
        j.set_maintenance(Arc::new(move |w| lock(&seen).push(w)));
        let gone = record(&td.path().join("a/gone"), &co, 50 * DAY);
        let e = reclaim(&gone, &journal(td.path()).lock().unwrap()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        j.not_reclaimed(&gone, &e);
        assert!(j.left_alone(&gone));
        assert!(lock(&said).is_empty(), "{:?}", lock(&said));
    }

    /// A dir once found built lately is not walked again to tell that it stays; one that would
    /// go is.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_dir_found_built_lately_is_not_walked_again() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let old = record(&t, &co, 9 * DAY);
        let j = janitor_with(td.path(), vec![old.clone()], |_| Some(u64::MAX));
        let now = SystemTime::now();
        built_at(&t, now - DAY);
        assert_eq!(j.judge(&old, now, 3 * DAY), Verdict::Keep);
        built_at(&t, now - 9 * DAY);
        assert_eq!(j.judge(&old, now, 3 * DAY), Verdict::Keep, "walked again");
        assert_ne!(j.judge(&old, now + 5 * DAY, 3 * DAY), Verdict::Keep);
        built_at(&t, now + 4 * DAY);
        assert_eq!(j.judge(&old, now + 5 * DAY, 3 * DAY), Verdict::Keep);
    }

    /// The timer starts no budget pass soon after a long one; a change of the config does.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_timer_lets_a_drive_rest_after_a_long_pass() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor_with(td.path(), Vec::new(), |_| Some(u64::MAX));
        // No worker: what is asked for stays in the queue.
        lock(&j.queue).running = true;
        let asked = || std::mem::take(&mut lock(&j.queue).pending).budget;
        j.budget();
        assert!(asked());
        *lock(&j.rests_until) = Some(Instant::now() + Duration::from_secs(600));
        j.budget();
        assert!(!asked());
        *lock(&j.rests_until) = Some(Instant::now());
        j.budget();
        assert!(asked());
        let minute = Duration::from_secs(60);
        assert_eq!(pass_rest(minute, true), minute);
        assert_eq!(pass_rest(minute, false), minute * PASS_REST);
        assert_eq!(pass_rest(minute * 60, true), PASS_REST_MOST);
    }

    /// At start, trash of a recorded dir that no journal names goes, under the
    /// reclaim's checks; a held lock in it keeps it, and journaled trash is the journal's.
    #[test]
    fn unjournaled_trash_swept_at_start() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        let co = td.path().join("co");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let targets = Arc::new(Targets::open(&state.join(TARGETS_FILE)));
        targets.seen(&t, Some(&co));
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let janitor = Janitor::new(
            &state,
            &Options::for_paths(&paths),
            true,
            targets,
            Arc::default(),
        );
        let orphan = target(td.path(), "t.mmrc-trash-7");
        let busy = target(td.path(), "t.mmrc-trash-8");
        let journaled = target(td.path(), "t.mmrc-trash-9");
        janitor.trash.add(&journaled).unwrap();
        let held = hold(&busy.join("debug/.cargo-lock"));
        janitor.orphans_pass();
        assert!(!orphan.exists(), "unjournaled trash kept");
        assert!(
            busy.join("debug/deps/libx.rlib").is_file(),
            "locked trash deleted"
        );
        assert!(journaled.is_dir(), "journaled trash taken from the journal");
        assert!(
            t.join("debug/deps/libx.rlib").is_file(),
            "the target dir touched"
        );
        drop(held);
    }

    /// A dir found in use once it was moved goes back, though its locks are held by then.
    #[test]
    fn a_moved_dir_goes_back_with_its_locks_held() {
        let td = tempfile::tempdir().unwrap();
        let t = target(td.path(), "t.mmrc-trash-7");
        let found = scan(&t).unwrap().unwrap();
        assert!(!found.locks.is_empty());
        let mut held = Held::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !held.take(&found.locks).unwrap() {
            assert!(Instant::now() < deadline, "never locked");
            std::thread::sleep(Duration::from_millis(50));
        }
        let dir = td.path().join("t");
        move_back(&t, &dir, held).unwrap();
        assert!(dir.join("debug/deps/libx.rlib").is_file());
        assert!(!t.exists());
    }

    /// Two daemons share a state dir while one drains; their journal edits lose
    /// nothing, and a ready entry never turns pending again.
    #[test]
    fn trash_journal_two_writers_lose_nothing() {
        let td = tempfile::tempdir().unwrap();
        const EACH: usize = 60;
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|who| {
                let dir = td.path().to_path_buf();
                std::thread::spawn(move || {
                    // Each daemon has its journal (and in-process lock) of its own.
                    let j = journal(&dir);
                    for i in 0..EACH {
                        let p = dir.join(format!("{who}{i}.mmrc-trash-{i}"));
                        j.add(&p).unwrap();
                        j.ready(&p).unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let j = journal(td.path());
        assert_eq!(j.list().len(), 2 * EACH, "entries lost: {:?}", j.list());
        let text = fs::read_to_string(td.path().join("trash")).unwrap();
        let pending: Vec<&str> = text.lines().filter(|l| l.starts_with('P')).collect();
        assert!(
            pending.is_empty(),
            "ready entries turned pending: {pending:?}"
        );
    }

    /// A journal that can't be read for a while is not written over: it keeps what it lists.
    #[test]
    fn an_unreadable_journal_is_not_written_over() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let trash = td.path().join("t.mmrc-trash-7");
        fs::create_dir(&trash).unwrap();
        j.add(&trash).unwrap();
        j.ready(&trash).unwrap();
        let file = td.path().join("trash");
        crate::sys::fs::set_mode(&file, 0o000).unwrap();
        if fs::read(&file).is_ok() {
            // Running as root: permissions don't stop a read.
            return;
        }
        assert!(j.add(&td.path().join("u.mmrc-trash-8")).is_err());
        assert_eq!(j.empty(), 0);
        crate::sys::fs::set_mode(&file, 0o600).unwrap();
        assert_eq!(j.list(), std::slice::from_ref(&trash));
        assert_eq!(j.empty(), 1);
        assert!(!trash.exists());
    }

    /// Trash journaled by a daemon that exited mid-delete is deleted by the next one; the
    /// journal never leads to deleting anything but a trash dir.
    #[test]
    fn trash_journal_survives_restart_and_deletes_only_trash() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        reclaimed(&record(&t, &co, 4 * DAY), &j);
        let not_trash = td.path().join("precious");
        fs::create_dir_all(&not_trash).unwrap();
        j.add(&not_trash).unwrap();
        // The next daemon's journal.
        let again = journal(td.path());
        assert_eq!(again.list().len(), 2);
        assert_eq!(again.empty(), 1);
        assert!(again.list().is_empty());
        assert!(
            not_trash.is_dir(),
            "deleted a journaled dir that is not trash"
        );
        // A reclaim cut short (journaled pending, renamed, never marked ready): put back.
        let t2 = target(td.path(), "t2");
        let moved = trash_name(&t2);
        again.add(&moved).unwrap();
        fs::rename(&t2, &moved).unwrap();
        assert_eq!(journal(td.path()).empty(), 0);
        assert!(t2.join("debug/deps/libx.rlib").is_file(), "not put back");
        assert!(again.list().is_empty());
        assert!(
            fs::read_dir(td.path())
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().contains(".mmrc-trash-"))
        );
    }

    /// Ready trash holding a dir without write permission (a read-only checkout
    /// a build script made, say) is made writable and deleted; trash that still can't be
    /// deleted stays journaled and is reported once (for `status` and `doctor`), not at every
    /// step.
    #[test]
    fn unwritable_trash_deleted_or_reported_once() {
        let td = tempfile::tempdir().unwrap();
        let j = journal(td.path());
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let ro = t.join("debug/build/x-0123/out/ro");
        fs::create_dir_all(ro.join("sub")).unwrap();
        fs::write(ro.join("sub/file"), "x").unwrap();
        for d in [ro.join("sub"), ro.clone()] {
            crate::sys::fs::set_mode(&d, 0o500).unwrap();
        }
        reclaimed(&record(&t, &co, 4 * DAY), &j);
        let trash = j.list();
        assert_eq!(trash.len(), 1);
        assert_eq!(j.empty(), 1, "unwritable trash not deleted");
        assert!(!trash[0].exists());
        assert!(j.list().is_empty());
        assert!(j.take_stuck().is_empty());
        // Its parent can't be written: it can't go.
        let parent = td.path().join("locked");
        let t = target(&parent, "t");
        reclaimed(&record(&t, &co, 4 * DAY), &j);
        let trash = j.list();
        // Writable again however the test ends, so the temp dir goes.
        struct Unlock(PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = crate::sys::fs::set_mode(&self.0, 0o700);
            }
        }
        let _unlock = Unlock(parent.clone());
        crate::sys::fs::set_mode(&parent, 0o500).unwrap();
        for _ in 0..3 {
            assert_eq!(j.empty(), 0);
        }
        assert_eq!(j.list(), trash, "dropped from the journal");
        let stuck = j.take_stuck();
        assert_eq!(stuck.len(), 1, "{stuck:?}");
        assert_eq!(stuck[0].0, trash[0]);
        j.empty();
        assert!(j.take_stuck().is_empty(), "reported twice");
        crate::sys::fs::set_mode(&parent, 0o700).unwrap();
        assert_eq!(j.empty(), 1);
        assert!(j.list().is_empty());
    }

    #[test]
    fn sweep_leftovers_dead_pids_only() {
        let td = tempfile::tempdir().unwrap();
        let t = target(td.path(), "t");
        let deps = t.join("debug/deps");
        let me = std::process::id();
        let two_hours = SystemTime::now() - Duration::from_secs(7200);
        let make = |p: PathBuf, when: SystemTime| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "x").unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(when)
                .unwrap();
            p
        };
        let live = make(deps.join(format!(".mmrc-{me}-1")), two_hours);
        let dead = make(deps.join(".mmrc-99999999-1"), two_hours);
        let dead_sibling = make(deps.join("libx.rlib.mmrc-99999999-2"), two_hours);
        let dead_restore = make(deps.join("libx.rmeta.mmrc-tmp-99999999-3"), two_hours);
        let dead_build = make(
            t.join("debug/build/x-0123/build_script_build.mmrc-99999999-5"),
            two_hours,
        );
        // The build-dir layout's out dirs, in a profile with a `deps/` and in one
        // without.
        let dead_unit_out = make(
            t.join("debug/build/y/0123abcd0123abcd/out/liby.rlib.mmrc-99999999-11"),
            two_hours,
        );
        let dead_new_profile = make(
            t.join("release/build/z/0123abcd0123abcd/out/z.d.mmrc-tmp-99999999-12"),
            two_hours,
        );
        let young = make(deps.join(".mmrc-99999999-4"), SystemTime::now());
        let other = make(deps.join("libx.mmrc-notapid-1"), two_hours);
        let dead_stamp = make(t.join(".mmrc-stamps/99999999-7"), two_hours);
        let live_stamp = make(t.join(format!(".mmrc-stamps/{me}-7")), two_hours);
        // Where mmrc never writes: not looked at.
        let in_incremental = make(t.join("debug/incremental/.mmrc-99999999-9"), two_hours);
        let deep = make(deps.join("sub/.mmrc-99999999-10"), two_hours);
        let not_a_unit = make(
            t.join("debug/build/y/nothex/out/.mmrc-99999999-13"),
            two_hours,
        );
        assert_eq!(sweep_leftovers(&t, Duration::from_secs(3600)).unwrap(), 7);
        for p in [
            &dead,
            &dead_sibling,
            &dead_restore,
            &dead_build,
            &dead_stamp,
            &dead_unit_out,
            &dead_new_profile,
        ] {
            assert!(!p.exists(), "{} kept", p.display());
        }
        for p in [
            &live,
            &young,
            &other,
            &live_stamp,
            &in_incremental,
            &deep,
            &not_a_unit,
        ] {
            assert!(p.exists(), "{} removed", p.display());
        }
        assert!(t.join("debug/deps/libx.rlib").is_file());
    }

    /// Compiles without a target dir take their stamps in `<dir>/stamps`; a
    /// dead daemon's are swept there too, a live one's kept.
    #[test]
    fn stamps_without_a_target_dir_swept() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let targets = Arc::new(Targets::open(&state.join(TARGETS_FILE)));
        let janitor = Janitor::new(
            &state,
            &Options::for_paths(&paths),
            true,
            targets,
            Arc::default(),
        );
        let old = SystemTime::now() - LEFTOVER_AGE - Duration::from_secs(60);
        let make = |name: String| {
            let p = state.join("stamps/.mmrc-stamps").join(name);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, "").unwrap();
            fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(old)
                .unwrap();
            p
        };
        let dead = make("99999999-7".into());
        let live = make(format!("{}-7", std::process::id()));
        janitor.sweep_pass();
        assert!(!dead.exists(), "a dead daemon's stamp kept");
        assert!(live.exists(), "a live daemon's stamp removed");
    }

    /// A dir's checkouts are a set; the file is written at most once a minute in all, and
    /// a file not saved at exit counts the records used shortly before it was written as used
    /// up to a minute after; the others keep their last use.
    #[test]
    fn targets_record_every_checkout_and_save_once_a_minute() {
        let td = tempfile::tempdir().unwrap();
        let file = td.path().join("targets");
        let ts = Targets::open(&file);
        assert!(ts.list().is_empty());
        let (t, co, co2) = (
            td.path().join("t"),
            td.path().join("co"),
            td.path().join("co2"),
        );
        fs::create_dir_all(&co).unwrap();
        ts.seen(&t, Some(&co));
        let saved = Targets::open(&file).list();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].checkouts.len(), 1);
        assert!(saved[0].checkouts[0].dev.is_some());
        // Within the minute: in memory only, whatever changes.
        fs::remove_file(&file).unwrap();
        ts.seen(&t, Some(&co2));
        ts.seen(&t, Some(&co));
        ts.seen(&t, None);
        ts.seen(&td.path().join("t2"), None);
        assert!(!file.exists(), "written twice within a minute");
        let mem = ts.list();
        assert_eq!(mem.len(), 2);
        let rec = mem.iter().find(|r| r.dir == t).unwrap();
        let paths: Vec<&PathBuf> = rec.checkouts.iter().map(|c| &c.path).collect();
        assert_eq!(paths, [&co, &co2]);
        // Saved at exit: exact; not at exit: every record used up to a minute after.
        ts.save_at_exit();
        let back = Targets::open(&file).list();
        assert_eq!(back.len(), 2);
        let r = back.iter().find(|r| r.dir == t).unwrap();
        assert_eq!(r.last_used, rec.last_used);
        let old = TargetRecord {
            dir: td.path().join("old"),
            dev: None,
            checkouts: Vec::new(),
            last_used: SystemTime::now() - 10 * DAY,
        };
        let lately = TargetRecord {
            dir: td.path().join("lately"),
            last_used: SystemTime::now() - Duration::from_secs(60),
            ..old.clone()
        };
        let unclean = SavedTargets {
            clean: false,
            records: vec![old.clone(), lately],
        };
        fs::write(
            &file,
            postcard::to_extend(&unclean, vec![TARGETS_FORMAT]).unwrap(),
        )
        .unwrap();
        let reread = Targets::open(&file).list();
        let used = |dir: &Path| reread.iter().find(|r| r.dir == dir).unwrap().last_used;
        assert!(
            SystemTime::now()
                .duration_since(used(&td.path().join("lately")))
                .unwrap_or_default()
                < Duration::from_secs(30),
            "an unclean file's lately used record keeps its old last use"
        );
        assert_eq!(used(&old.dir), old.last_used, "an idle record was bumped");
        ts.forget(&t);
        assert_eq!(ts.list().len(), 1);
        // Garbage in the file: no records.
        fs::write(&file, b"\xff\xff\xff").unwrap();
        assert!(Targets::open(&file).list().is_empty());
    }

    /// Once its daemon drains, another serves the state dir: the drained one's records are
    /// saved as it begins to drain, its saves after that (at exit too) never overwrite the
    /// next one's targets and units, and toolchain uses from both are kept.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn drained_daemon_never_overwrites_the_next_ones_records() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let opts = Options::for_paths(&paths);
        let janitor = || {
            Janitor::new(
                &state,
                &opts,
                true,
                Arc::new(Targets::open(&state.join(TARGETS_FILE))),
                Arc::default(),
            )
        };
        let unit = |name: &str| tidy::UnitId {
            profile_dir: Path::new("/t/debug").into(),
            name: name.to_string(),
            hash: "0123abcd0123abcd".to_string(),
        };
        let now = SystemTime::now();
        let old = janitor();
        old.targets.seen(Path::new("/t/old"), None);
        old.units.seen(unit("old"), "lib old", vec![], 1, now);
        {
            let mut u = lock(&old.toolchains.inner);
            u.last.insert("1.90.0".into(), now);
            u.dirty = true;
        }
        // The old daemon begins to drain; the next one starts and saves; the old one exits.
        old.stop();
        let new = janitor();
        new.targets.seen(Path::new("/t/new"), None);
        new.units.seen(unit("new"), "lib new", vec![], 2, now);
        {
            let mut u = lock(&new.toolchains.inner);
            u.last.insert("1.91.0".into(), now);
            u.dirty = true;
        }
        new.save_records();
        old.targets.seen(Path::new("/t/drain"), None);
        old.targets.save_at_exit();
        old.save_at_exit();
        let dirs: Vec<PathBuf> = Targets::open(&state.join(TARGETS_FILE))
            .list()
            .into_iter()
            .map(|r| r.dir)
            .collect();
        assert!(dirs.contains(&PathBuf::from("/t/new")), "{dirs:?}");
        assert!(dirs.contains(&PathBuf::from("/t/old")), "{dirs:?}");
        assert!(!dirs.contains(&PathBuf::from("/t/drain")), "{dirs:?}");
        let units = Units::open(&state.join(tidy::UNITS_FILE)).list();
        assert!(units.iter().any(|u| u.id.name == "new"), "{units:?}");
        assert!(units.iter().any(|u| u.id.name == "old"), "{units:?}");
        let uses = ToolchainUses::open(&state.join(TOOLCHAIN_USES)).last();
        assert!(
            uses.contains_key("1.90.0") && uses.contains_key("1.91.0"),
            "{uses:?}"
        );
    }

    /// A process of the user's whose argv can't be read: mostly one cargo has forked and not
    /// yet exec'd (`KERN_PROCARGS2` fails with EIO or EINVAL there), with its exe still cargo.
    fn unreadable_cargo(pid: crate::sys::Pid) -> Proc {
        Proc {
            pid,
            exe: Some(PathBuf::from("/opt/rust/bin/cargo")),
            cwd: Some(PathBuf::from("/elsewhere/registry/src/some-crate-1.0.0")),
            mine: true,
            args: None,
            open: Vec::new(),
        }
    }

    /// The flake on a busy machine: another user's-own cargo, unrelated, caught between fork
    /// and exec made every dir look in use. It is read once more a moment later and judged as
    /// what it is then; one that stays unreadable still keeps the dir.
    #[test]
    fn unreadable_cargo_is_read_again() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path().join("t").join("b");
        let ws = td.path().join("ws");
        let (dirs, outs) = ([d.clone()], [ws]);
        let reads = std::cell::Cell::new(0);
        let again = |then: Proc| {
            let reads = &reads;
            move |pid: crate::sys::Pid| {
                reads.set(reads.get() + 1);
                Proc {
                    pid,
                    ..then.clone()
                }
            }
        };
        let rustc = Proc {
            exe: Some(PathBuf::from("/opt/rust/bin/rustc")),
            args: Some((
                vec!["rustc".into(), "--crate-name".into(), "x".into()],
                vec![],
            )),
            ..unreadable_cargo(7)
        };
        // Exec'd into rustc meanwhile, or gone: not in use.
        assert!(!uses(&dirs, &outs, vec![unreadable_cargo(7)], again(rustc)));
        assert!(!uses(
            &dirs,
            &outs,
            vec![unreadable_cargo(7)],
            again(Proc::default())
        ));
        assert_eq!(reads.get(), 2);
        // Still unreadable, or now a cargo building into `d`: in use.
        assert!(uses(
            &dirs,
            &outs,
            vec![unreadable_cargo(7)],
            again(unreadable_cargo(7))
        ));
        let building = Proc {
            args: Some((
                vec!["cargo".into(), "--target-dir".into(), d.into()],
                vec![],
            )),
            ..unreadable_cargo(7)
        };
        assert!(uses(
            &dirs,
            &outs,
            vec![unreadable_cargo(7)],
            again(building)
        ));
        // Nothing to read again when every argv could be read.
        reads.set(0);
        let readable = Proc {
            args: Some((vec!["cargo".into(), "build".into()], vec![])),
            ..unreadable_cargo(8)
        };
        assert!(!uses(&dirs, &outs, vec![readable], again(Proc::default())));
        assert_eq!(reads.get(), 0);
    }

    /// The daemon's own process (`mmrc daemon`, cargo-like by name) builds nothing, so the
    /// `CARGO_TARGET_DIR` it inherited (a systemd user manager's environment, a shell's)
    /// claims nothing; another `mmrc` process with that environment still does. Where its
    /// executable is (a daemon run from a target dir) still counts.
    #[test]
    fn daemon_itself_claims_no_target_dir() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().join("target");
        let (dirs, outs) = ([t.clone()], [td.path().join("ws")]);
        let env = vec![std::ffi::OsString::from(format!(
            "CARGO_TARGET_DIR={}",
            t.display()
        ))];
        let me = |pid: u32| Proc {
            pid: pid as crate::sys::Pid,
            exe: Some(PathBuf::from("/opt/bin/mmrc")),
            cwd: Some(PathBuf::from("/")),
            mine: true,
            args: Some((vec!["mmrc".into(), "daemon".into()], env.clone())),
            open: Vec::new(),
        };
        let never = |_| panic!("nothing to read again");
        assert!(!uses(&dirs, &outs, vec![me(std::process::id())], never));
        assert!(uses(&dirs, &outs, vec![me(std::process::id() + 1)], never));
        let from_target = Proc {
            exe: Some(t.join("release/mmrc")),
            ..me(std::process::id())
        };
        assert!(uses(&dirs, &outs, vec![from_target], never));
    }

    /// Files of a target dir are in use while a cargo runs in a checkout it is built from, or
    /// builds into that dir; not by a shell there, `mmrc top`, `cargo watch`, or a cargo of
    /// another checkout.
    #[cfg(unix)]
    #[test]
    fn files_are_in_use_while_a_cargo_runs_that_may_start_them() {
        let dir = PathBuf::from("/mm-test/build/d");
        let co = PathBuf::from("/mm-test/co");
        let below = Below::new(
            &dir,
            &[dir.join("debug/deps/a-1")],
            std::slice::from_ref(&co),
        );
        let used = |exe: &str, cwd: &Path, argv: &[&str]| {
            let p = Proc {
                pid: 7,
                exe: Some(PathBuf::from(exe)),
                cwd: Some(cwd.to_path_buf()),
                mine: true,
                args: Some((argv.iter().map(Into::into).collect(), Vec::new())),
                open: Vec::new(),
            };
            let ask = Ask {
                again: &|_| panic!("nothing to read again"),
                builds: &|_| false,
                parent: &|_| None,
            };
            uses_any(&below.roots, &below.checkouts, false, vec![p], &ask)
        };
        let (cargo, mmrc) = ("/opt/rust/bin/cargo", "/opt/bin/mmrc");
        let (inside, other) = (co.join("crates/a"), PathBuf::from("/mm-test/other"));
        assert!(used(cargo, &inside, &["cargo", "test"]));
        // Its cargo does.
        assert!(!used(mmrc, &co, &["mmrc", "cargo", "test"]));
        let config = "build.build-dir=\"/mm-test/build/d\"";
        assert!(used(cargo, &other, &["cargo", "test", "--config", config]));
        assert!(!used(cargo, &other, &["cargo", "test"]));
        assert!(!used("/bin/zsh", &co, &["zsh"]));
        assert!(!used(mmrc, &co, &["mmrc", "top"]));
        assert!(!used(
            "/opt/bin/cargo-watch",
            &co,
            &["cargo-watch", "watch"]
        ));
    }

    /// A cargo with a build dir's lock file open starts no program: neither it, nor what it
    /// runs, nor the `mmrc cargo` and `cargo nextest` above it use files of a dir whose locks
    /// are held. One without (its tests run), one beside it, and one a test program started
    /// keep them, as does one that names a file.
    #[cfg(unix)]
    #[test]
    fn a_cargo_at_a_build_uses_no_files_of_another() {
        let dir = PathBuf::from("/mm-test/build/d");
        let co = PathBuf::from("/mm-test/co");
        let file = dir.join("debug/deps/a-1");
        let below = Below::new(&dir, std::slice::from_ref(&file), std::slice::from_ref(&co));
        // (pid, its parent, its program, its last argument)
        type P<'a> = (crate::sys::Pid, crate::sys::Pid, &'a str, &'a str);
        let used = |procs: &[P<'_>], building: &[crate::sys::Pid]| {
            let all = (procs.iter())
                .map(|(pid, _, name, arg)| Proc {
                    pid: *pid,
                    exe: Some(Path::new("/opt/bin").join(name)),
                    cwd: Some(co.clone()),
                    mine: true,
                    args: Some((vec![name.into(), arg.into()], Vec::new())),
                    open: Vec::new(),
                })
                .collect();
            let ask = Ask {
                again: &|_| panic!("nothing to read again"),
                builds: &|pid| building.contains(&pid),
                parent: &|pid| Some(procs.iter().find(|p| p.0 == pid)?.1),
            };
            uses_any(&below.roots, &below.checkouts, false, all, &ask)
        };
        let run = [
            (10, 1, "mmrc", "cargo"),
            (11, 10, "cargo-nextest", "run"),
            (12, 11, "cargo", "test"),
            (13, 12, "mmrc", "rustc"),
        ];
        assert!(!used(&run, &[12]));
        assert!(used(&run, &[]), "its tests run");
        let beside = [run.as_slice(), &[(20, 1, "cargo", "test")]].concat();
        assert!(used(&beside, &[12]));
        assert!(!used(&beside, &[12, 20]));
        let by_a_test = [
            (30, 1, "cargo", "test"),
            (31, 30, "a-1", ""),
            (32, 31, "cargo", "build"),
        ];
        assert!(used(&by_a_test, &[32]));
        // A pool's slot: by the lease `mmrc cargo` has, and by what cargo is told.
        assert!(!used(&run[..2], &[10]));
        assert!(used(&run[..2], &[]));
        let slot = "build.build-dir=\"/mm-test/build/slot-0\"";
        let pooled = [(10, 1, "mmrc", "cargo"), (12, 10, "cargo", slot)];
        assert!(!used(&pooled, &[]));
        let here = [(12, 1, "cargo", "build.build-dir=\"/mm-test/build/d\"")];
        assert!(used(&here, &[]));
        let names = [(12, 1, "cargo", file.to_str().unwrap())];
        assert!(used(&names, &[12]));
    }

    /// The same of real processes: a cargo in the checkout uses its programs, but not while it
    /// has a lock file of a build dir open, or the lease of a pool's slot.
    #[cfg(unix)]
    #[test]
    fn a_running_cargo_with_a_lock_open_uses_no_files() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let (co, dir) = (root.join("co"), root.join("d"));
        fs::create_dir_all(&co).unwrap();
        fs::create_dir_all(dir.join("debug/deps")).unwrap();
        let below = Below::new(
            &dir,
            &[dir.join("debug/deps/a-1")],
            std::slice::from_ref(&co),
        );
        let mut runs = 0;
        let mut used_by = |name: &str, open: Option<&Path>| {
            // A program of its own each time: macOS kills one written over another that ran.
            runs += 1;
            let exe = root.join(format!("bin{runs}")).join(name);
            let stdin = match open {
                Some(p) => fs::File::create(p).unwrap().into(),
                None => std::process::Stdio::null(),
            };
            let mut child = sleeper_with(&exe, &co, stdin);
            let used = below.in_use().unwrap();
            assert!(child.try_wait().unwrap().is_none(), "it ended");
            let _ = child.kill();
            let _ = child.wait();
            used
        };
        assert!(used_by("cargo", None));
        assert!(!used_by("cargo", Some(&dir.join("debug/.cargo-lock"))));
        assert!(used_by("cargo", Some(&dir.join("debug/other"))));
        assert!(!used_by("mmrc", None));
        assert!(used_by("cargo-nextest", None));
        assert!(!used_by("cargo-nextest", Some(&root.join("slot-3.lock"))));
    }

    /// Hundreds of files are looked for among thousands of paths that running
    /// compiles name, and the one use there is, is found: by the file, by a file in it, and
    /// through a link.
    #[cfg(unix)]
    #[test]
    fn many_files_among_many_named_paths() {
        let td = tempfile::tempdir().unwrap();
        let t = td.path().join("target");
        let unit = |n: usize| t.join(format!("debug/build/p{n}"));
        for n in 0..1000 {
            fs::create_dir_all(unit(n)).unwrap();
        }
        let link = td.path().join("link");
        crate::sys::fs::symlink(&t, &link).unwrap();
        let compile = |pid, more: Option<PathBuf>| {
            let mut argv = vec![OsString::from("mmrc")];
            for n in 0..500 {
                let mut a = OsString::from("-Ldependency=");
                a.push(unit(n));
                argv.push(a);
            }
            argv.extend(more.map(PathBuf::into_os_string));
            Proc {
                pid,
                mine: true,
                exe: Some("/usr/bin/mmrc".into()),
                cwd: Some("/nowhere".into()),
                args: Some((argv, Vec::new())),
                ..Proc::default()
            }
        };
        let looked_for: Vec<PathBuf> = (500..1000).map(unit).collect();
        let below = Below::new(&t, &looked_for, &[]);
        let none = Roots::new([]);
        let used = |more: Option<PathBuf>| {
            let mut all: Vec<Proc> = (1..20).map(|pid| compile(pid, None)).collect();
            all.push(compile(99, more));
            let ask = Ask {
                again: &|_| Proc::default(),
                builds: &|_| false,
                parent: &|_| None,
            };
            uses_any(&below.roots, &none, false, all, &ask)
        };
        assert!(!used(None));
        assert!(used(Some(unit(750))));
        assert!(used(Some(unit(750).join("out/lib.rlib"))));
        assert!(used(Some(link.join("debug/build/p750"))));
        // Only a target dir named so is used by what names a dir around them.
        assert!(!used(Some(t.join("debug"))));
    }

    /// The process list sees this test's own child (exe and cwd).
    #[test]
    fn processes_lists_exe_and_cwd() {
        let td = tempfile::tempdir().unwrap();
        let exe = td.path().join("bin/probe-sleeper");
        let cwd = td.path().join("here");
        fs::create_dir_all(&cwd).unwrap();
        let mut child = sleeper(&exe, &cwd);
        let dirs = [td.path().join("bin")];
        assert!(in_use(&dirs, &[]).unwrap(), "exe not seen");
        assert!(
            in_use(&[], std::slice::from_ref(&cwd)).unwrap(),
            "cwd not seen"
        );
        let _ = child.kill();
        let _ = child.wait();
        assert!(!in_use(&dirs, std::slice::from_ref(&cwd)).unwrap());
    }

    /// A toolchain installed twice (a line per install) is judged by its latest
    /// install, not stale because of its first; uses count per toolchain, host suffix or not.
    #[test]
    fn stale_toolchains_judged_by_latest_install() {
        let now = SystemTime::now();
        let keep = 30 * DAY;
        let host = crate::remote::server::host_triple();
        let installed = vec![
            (now - 60 * DAY, format!("1.90.0-{host}")),
            (now - 60 * DAY, "1.91.0".to_string()),
            (now - DAY, format!("1.91.0-{host}")),
            (now - 60 * DAY, "1.92.0".to_string()),
            (now - 50 * DAY, format!("1.93.0-{host}")),
            (now - 40 * DAY, format!("1.93.0-{host}")),
        ];
        let uses = HashMap::from([(format!("1.92.0-{host}"), now - DAY)]);
        assert_eq!(
            stale_toolchains(&installed, &uses, now, keep),
            [format!("1.90.0-{host}"), format!("1.93.0-{host}")]
        );
    }

    /// A request's rustup toolchain is told without running anything, from a tool
    /// inside a rustup home's toolchain (clippy's driver, linked or not) or from rustup's
    /// `RUSTUP_TOOLCHAIN`; a proxy, a relative name or a toolchain path names none.
    #[test]
    fn request_names_its_rustup_toolchain() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().join("rustup");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("settings.toml"), "").unwrap();
        let bin = home.join("toolchains/1.96.0-x86_64-unknown-linux-gnu/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("clippy-driver"), "").unwrap();
        let link = td.path().join("driver-link");
        crate::sys::fs::symlink(bin.join("clippy-driver"), &link).unwrap();
        let proxy = td.path().join("cargo-home/bin/rustc");
        fs::create_dir_all(proxy.parent().unwrap()).unwrap();
        fs::write(&proxy, "").unwrap();
        let uses = ToolchainUses::open(&td.path().join(TOOLCHAIN_USES));
        let names = |u: &ToolchainUses| {
            let mut n: Vec<String> = u.last().into_keys().collect();
            n.sort();
            n
        };
        uses.used_by(
            [proxy.as_path(), Path::new("rustc")].into_iter(),
            Some("/some/custom/toolchain"),
        );
        assert!(names(&uses).is_empty(), "{:?}", names(&uses));
        uses.used_by([link.as_path(), proxy.as_path()].into_iter(), None);
        assert_eq!(names(&uses), ["1.96.0-x86_64-unknown-linux-gnu"]);
        uses.used_by(std::iter::empty(), Some("1.97.0"));
        assert_eq!(names(&uses), ["1.96.0-x86_64-unknown-linux-gnu", "1.97.0"]);
    }

    #[test]
    fn janitor_free_is_the_larger_of_min_and_5_percent() {
        let gib = 1u64 << 30;
        assert_eq!(janitor_free(20 * gib, Some(100 * gib)), 20 * gib);
        assert_eq!(janitor_free(20 * gib, Some(1000 * gib)), 50 * gib);
        assert_eq!(janitor_free(20 * gib, None), 20 * gib);
    }

    #[test]
    fn scrub_rate_spreads_a_pass_over_the_period() {
        let week = 7 * DAY;
        let mb = 1_000_000;
        // A big store: capped at the rate.
        assert_eq!(scrub_rate(50 * mb, week, 1 << 50), 50 * mb);
        // A small one: a pass per period.
        assert_eq!(scrub_rate(50 * mb, week, 604_800_000), 1000);
        assert_eq!(scrub_rate(50 * mb, week, 0), 1);
    }

    /// A janitor on state dir `<td>/state`, with no records.
    fn bare_janitor(td: &Path) -> Janitor {
        let state = td.join("state");
        fs::create_dir_all(&state).unwrap();
        let paths = crate::config::Paths {
            dir: state.clone(),
            socket: state.join("d.sock"),
            config_file: state.join("config.toml"),
        };
        let opts = Options::for_paths(&paths);
        Janitor::new(
            &state,
            &opts,
            true,
            Arc::new(Targets::open(&state.join(TARGETS_FILE))),
            Arc::default(),
        )
    }

    fn settings() -> TidySettings {
        TidySettings {
            on: true,
            unit_keep: 7 * DAY,
            older_keep: Duration::ZERO,
            gone_idle: DAY,
            gone_outside: DAY,
            stale_idle: 30 * DAY,
            toolchain_keep: 30 * DAY,
        }
    }

    /// Tidy passes until `done`, waiting out a moment where another test's fork briefly
    /// shares a lock's descriptor.
    fn tidy_until(janitor: &Janitor, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            janitor.tidy_targets(&settings());
            if done() {
                return;
            }
            assert!(Instant::now() < deadline, "never {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A target dir spelled with `..` (`build.target-dir = "../shared"`, which
    /// cargo passes on as `<ws>/../shared`) is recorded resolved: its superseded units are
    /// pruned, and idle, it is reclaimed.
    #[test]
    fn parent_dir_target_dir_pruned_and_reclaimed() {
        let td = tempfile::tempdir().unwrap();
        let janitor = bare_janitor(td.path());
        let ws = td.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let t = target(td.path(), "shared");
        let spelled = ws.join("../shared");
        janitor.targets.seen(&spelled, Some(&ws));
        let then = SystemTime::now() - 30 * DAY;
        let profile: Arc<Path> = spelled.join("debug").into();
        let (old, new) = ("0123abcd0123abcd", "fedcba98fedcba98");
        for (b, h) in [(1, old), (2, new)] {
            fs::write(t.join(format!("debug/deps/liba-{h}.rlib")), b"x").unwrap();
            let id = tidy::UnitId {
                profile_dir: profile.clone(),
                name: "a".to_string(),
                hash: h.to_string(),
            };
            (janitor.units).seen(id, "lib a", vec![], b, then + Duration::from_secs(b));
        }
        let dirs: Vec<PathBuf> = janitor.targets.list().into_iter().map(|r| r.dir).collect();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        assert!(
            !dirs[0].components().any(|c| c == Component::ParentDir),
            "recorded with `..`: {dirs:?}"
        );
        let (old, new) = (
            t.join(format!("debug/deps/liba-{old}.rlib")),
            t.join(format!("debug/deps/liba-{new}.rlib")),
        );
        built_at(&t, SystemTime::now() - 40 * DAY);
        tidy_until(&janitor, "pruned", || !old.exists());
        assert!(new.is_file(), "the current unit pruned");
        // Idle past `stale_idle`: reclaimed.
        for r in lock(&janitor.targets.inner).records.values_mut() {
            r.last_used = SystemTime::now() - 40 * DAY;
            for c in &mut r.checkouts {
                c.last_used = r.last_used;
            }
        }
        tidy_until(&janitor, "reclaimed", || !t.exists());
        assert!(janitor.targets.list().is_empty());
    }

    /// A process that exited and is never reaped (an orphan in a container whose first process
    /// reaps nothing) is gone for good: not alive, no start time, and it keeps no dir.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_exited_process_nobody_reaps_is_gone() {
        let d = tempfile::tempdir().unwrap();
        // Named as a cargo-like process, whose unreadable argv would keep every dir.
        let cargo = d.path().join("cargo");
        fs::copy("/bin/sleep", &cargo).unwrap();
        let mut c = std::process::Command::new(&cargo)
            .arg("0.1")
            .current_dir(d.path())
            .spawn()
            .unwrap();
        let pid = c.id() as crate::sys::Pid;
        assert!(crate::sys::alive(pid));
        let stat = || fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        while !crate::sys::exited_stat(&stat()) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!crate::sys::alive(pid));
        assert_eq!(crate::daemon::procwatch::start_time(pid), None);
        let dirs = [d.path().to_path_buf()];
        assert!(!uses(&dirs, &dirs, vec![process(pid)], process));
        c.wait().unwrap();
    }

    /// Two spellings of one dir (a link on the way, as `/tmp` is one on macOS)
    /// are one dir to the janitor: the one in use keeps the other from looking idle.
    #[test]
    fn second_spelling_of_a_dir_in_use_keeps_it() {
        let td = tempfile::tempdir().unwrap();
        let janitor = bare_janitor(td.path());
        let real = td.path().join("real");
        fs::create_dir_all(&real).unwrap();
        crate::sys::fs::symlink(&real, td.path().join("link")).unwrap();
        let t = target(&real, "t");
        janitor.targets.seen(&t, None);
        if let Some(r) = lock(&janitor.targets.inner).records.get_mut(&t) {
            r.last_used = SystemTime::now() - 40 * DAY;
        }
        // In use now, spelled through the link.
        janitor.targets.seen(&td.path().join("link/t"), None);
        janitor.tidy_targets(&settings());
        assert!(
            t.join("debug/deps/libx.rlib").is_file(),
            "reclaimed while in use"
        );
    }

    /// A recorded dir missing because its volume is not mounted keeps its
    /// record and units through every pass; one deleted from a mounted volume loses both.
    #[test]
    fn records_on_an_unmounted_volume_kept() {
        let td = tempfile::tempdir().unwrap();
        let janitor = bare_janitor(td.path());
        let dev = crate::sys::fs::device(td.path()).unwrap();
        // `<td>/ext/t` was on another device, unmounted now; `<td>/del/t` was deleted.
        let (away, deleted) = (td.path().join("ext/t"), td.path().join("del/t"));
        let unit = |dir: &Path| tidy::UnitId {
            profile_dir: dir.join("debug").into(),
            name: "a".to_string(),
            hash: "0123abcd0123abcd".to_string(),
        };
        let reset = || {
            let mut i = lock(&janitor.targets.inner);
            for (dir, dev) in [(&away, dev.wrapping_add(1)), (&deleted, dev)] {
                i.records.insert(
                    dir.clone(),
                    TargetRecord {
                        dir: dir.clone(),
                        dev: Some(dev),
                        checkouts: Vec::new(),
                        last_used: SystemTime::now(),
                    },
                );
            }
            drop(i);
            for dir in [&away, &deleted] {
                (janitor.units).seen(unit(dir), "lib a", vec![], 1, SystemTime::now());
            }
            lock(&janitor.swept).clear();
        };
        let check = |pass: &str| {
            let dirs: Vec<PathBuf> = janitor.targets.list().into_iter().map(|r| r.dir).collect();
            assert_eq!(dirs, vec![away.clone()], "after {pass}");
            let units: Vec<tidy::UnitId> =
                janitor.units.list().iter().map(|u| u.id.clone()).collect();
            assert_eq!(units, vec![unit(&away)], "after {pass}");
        };
        reset();
        janitor.sweep_pass();
        check("sweep");
        reset();
        janitor.reclaim_pass(true);
        check("reclaim");
        reset();
        janitor.tidy_targets(&settings());
        check("tidy");
    }

    /// With the trash journal unwritable (a full disk), an idle dir is still
    /// reclaimed: deleted at once under its locks, nothing left journaled or beside it.
    #[test]
    fn reclaim_without_a_writable_journal() {
        let td = tempfile::tempdir().unwrap();
        let co = td.path().join("co");
        fs::create_dir_all(&co).unwrap();
        let t = target(td.path(), "t");
        let j = journal(td.path());
        // The journal's temp file can't be written: a dir has its name.
        fs::create_dir(td.path().join(format!("trash.tmp-{}", std::process::id()))).unwrap();
        assert!(j.add(&td.path().join("x.mmrc-trash-1")).is_err());
        let r = record(&t, &co, 2 * DAY);
        let bytes = reclaimed(&r, &j);
        assert!(bytes >= 1000, "{bytes}");
        assert!(!t.exists());
        assert!(j.list().is_empty());
        let left: Vec<PathBuf> = fs::read_dir(td.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| is_trash(p))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// Bench (run by hand): a tidy pass over `MMRC_BENCH_DIRS` target
    /// dirs (default 100), each with 50 current and 50 superseded units on disk and its
    /// `.cargo-lock` held as a building cargo holds it, so every prune is refused and every
    /// dead unit stays. Prints the pass's wall time in ms.
    #[test]
    #[ignore = "bench, run by hand"]
    fn bench_tidy_targets() {
        let n: usize = std::env::var("MMRC_BENCH_DIRS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100);
        let td = tempfile::tempdir().unwrap();
        let janitor = bare_janitor(td.path());
        let then = SystemTime::now() - 30 * DAY;
        let mut held = Vec::new();
        for i in 0..n {
            let t = target(td.path(), &format!("w{i}/target"));
            janitor.targets.seen(&t, None);
            let profile: Arc<Path> = t.join("debug").into();
            for (b, h) in [(1, "0123abcd0123abcd"), (2, "fedcba98fedcba98")] {
                for k in 0..50 {
                    let name = format!("c{k}");
                    fs::write(profile.join(format!("deps/lib{name}-{h}.rlib")), b"x").unwrap();
                    let id = tidy::UnitId {
                        profile_dir: profile.clone(),
                        name: name.clone(),
                        hash: h.to_string(),
                    };
                    let at = then + Duration::from_secs(b);
                    (janitor.units).seen(id, &format!("lib {name}"), vec![], b, at);
                }
            }
            held.push(hold(&t.join("debug/.cargo-lock")));
        }
        let s = settings();
        let dead = tidy::dead_units(&janitor.units.list(), SystemTime::now(), s.unit_keep);
        assert_eq!(dead.len(), n * 50);
        let t0 = Instant::now();
        janitor.tidy_targets(&s);
        let ms = t0.elapsed().as_millis();
        println!("BENCH tidy_targets dirs={n} dead={} ms={ms}", dead.len());
        drop(held);
    }
}
