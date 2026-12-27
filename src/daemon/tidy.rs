//! Set-and-forget storage inside live target dirs: the units each request names,
//! the rule that makes a superseded unit dead, and the prune that moves dead units' files into
//! the janitor's journaled trash.
//!
//! A unit is one `<name>-<hash>` of one profile dir, as cargo lays it out:
//! - cargo 1.100's build-dir layout (checked with `cargo -V` against a real target dir): one
//!   dir per unit, `<profile>/build/<pkg>/<hash>/`, holding `fingerprint/`, `out/` (the
//!   compile's `--out-dir`, or a build script's `OUT_DIR`) and, for a build-script run, `run/`. The unit is named by that dir: `<pkg>`, `<hash>`;
//! - the classic layout: `<profile>/deps/{lib<crate>-<hash>.*,<crate>-<hash>[.*]}` named by
//!   `--crate-name` and `-C extra-filename`, its `.fingerprint/<pkg>-<hash>` only where that dir
//!   proves to be the same unit (see [`unit_paths`]), and a build script's run dir
//!   `build/<pkg>-<hash>` named by its `OUT_DIR`.
//!
//! Safety: only units mmrc recorded are pruned,
//! every `.cargo-*lock` of the target dir is held through the moves, no live process may use
//! a file (looked at twice, and again after the moves), and the files go to a journaled trash
//! dir that the janitor deletes later (also when the prune was cut short: never put back). A
//! unit whose files can't be told with certainty, and a build script's compile dir, are never
//! pruned.

use crate::daemon::janitor::{self, JournalLock, TargetRecord};
use crate::sys::fs::OsStrExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// One unit in one profile dir: "<name>-<hash>" as cargo names its deps/, .fingerprint/ and
/// build/ entries (in the build-dir layout, `<name>` is the package of `build/<name>/<hash>`).
/// The profile dir is shared: [`Units`] keeps one copy of each.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct UnitId {
    pub profile_dir: Arc<Path>,
    pub name: String,
    pub hash: String,
}

/// What mmrc knows of a unit.
#[derive(Clone, Debug)]
pub struct UnitRecord {
    pub id: UnitId,
    /// What it builds, so only a newer unit of the same target and emit supersedes it (b):
    /// `lib <crate>`, `bin <crate>`, `test <crate>` (a compile that links), the same with
    /// `-meta` (`cargo check`, clippy: metadata only, `lib-meta <crate>`), or `run` (a build
    /// script's run). One known only from an `.rmeta` it was named by starts with
    /// [`KIND_UNSURE`]: it neither supersedes nor is superseded.
    pub kind: String,
    /// When it was first seen (compiled, hit, or named as an input).
    pub produced: SystemTime,
    /// When a request last compiled or hit it (`UNIX_EPOCH`: only ever named as an input).
    pub last_seen: SystemTime,
    /// When a request last named it as an input.
    pub last_referenced: SystemTime,
    /// The build of the request that last saw it.
    pub last_build: u64,
    /// The units it was built from: its `--extern`s and its build script's run.
    pub inputs: Vec<UnitId>,
    /// The first build a request saw it in (0: none has).
    pub first_build: u64,
    /// What it is a build of ([`target_of`], [`TARGET_UNKNOWN`] or [`TARGET_DEPENDENCY`]).
    pub target: u64,
    /// The commands that asked for it, each once ([`Units::asked_for`]).
    pub uses: Vec<Use>,
}

/// A cargo command that asked for a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Use {
    /// [`command_id`], or [`COMMAND_UNKNOWN`].
    pub command: u64,
    /// The last build of that command that asked for it, and when.
    pub build: u64,
    pub at: SystemTime,
}

/// The command of a cargo that could not be looked at.
pub const COMMAND_UNKNOWN: u64 = 0;

/// What a unit is a build of was never told.
pub const TARGET_UNKNOWN: u64 = 0;

/// A build of a registry or git package: cargo wants it for what is built from it alone, so it
/// goes with that.
pub const TARGET_DEPENDENCY: u64 = 1;

/// The commands remembered per unit: one with more counts as asked for by an unknown one too.
const COMMANDS_KEPT: usize = 32;

/// The units recorded, in the state dir (written aside as `units.tmp-<pid>`).
pub const UNITS_FILE: &str = "units";

/// `<dir>/units` starts with this byte, then [`SavedUnits`] and each record's [`SavedUses`];
/// anything else reads as no records, so nothing is pruned until units are seen again.
const UNITS_FORMAT: u8 = 2;

/// The same without the [`SavedUses`]: read too.
const UNITS_FORMAT_NO_USES: u8 = 1;

/// The manifest a prune's trash dir holds (the paths moved, relative to the profile dir, one
/// per line): it marks the dir as a prune's, which the janitor deletes even when the prune was
/// cut short ([`is_prune_trash`]).
pub const PRUNE_MANIFEST: &str = ".mmrc-prune";

/// A role of an input.
pub const KIND_RUN: &str = "run";

/// Starts the kind of a unit whose emit is not known (see [`UnitRecord::kind`]).
pub const KIND_UNSURE: char = '?';

/// `<dir>/units` after its format byte (postcard): profile dirs once, records naming theirs and
/// their inputs by index.
#[derive(Serialize, Deserialize)]
struct SavedUnits {
    /// Saved as the daemon exited: nothing seen since is missing.
    clean: bool,
    dirs: Vec<PathBuf>,
    records: Vec<Saved>,
}

/// A [`UnitRecord`] as saved: times in ms since the epoch (0: never), inputs as indexes into
/// [`SavedUnits::records`] (an input with no record is dropped).
#[derive(Serialize, Deserialize)]
struct Saved {
    dir: u32,
    name: String,
    hash: String,
    kind: String,
    produced: u64,
    last_seen: u64,
    last_referenced: u64,
    last_build: u64,
    inputs: Vec<u32>,
}

/// [`UnitRecord::first_build`], and its uses as (line, build, ms since the epoch).
type SavedUses = (u64, u64, Vec<(u64, u64, u64)>);

fn to_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn from_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

#[derive(Debug, Default)]
struct Inner {
    records: HashMap<UnitId, Arc<UnitRecord>>,
    /// One copy of each profile dir the records name.
    dirs: HashSet<Arc<Path>>,
    dirty: bool,
    saved_at: Option<Instant>,
}

impl Inner {
    /// `id` naming the shared copy of its profile dir.
    fn intern(&mut self, mut id: UnitId) -> UnitId {
        match self.dirs.get(&id.profile_dir) {
            Some(d) => id.profile_dir = d.clone(),
            None => {
                self.dirs.insert(id.profile_dir.clone());
            }
        }
        id
    }
}

/// `id` with its profile dir's `..` resolved ([`janitor::resolve_parents`]), each profile dir
/// resolved once per `memo`. Read outside the records' lock: a sick volume holds up no other
/// request.
fn resolved(mut id: UnitId, memo: &mut HashMap<Arc<Path>, Arc<Path>>) -> UnitId {
    if id
        .profile_dir
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        let at = (memo.entry(id.profile_dir.clone()))
            .or_insert_with_key(|p| janitor::resolve_parents(p).into())
            .clone();
        id.profile_dir = at;
    }
    id
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The units requests named, kept in `<dir>/units` (a format byte, then postcard). Requests only
/// change the records in memory; the file is written by [`Units::save_if_due`] (the daemon's
/// timer and the tidy pass: at most once a [`janitor::SAVE_EVERY`], and only if something
/// changed) and at exit, from a snapshot taken without copying the records.
#[derive(Debug)]
pub struct Units {
    path: PathBuf,
    inner: Mutex<Inner>,
    /// Held while the file is written.
    writing: Mutex<()>,
    /// The daemon drains: the next one owns the file (see [`Units::hand_over`]).
    handed_over: std::sync::atomic::AtomicBool,
}

impl Units {
    /// The records saved at `path` (none if it is missing, unreadable or of another format). A
    /// file not saved at exit may lack the uses of up to [`janitor::SAVE_EVERY`] after it was
    /// written: the records seen or referenced within [`janitor::LOST_USE_WINDOW`] before it
    /// was written count as referenced then; the others keep their times.
    pub fn open(path: &Path) -> Units {
        let saved = fs::read(path).ok().and_then(|b| {
            let (format, rest) = b.split_first()?;
            if ![UNITS_FORMAT, UNITS_FORMAT_NO_USES].contains(format) {
                return None;
            }
            let (units, rest) = postcard::take_from_bytes::<SavedUnits>(rest).ok()?;
            let uses: Vec<SavedUses> = match *format {
                UNITS_FORMAT => postcard::from_bytes(rest).ok()?,
                _ => Vec::new(),
            };
            Some((units, uses))
        });
        let mut inner = Inner::default();
        if let Some((s, uses)) = saved {
            let mut uses = uses.into_iter();
            let floor = janitor::unsaved_floor(path, s.clean);
            let dirs: Vec<Arc<Path>> = s.dirs.into_iter().map(Arc::from).collect();
            let ids: Vec<Option<UnitId>> = (s.records.iter())
                .map(|r| {
                    Some(UnitId {
                        profile_dir: dirs.get(r.dir as usize)?.clone(),
                        name: r.name.clone(),
                        hash: r.hash.clone(),
                    })
                })
                .collect();
            for (r, id) in s.records.into_iter().zip(&ids) {
                let (first_build, target, uses) = uses.next().unwrap_or_default();
                let Some(id) = id.clone() else {
                    continue;
                };
                let mut last_referenced = from_ms(r.last_referenced);
                if let Some((f, since)) = floor
                    && from_ms(r.last_seen.max(r.last_referenced)) >= since
                {
                    last_referenced = last_referenced.max(f);
                }
                let rec = UnitRecord {
                    id: id.clone(),
                    kind: r.kind,
                    produced: from_ms(r.produced),
                    last_seen: from_ms(r.last_seen),
                    last_referenced,
                    last_build: r.last_build,
                    inputs: (r.inputs.iter())
                        .filter_map(|i| ids.get(*i as usize).cloned().flatten())
                        .collect(),
                    first_build,
                    target,
                    uses: (uses.into_iter())
                        .map(|(command, build, at)| Use {
                            command,
                            build,
                            at: from_ms(at),
                        })
                        .collect(),
                };
                inner.records.insert(id, Arc::new(rec));
            }
            inner.dirs = dirs.into_iter().collect();
        }
        Units {
            path: path.to_path_buf(),
            inner: Mutex::new(inner),
            writing: Mutex::new(()),
            handed_over: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The daemon drains, and another may serve the state dir now: the file is never
    /// written again (see [`janitor::Targets::hand_over`]).
    pub fn hand_over(&self) {
        self.handed_over
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// A request compiled or hit `unit` (a `kind`, see [`UnitRecord::kind`]) of build `build`
    /// at `now`, built from `inputs` (each with its kind), which are referenced too. Only the
    /// records in memory change. A profile dir spelled with `..` is recorded resolved, as its
    /// target dir is ([`janitor::resolve_parents`]).
    pub fn seen(
        &self,
        unit: UnitId,
        kind: &str,
        inputs: Vec<(UnitId, String)>,
        build: u64,
        now: SystemTime,
    ) {
        let mut memo = HashMap::new();
        let unit = resolved(unit, &mut memo);
        let inputs: Vec<(UnitId, String)> = (inputs.into_iter())
            .map(|(u, k)| (resolved(u, &mut memo), k))
            .collect();
        let mut i = lock(&self.inner);
        let inputs: Vec<UnitId> = (inputs.into_iter())
            .map(|(input, k)| {
                let input = i.intern(input);
                reference(&mut i, &input, &k, now);
                input
            })
            .collect();
        let unit = i.intern(unit);
        let r = i.records.entry(unit.clone()).or_insert_with(|| {
            Arc::new(UnitRecord {
                id: unit,
                kind: kind.to_string(),
                produced: now,
                last_seen: UNIX_EPOCH,
                last_referenced: UNIX_EPOCH,
                last_build: build,
                inputs: Vec::new(),
                first_build: 0,
                target: TARGET_UNKNOWN,
                uses: Vec::new(),
            })
        });
        let r = Arc::make_mut(r);
        if r.first_build == 0 {
            r.first_build = build;
        }
        if r.kind != kind {
            r.kind = kind.to_string();
        }
        r.last_seen = r.last_seen.max(now);
        r.last_build = build;
        r.inputs = inputs;
        i.dirty = true;
    }

    /// `unit`, recorded by [`Units::seen`], is a build of `target` ([`target_of`]), and a build
    /// of `command` ([`command_id`]) asked for it at `now`: that tells what takes its place later
    /// ([`replaced_units`]).
    pub fn asked_for(&self, unit: &UnitId, target: u64, command: u64, build: u64, now: SystemTime) {
        let unit = resolved(unit.clone(), &mut HashMap::new());
        let mut i = lock(&self.inner);
        let Some(r) = i.records.get_mut(&unit) else {
            return;
        };
        let r = Arc::make_mut(r);
        r.target = target;
        let new = Use {
            command,
            build,
            at: now,
        };
        if let Some(u) = r.uses.iter_mut().find(|u| u.command == command) {
            *u = new;
        } else if r.uses.len() < COMMANDS_KEPT {
            r.uses.push(new);
        } else {
            r.uses[0].command = COMMAND_UNKNOWN;
        }
        i.dirty = true;
    }

    /// `unit` (a `kind`) was named as an input at `now`.
    pub fn referenced(&self, unit: &UnitId, kind: &str, now: SystemTime) {
        let unit = resolved(unit.clone(), &mut HashMap::new());
        let mut i = lock(&self.inner);
        let unit = i.intern(unit);
        reference(&mut i, &unit, kind, now);
    }

    /// Forget every unit inside `target_dir` (reclaimed, or gone).
    pub fn forget_dir(&self, target_dir: &Path) {
        let mut i = lock(&self.inner);
        let before = i.records.len();
        i.records
            .retain(|id, _| !id.profile_dir.starts_with(target_dir));
        i.dirs.retain(|d| !d.starts_with(target_dir));
        if i.records.len() != before {
            i.dirty = true;
        }
    }

    /// Forget `units` (pruned).
    pub fn forget(&self, units: &[UnitId]) {
        let mut i = lock(&self.inner);
        for u in units {
            if i.records.remove(u).is_some() {
                i.dirty = true;
            }
        }
    }

    /// Every record (shared, not copied).
    pub fn list(&self) -> Vec<Arc<UnitRecord>> {
        lock(&self.inner).records.values().cloned().collect()
    }

    /// Write the file if something changed and it was last written
    /// [`janitor::SAVE_EVERY`] ago or more.
    pub fn save_if_due(&self) {
        self.save(false);
    }

    /// Write the file now, marked as saved at exit.
    pub fn save_at_exit(&self) {
        self.save(true);
    }

    fn save(&self, at_exit: bool) {
        if self.handed_over.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let due = |i: &Inner| {
            i.dirty
                && i.saved_at
                    .is_none_or(|t| t.elapsed() >= janitor::SAVE_EVERY)
        };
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
        // The snapshot: one pointer per record, under the lock; everything else outside it.
        let records: Vec<Arc<UnitRecord>> = {
            let mut i = lock(&self.inner);
            if !at_exit && !due(&i) {
                return;
            }
            i.dirty = false;
            i.saved_at = Some(Instant::now());
            i.records.values().cloned().collect()
        };
        let res = encode(&records, at_exit)
            .map_err(io::Error::other)
            .and_then(|b| write_aside(&self.path, &b));
        if let Err(e) = res {
            lock(&self.inner).dirty = true;
            crate::log::limited("units_save", |n| {
                tracing::warn!("saving {}: {e}{}", self.path.display(), crate::log::more(n))
            });
        }
    }
}

/// `records` as the units file's bytes (see [`SavedUnits`]).
fn encode(records: &[Arc<UnitRecord>], clean: bool) -> postcard::Result<Vec<u8>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut dir_ix: HashMap<&Path, u32> = HashMap::new();
    let index: HashMap<&UnitId, u32> = (records.iter().enumerate())
        .map(|(n, r)| (&r.id, n as u32))
        .collect();
    let saved: Vec<Saved> = (records.iter())
        .map(|r| {
            let dir = *dir_ix.entry(&r.id.profile_dir).or_insert_with(|| {
                dirs.push(r.id.profile_dir.to_path_buf());
                (dirs.len() - 1) as u32
            });
            Saved {
                dir,
                name: r.id.name.clone(),
                hash: r.id.hash.clone(),
                kind: r.kind.clone(),
                produced: to_ms(r.produced),
                last_seen: to_ms(r.last_seen),
                last_referenced: to_ms(r.last_referenced),
                last_build: r.last_build,
                inputs: r
                    .inputs
                    .iter()
                    .filter_map(|i| index.get(i).copied())
                    .collect(),
            }
        })
        .collect();
    let uses: Vec<SavedUses> = (records.iter())
        .map(|r| {
            let uses = r.uses.iter().map(|u| (u.command, u.build, to_ms(u.at)));
            (r.first_build, r.target, uses.collect())
        })
        .collect();
    let all = SavedUnits {
        clean,
        dirs,
        records: saved,
    };
    let bytes = postcard::to_extend(&all, vec![UNITS_FORMAT])?;
    postcard::to_extend(&uses, bytes)
}

/// Write `bytes` to `path` aside (`<path>.tmp-<pid>`), then rename it into place.
fn write_aside(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let res = fs::write(&tmp, bytes).and_then(|()| crate::sys::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Record that `unit` (a `kind`, its profile dir interned) was named as an input at `now`. A
/// kind only told from an `.rmeta` ([`KIND_UNSURE`]) never replaces a sure one; a sure one
/// replaces it.
fn reference(i: &mut Inner, unit: &UnitId, kind: &str, now: SystemTime) {
    let r = i.records.entry(unit.clone()).or_insert_with(|| {
        Arc::new(UnitRecord {
            id: unit.clone(),
            kind: kind.to_string(),
            produced: now,
            last_seen: UNIX_EPOCH,
            last_referenced: UNIX_EPOCH,
            last_build: 0,
            inputs: Vec::new(),
            first_build: 0,
            target: TARGET_UNKNOWN,
            uses: Vec::new(),
        })
    });
    let r = Arc::make_mut(r);
    r.last_referenced = r.last_referenced.max(now);
    if r.kind.starts_with(KIND_UNSURE) && !kind.starts_with(KIND_UNSURE) {
        r.kind = kind.to_string();
    }
    i.dirty = true;
}

/// `s` is a hash as cargo writes them: 8 to 64 lowercase hex digits.
pub(crate) fn is_hash(s: &str) -> bool {
    (8..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `<name>-<hash>`, split, if it has that shape.
fn name_hash(s: &str) -> Option<(&str, &str)> {
    let (n, h) = s.rsplit_once('-')?;
    (!n.is_empty() && is_hash(h)).then_some((n, h))
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name()?.to_str()
}

/// The unit of an artifact path, as cargo lays them out (see the module docs), or `None`:
/// - classic: `<profile>/deps/lib<n>-<h>.{rlib,rmeta,so,dylib,a}` and `<profile>/deps/<n>-<h>`
///   or `<n>-<h>.d` (`<n>` the crate), `<profile>/.fingerprint/<n>-<h>` and
///   `<profile>/build/<n>-<h>` (`<n>` the package), or a path inside either of the last two;
/// - build-dir layout: `<profile>/build/<pkg>/<h>`, or a path inside its `out/`,
///   `fingerprint/` or `run/`.
///
/// Anchored at the end of the path: a `deps/` entry is classic wherever the target dir is, and
/// a `build/<x>/<hex>` the target dir sits under (`…/build/proj/2024abcd/target/…`) names no
/// unit.
pub fn unit_of_path(p: &Path) -> Option<UnitId> {
    let comps: Vec<&str> = p
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect::<Option<_>>()?;
    let id = |i: usize, name: &str, hash: &str| -> Option<UnitId> {
        let profile: PathBuf = p.components().take(i).collect();
        profile.parent()?;
        Some(UnitId {
            profile_dir: profile.into(),
            name: name.to_string(),
            hash: hash.to_string(),
        })
    };
    let n = comps.len();
    // Classic: an entry of `deps/`.
    if n >= 2 && comps[n - 2] == "deps" {
        let f = comps[n - 1];
        let (stem, ext) = match f.split_once('.') {
            Some((s, e)) => (s, Some(e)),
            None => (f, None),
        };
        let (name, hash) = name_hash(stem)?;
        let name = match ext {
            None | Some("d") => name,
            Some("rlib" | "rmeta" | "so" | "dylib" | "a") => name.strip_prefix("lib")?,
            Some(_) => return None,
        };
        return (!name.is_empty()).then(|| id(n - 2, name, hash)).flatten();
    }
    // The build-dir layout: `build/<pkg>/<hash>` ending the path, or followed by one of a
    // unit dir's own dirs.
    for i in (0..n).rev() {
        if comps[i] == "build"
            && let (Some(pkg), Some(h)) = (comps.get(i + 1), comps.get(i + 2))
            && is_hash(h)
            && !pkg.is_empty()
            && comps
                .get(i + 3)
                .is_none_or(|c| matches!(*c, "out" | "fingerprint" | "run"))
        {
            return id(i, pkg, h);
        }
    }
    // Classic: `.fingerprint/<n>-<h>` and `build/<n>-<h>`, and below.
    for i in (0..n.saturating_sub(1)).rev() {
        if comps[i] == ".fingerprint" || comps[i] == "build" {
            let (name, hash) = name_hash(comps[i + 1])?;
            return id(i, name, hash);
        }
    }
    None
}

/// The unit a compile writes: its `--out-dir` `out_dir` (absolute), `--crate-name` and
/// `-C extra-filename`. In the build-dir layout the out dir names it
/// (`<profile>/build/<pkg>/<hash>/out`); in the classic layout it is `<profile>/deps` and the
/// crate name and extra filename name it, or, for a build script's compile (`build_script_*`),
/// its out dir `<profile>/build/<pkg>-<hash>`. Anything else has none. A build script's
/// compile is recorded so that its inputs stay reachable; [`unit_paths`] never prunes it.
pub fn unit_of_compile(out_dir: &Path, crate_name: &str, extra_filename: &str) -> Option<UnitId> {
    if file_name(out_dir) == Some("out") {
        let u = unit_of_path(out_dir.parent()?)?;
        let dir = u.profile_dir.join("build").join(&u.name).join(&u.hash);
        return (dir == out_dir.parent()?).then_some(u);
    }
    if crate_name.starts_with("build_script_") {
        let u = unit_of_path(out_dir)?;
        let dir = (u.profile_dir.join("build")).join(format!("{}-{}", u.name, u.hash));
        return (dir == out_dir).then_some(u);
    }
    if file_name(out_dir) == Some("deps") {
        let hash = extra_filename.strip_prefix('-').filter(|h| is_hash(h))?;
        return Some(UnitId {
            profile_dir: out_dir.parent()?.into(),
            name: crate_name.to_string(),
            hash: hash.to_string(),
        });
    }
    None
}

/// A build script's run, named by the `OUT_DIR` it gave a compile: `<profile>/build/<pkg>/<h>/out`
/// or `<profile>/build/<pkg>-<h>/out`.
pub fn unit_of_out_dir(out_dir: &Path) -> Option<UnitId> {
    if file_name(out_dir) != Some("out") {
        return None;
    }
    let dir = out_dir.parent()?;
    let u = unit_of_path(dir)?;
    let new = u.profile_dir.join("build").join(&u.name).join(&u.hash);
    let classic = u
        .profile_dir
        .join("build")
        .join(format!("{}-{}", u.name, u.hash));
    (dir == new || dir == classic).then_some(u)
}

/// What a compile builds (see [`UnitRecord::kind`]): `link` false for a metadata-only compile
/// (`cargo check`, clippy).
pub fn kind_of(crate_name: &str, bin: bool, test: bool, link: bool) -> String {
    let role = if test {
        "test"
    } else if bin {
        "bin"
    } else {
        "lib"
    };
    let meta = if link { "" } else { "-meta" };
    format!("{role}{meta} {crate_name}")
}

/// The kind of an `--extern` file `lib<crate>-<hash>.<ext>`: `lib <crate>` for what only a
/// linking compile writes (`.rlib`, `.so`, `.dylib`, `.a`); for an `.rmeta`, which both a
/// check and a pipelined build write, `?lib <crate>` ([`KIND_UNSURE`]).
pub fn extern_kind(p: &Path) -> Option<String> {
    let f = file_name(p)?;
    let (stem, ext) = f.split_once('.')?;
    let (name, _) = name_hash(stem)?;
    let name = name.strip_prefix("lib")?;
    match ext {
        "rmeta" => Some(format!("{KIND_UNSURE}lib {name}")),
        "rlib" | "so" | "dylib" | "a" => Some(format!("lib {name}")),
        _ => None,
    }
}

/// The units that can go: each has a record (a), a newer unit of the same name and
/// kind in the same profile dir (b), was neither seen nor referenced within `keep_for` (c),
/// and can't be reached through recorded inputs, or from a build script's run to the script's
/// compile, from a kept unit (d): one seen or referenced
/// within `keep_for`, one of the newest build of its profile dir, or one no newer unit
/// supersedes. A unit of the newest build is never dead, however long ago it was seen; a check
/// unit never supersedes a build unit, nor the other way round ([`UnitRecord::kind`]).
pub fn dead_units(records: &[Arc<UnitRecord>], now: SystemTime, keep_for: Duration) -> Vec<UnitId> {
    not_kept(records, now, keep_for, true)
}

/// [`dead_units`] and, of the same age, those no newer unit supersedes: a program or test built
/// once keeps itself and every library it was built from for good. Cargo builds one again, from
/// the store if that still has it, once it is asked for.
pub fn unused_units(
    records: &[Arc<UnitRecord>],
    now: SystemTime,
    keep_for: Duration,
) -> Vec<UnitId> {
    not_kept(records, now, keep_for, false)
}

/// The units whose place a later build took, and that nothing left there is built from: they can
/// go at once, for cargo finds nothing it would ask for missing. (`keep_for`: unless a build
/// asked for them within it.)
///
/// Cargo asks mmrc for no unit that is fresh, so that a build did not name a unit says nothing.
/// What does: every command that asked for it has since built with another unit of the same
/// target ([`target_of`]), first seen after it, which is `made`. Two feature sets, a check
/// beside a build, or what another command built never take a unit's place. A unit of a registry
/// or git package is out of use once every unit recorded as built from it goes, and so is a
/// build script's run. Those stay for [`unused_units`]: a build script's compile, for in the
/// classic layout all have one name, with what it is built from; and a unit whose target or
/// commands are not all known.
pub fn replaced_units(
    records: &[Arc<UnitRecord>],
    now: SystemTime,
    keep_for: Duration,
    made: &dyn Fn(&UnitId) -> bool,
) -> Vec<UnitId> {
    let mut same: HashMap<(&Path, u64), Vec<&UnitRecord>> = HashMap::new();
    let mut consumed: HashSet<&UnitId> = HashSet::new();
    let by_id: HashMap<&UnitId, &UnitRecord> = records.iter().map(|r| (&r.id, &**r)).collect();
    for r in records {
        consumed.extend(&r.inputs);
        if r.target > TARGET_DEPENDENCY {
            (same.entry((&*r.id.profile_dir, r.target)).or_default()).push(r);
        }
    }
    // When command `c` last asked for each unit, or for one built from it.
    let wanted = |c: u64| -> HashMap<&UnitId, SystemTime> {
        let mut asked: Vec<(SystemTime, &UnitRecord)> = (records.iter())
            .filter_map(|r| Some((r.uses.iter().find(|u| u.command == c)?.at, &**r)))
            .collect();
        asked.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut out = HashMap::new();
        for (at, r) in asked {
            let mut todo = vec![&r.id];
            while let Some(id) = todo.pop() {
                if out.contains_key(id) {
                    continue;
                }
                out.insert(id, at);
                todo.extend(by_id.get(id).into_iter().flat_map(|r| &r.inputs));
            }
        }
        out
    };
    let mut commands: HashMap<u64, HashMap<&UnitId, SystemTime>> = HashMap::new();
    let mut may_go: HashSet<&UnitId> = HashSet::new();
    let old = |u: &Use| keep_for.is_zero() || now.duration_since(u.at).is_ok_and(|d| d > keep_for);
    for r in records {
        let goes = match r.target {
            // Named by what was built from it, never asked for.
            TARGET_UNKNOWN => r.uses.is_empty() && r.kind == KIND_RUN && consumed.contains(&r.id),
            _ if compiles_build_script(r) || !r.uses.iter().all(old) => false,
            TARGET_DEPENDENCY => consumed.contains(&r.id),
            target => r.uses.iter().all(|u| {
                let asked = (commands.entry(u.command)).or_insert_with(|| wanted(u.command));
                let others = &same[&(&*r.id.profile_dir, target)];
                u.command != COMMAND_UNKNOWN
                    && others.iter().any(|v| {
                        v.id != r.id
                            && v.first_build != u.build
                            && v.produced > u.at
                            && asked.get(&v.id).is_some_and(|at| *at > u.at)
                            && made(&v.id)
                    })
            }),
        };
        if goes {
            may_go.insert(&r.id);
        }
    }
    unreached(records, |r| !may_go.contains(&r.id))
}

/// What a cargo run is ([`Use`]): where it runs and its command line `argv`, without what
/// picks no unit (how it prints, how many jobs, which tests run, a program's own arguments).
pub fn command_id(cwd: &Path, argv: &[String]) -> u64 {
    const RUNS: [&str; 5] = ["run", "r", "test", "t", "bench"];
    const QUIET: [&str; 8] = [
        "-q",
        "--quiet",
        "-v",
        "-vv",
        "-vvv",
        "--verbose",
        "--no-fail-fast",
        "--keep-going",
    ];
    const QUIET_VALUED: [&str; 4] = ["--color", "--message-format", "-j", "--jobs"];
    const PLAIN: [&str; 17] = [
        "--release",
        "-r",
        "--workspace",
        "--all",
        "--all-targets",
        "--lib",
        "--bins",
        "--tests",
        "--examples",
        "--benches",
        "--doc",
        "--all-features",
        "--no-default-features",
        "--locked",
        "--offline",
        "--frozen",
        "--no-run",
    ];
    let args: Vec<std::ffi::OsString> = argv.iter().skip(1).map(Into::into).collect();
    let mut h = blake3::Hasher::new();
    let mut add = |s: &str| {
        h.update(s.as_bytes());
        h.update(&[0]);
    };
    add(&cwd.to_string_lossy());
    match crate::fetch::subcommand(&args) {
        Some((at, sub)) if crate::fetch::build_like(&args) => {
            argv.iter().skip(1).take(at + 1).for_each(|a| add(a));
            let runs = RUNS.contains(&sub);
            let mut rest = argv.iter().skip(at + 2).map(String::as_str).peekable();
            while let Some(a) = rest.next() {
                if a == "--" {
                    if !runs {
                        rest.by_ref().for_each(&mut add);
                    }
                    break;
                }
                let jobs = (a.strip_prefix("-j")).is_some_and(|n| n.parse::<u32>().is_ok());
                let flag = a.split_once('=').map_or(a, |(f, _)| f);
                if QUIET.contains(&a) || jobs {
                    continue;
                }
                if QUIET_VALUED.contains(&flag) {
                    if flag == a {
                        rest.next();
                    }
                    continue;
                }
                if !a.starts_with('-') {
                    match sub {
                        // The names of the tests that run.
                        "test" | "t" | "bench" => continue,
                        // From here on the program's arguments.
                        "run" | "r" => break,
                        _ => {}
                    }
                }
                add(a);
                // The value of a flag, or what may be one.
                if a.starts_with('-') && flag == a && !PLAIN.contains(&a) {
                    let value = rest.next_if(|v| !v.starts_with('-'));
                    value.into_iter().for_each(&mut add);
                }
            }
        }
        _ => argv.iter().skip(1).for_each(|a| add(a)),
    }
    first_u64(&h)
}

/// What compile `a` builds, whatever it is built from: which target of which package, with which
/// flags of its own, by which `compiler`.
pub fn target_of(a: &crate::args::RustcArgs, compiler: &[String], env: &[(String, String)]) -> u64 {
    // Differ from one build of a target to the next.
    const OWN: [&str; 8] = [
        "metadata",
        "extra-filename",
        "incremental",
        "linker",
        "link-arg",
        "link-args",
        "pre-link-arg",
        "pre-link-args",
    ];
    let env = |k: &str| crate::envutil::lookup(env, k).unwrap_or_default();
    let mut h = blake3::Hasher::new();
    let mut add = |s: &str| {
        h.update(s.as_bytes());
        h.update(&[0]);
    };
    compiler.iter().for_each(|c| add(c));
    add(env("RUSTUP_TOOLCHAIN"));
    add(env("CARGO_PKG_NAME"));
    // A registry package's dir names its version: by its place in the package.
    let input = a.input.as_deref().unwrap_or(Path::new(""));
    let package = Path::new(env("CARGO_MANIFEST_DIR"));
    add(&(input.strip_prefix(package).unwrap_or(input)).to_string_lossy());
    add(a.crate_name.as_deref().unwrap_or_default());
    let mut flags: Vec<String> = Vec::new();
    let mut argv = a.argv.iter().map(String::as_str);
    while let Some(arg) = argv.next() {
        if arg == "--test" {
            flags.push(arg.into());
            continue;
        }
        let picked = ["--cfg", "--crate-type", "--target", "--emit", "-C", "-Z"];
        let Some(flag) = picked.into_iter().find(|f| arg.starts_with(f)) else {
            continue;
        };
        let value = match arg[flag.len()..].trim_start_matches('=') {
            "" => argv.next().unwrap_or_default(),
            v => v,
        };
        let name = value.split('=').next().unwrap_or(value);
        if flag != "-C" || !OWN.contains(&name) {
            flags.push(format!("{flag} {value}"));
        }
    }
    flags.sort();
    flags.iter().for_each(|f| add(f));
    first_u64(&h)
}

/// `h` as a number, never one with a meaning of its own ([`TARGET_UNKNOWN`],
/// [`TARGET_DEPENDENCY`], [`COMMAND_UNKNOWN`]).
fn first_u64(h: &blake3::Hasher) -> u64 {
    let mut b = [0; 8];
    b.copy_from_slice(&h.finalize().as_bytes()[..8]);
    u64::from_le_bytes(b).max(TARGET_DEPENDENCY + 1)
}

/// The compile of unit `u` left its output: a file other than the dep info, which rustc also
/// writes for a compile that fails.
pub fn was_made(u: &UnitId) -> bool {
    let output = |f: &String| !f.ends_with(".d");
    let out = u.profile_dir.join("build").join(&u.name).join(&u.hash);
    if real_dir(&out) {
        return entries(&out.join("out")).iter().any(output);
    }
    let base = format!("{}-{}", u.name, u.hash);
    (entries(&u.profile_dir.join("deps")).iter())
        .filter(|f| {
            let f = f.strip_prefix("lib").unwrap_or(f);
            *f == base || f.strip_prefix(&base).is_some_and(|r| r.starts_with('.'))
        })
        .any(output)
}

/// The records of units that are none of: seen or referenced within `keep_for`, what a command
/// that ran within it built last of a target ([`Use`]), of the newest build of their profile dir,
/// with `keep_last` superseded by nothing, or an input of such a one.
///
/// Cargo asks for no unit that is fresh: of a round of tests whose programs are nearly all built,
/// only the few it builds again are seen, and the others are in use as much.
fn not_kept(
    records: &[Arc<UnitRecord>],
    now: SystemTime,
    keep_for: Duration,
    keep_last: bool,
) -> Vec<UnitId> {
    let lately = |t: SystemTime| now.duration_since(t).map_or(true, |d| d <= keep_for);
    // When each command last built in each profile dir, and when it last asked for a unit of
    // each target there.
    let mut ran: HashMap<(&Path, u64), SystemTime> = HashMap::new();
    let mut asked: HashMap<(&Path, u64, u64), SystemTime> = HashMap::new();
    for r in records {
        let dir = &*r.id.profile_dir;
        for u in r.uses.iter().filter(|u| u.command != COMMAND_UNKNOWN) {
            let at = ran.entry((dir, u.command)).or_insert(u.at);
            *at = (*at).max(u.at);
            let at = asked.entry((dir, r.target, u.command)).or_insert(u.at);
            *at = (*at).max(u.at);
        }
    }
    let fresh = |r: &UnitRecord| {
        let dir = &*r.id.profile_dir;
        r.target > TARGET_DEPENDENCY
            && (r.uses.iter().filter(|u| u.command != COMMAND_UNKNOWN)).any(|u| {
                lately(ran[&(dir, u.command)]) && asked[&(dir, r.target, u.command)] <= u.at
            })
    };
    let recent = |r: &UnitRecord| lately(r.last_seen.max(r.last_referenced)) || fresh(r);
    // The newest build of each profile dir: that of its most recently seen unit (all of them,
    // on a tie).
    let mut newest: HashMap<&Path, (SystemTime, HashSet<u64>)> = HashMap::new();
    for r in records.iter().filter(|r| r.last_seen > UNIX_EPOCH) {
        let e = newest
            .entry(&*r.id.profile_dir)
            .or_insert_with(|| (r.last_seen, HashSet::new()));
        if r.last_seen > e.0 {
            *e = (r.last_seen, HashSet::new());
        }
        if r.last_seen == e.0 {
            e.1.insert(r.last_build);
        }
    }
    let of_newest = |r: &UnitRecord| {
        r.last_seen > UNIX_EPOCH
            && newest
                .get(&*r.id.profile_dir)
                .is_some_and(|(_, b)| b.contains(&r.last_build))
    };
    fn key(r: &UnitRecord) -> (&Path, &str, &str) {
        (&r.id.profile_dir, &r.id.name, &r.kind)
    }
    // The newest production of each (profile dir, name, kind) whose kind is sure.
    let mut latest: HashMap<(&Path, &str, &str), SystemTime> = HashMap::new();
    for r in records.iter().filter(|r| !r.kind.starts_with(KIND_UNSURE)) {
        let e = latest.entry(key(r)).or_insert(r.produced);
        *e = (*e).max(r.produced);
    }
    let superseded = |r: &UnitRecord| latest.get(&key(r)).is_some_and(|t| *t > r.produced);
    // Kept: units seen or referenced lately, of the newest build, or superseded by nothing.
    unreached(records, |r| {
        recent(r) || of_newest(r) || (keep_last && !superseded(r))
    })
}

/// The compile of a build script.
fn compiles_build_script(r: &UnitRecord) -> bool {
    r.kind.contains(" build_script_")
}

/// Whether build script run `run` can be one of the script compiled as `compile`: a unit of the
/// same package, built for the host in the same target dir (`<target>/<profile>`, where a run
/// for another platform is in `<target>/<triple>/<profile>`). No request tells which it is.
fn may_run(run: &UnitId, compile: &UnitId) -> bool {
    let (r, c) = (&run.profile_dir, &compile.profile_dir);
    let target = c.parent();
    run.name == compile.name
        && r.file_name() == c.file_name()
        && (r.parent() == target || r.parent().and_then(Path::parent) == target)
}

/// The records of units neither `kept` nor, through any number of others, inputs of a kept one.
/// A build script's run is built from the script's compile: without that, or what the script was
/// built from, cargo makes the script again, runs it, and builds all that needs the run.
fn unreached(records: &[Arc<UnitRecord>], kept: impl Fn(&UnitRecord) -> bool) -> Vec<UnitId> {
    let by_id: HashMap<&UnitId, &UnitRecord> = records.iter().map(|r| (&r.id, &**r)).collect();
    let mut scripts: HashMap<&str, Vec<&UnitId>> = HashMap::new();
    for r in records.iter().filter(|r| compiles_build_script(r)) {
        scripts.entry(&r.id.name).or_default().push(&r.id);
    }
    let mut reachable: HashSet<&UnitId> = HashSet::new();
    let mut todo: Vec<&UnitId> = (records.iter())
        .filter(|r| kept(r))
        .map(|r| &r.id)
        .collect();
    while let Some(id) = todo.pop() {
        if !reachable.insert(id) {
            continue;
        }
        if let Some(r) = by_id.get(id) {
            todo.extend(r.inputs.iter().filter(|i| !reachable.contains(i)));
            if r.kind == KIND_RUN {
                let of_package = scripts.get(id.name.as_str()).into_iter().flatten();
                todo.extend(of_package.filter(|c| may_run(id, c)));
            }
        }
    }
    let mut dead: Vec<UnitId> = records
        .iter()
        .filter(|r| !reachable.contains(&r.id))
        .map(|r| r.id.clone())
        .collect();
    dead.sort();
    dead
}

/// `p` is a real directory (not a link).
fn real_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// `profile` is a real directory inside `target`, with no link between them.
fn inside(target: &Path, profile: &Path) -> bool {
    let Ok(rel) = profile.strip_prefix(target) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let mut at = target.to_path_buf();
    rel.components().all(|c| {
        at.push(c);
        matches!(c, std::path::Component::Normal(_)) && real_dir(&at)
    })
}

/// Entries of `d`, by name (none if it can't be read).
fn entries(d: &Path) -> Vec<String> {
    fs::read_dir(d)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect()
}

/// `s` with `-` as `_` (a package name as a crate name).
fn crate_form(s: &str) -> String {
    s.replace('-', "_")
}

/// A build script's compile: `build/<pkg>/<hash>` holding its binary or its compile
/// fingerprint (build-dir layout), or `build/<pkg>-<hash>` holding `build-script-*` or
/// `build_script_*` (classic, whatever the script is named). Only a whole-dir reclaim takes
/// these.
fn build_script_compile(dir: &Path) -> bool {
    let named = |d: &Path, prefixes: &[&str]| {
        entries(d)
            .iter()
            .any(|n| prefixes.iter().any(|p| n.starts_with(p)))
    };
    named(dir, &["build-script-", "build_script_"])
        || named(&dir.join("out"), &["build_script_", "build-script-"])
        || named(&dir.join("fingerprint"), &["build-script-"])
}

/// Whether classic `.fingerprint/<x>-<hash>` dir `d` is unit `u`'s: its package part is the
/// unit's name (modulo `-`/`_`), or one of its fingerprint files names the unit's target
/// (`lib-<crate>`, `bin-<crate>`, `test-lib-<crate>`, ...). A build script's compile
/// fingerprint never is.
fn fingerprint_of(d: &Path, u: &UnitId) -> bool {
    let Some((pkg, _)) = file_name(d).and_then(name_hash) else {
        return false;
    };
    let files = entries(d);
    if files
        .iter()
        .any(|f| f.starts_with("build-script-build") || f.starts_with("dep-build-script"))
    {
        return false;
    }
    let want = crate_form(&u.name);
    crate_form(pkg) == want
        || files.iter().any(|f| {
            let f = f.strip_suffix(".json").unwrap_or(f);
            crate_form(f)
                .strip_suffix(&want)
                .is_some_and(|rest| rest.ends_with('_') && !rest.starts_with("dep_"))
        })
}

/// The files of dead units `dead`, as (profile dir, path relative to it), for those of
/// `target` whose profile dir is a real dir inside it:
/// - build-dir layout: the unit's dir `build/<name>/<hash>`, unless it is a build script's
///   compile;
/// - classic: `deps/` entries named `<name>-<hash>`, `lib<name>-<hash>` (and anything after a
///   `.`), the `.fingerprint/*-<hash>` dir that proves to be the unit's ([`fingerprint_of`]),
///   and a build script's run dir `build/<name>-<hash>`.
pub fn unit_paths(target: &Path, dead: &[UnitId]) -> Vec<(PathBuf, PathBuf)> {
    unit_paths_told(target, dead).0
}

/// [`unit_paths`], and which of `dead` have files among them (a build script's compile,
/// or a unit whose files are gone, has none).
pub fn unit_paths_told(target: &Path, dead: &[UnitId]) -> (Vec<(PathBuf, PathBuf)>, Vec<bool>) {
    let mut out = Vec::new();
    let mut with_files = vec![false; dead.len()];
    /// The entries of a profile dir's `deps/` by their names up to a `.`, and those of its
    /// `.fingerprint/` by the hash they end in: thousands each, looked up for each unit.
    #[derive(Default)]
    struct Files {
        deps: HashMap<String, Vec<String>>,
        prints: HashMap<String, Vec<String>>,
    }
    let list = |p: &Path| {
        let mut l = Files::default();
        for f in entries(&p.join("deps")) {
            let stem = f.split('.').next().unwrap_or_default().to_string();
            l.deps.entry(stem).or_default().push(f);
        }
        for f in entries(&p.join(".fingerprint")) {
            if let Some((_, hash)) = f.rsplit_once('-') {
                l.prints.entry(hash.to_string()).or_default().push(f);
            }
        }
        l
    };
    let mut listed: HashMap<&Path, Files> = HashMap::new();
    for (u, has) in dead.iter().zip(&mut with_files) {
        let p = &u.profile_dir;
        if !inside(target, p) {
            continue;
        }
        let before = out.len();
        let unit_dir = Path::new("build").join(&u.name).join(&u.hash);
        if real_dir(&p.join(&unit_dir)) && is_hash(&u.hash) {
            if !build_script_compile(&p.join(&unit_dir)) {
                out.push((p.to_path_buf(), unit_dir));
                *has = true;
            }
            continue;
        }
        let base = format!("{}-{}", u.name, u.hash);
        let files = (listed.entry(p)).or_insert_with(|| list(p));
        let lib = format!("lib{base}");
        let named = |n: &str| files.deps.get(n).into_iter().flatten();
        for f in named(&base).chain(named(&lib).filter(|f| **f != lib)) {
            out.push((p.to_path_buf(), Path::new("deps").join(f)));
        }
        for f in files.prints.get(u.hash.as_str()).into_iter().flatten() {
            let d = p.join(".fingerprint").join(f);
            if real_dir(&d) && fingerprint_of(&d, u) {
                out.push((p.to_path_buf(), Path::new(".fingerprint").join(f)));
            }
        }
        let run = Path::new("build").join(&base);
        if real_dir(&p.join(&run)) && !build_script_compile(&p.join(&run)) {
            out.push((p.to_path_buf(), run));
        }
        *has = out.len() > before;
    }
    out.sort();
    out.dedup();
    (out, with_files)
}

/// Some of `units` by name, for a log line: each name once, `most` of them at most.
pub fn some_names(units: &[UnitId], most: usize) -> String {
    let names: std::collections::BTreeSet<&str> = units.iter().map(|u| u.name.as_str()).collect();
    let mut out: Vec<&str> = names.iter().copied().take(most).collect();
    if names.len() > most {
        out.push("...");
    }
    out.join(", ")
}

/// Whether dir `d` and everything under it, following no link, was last changed before
/// `cutoff`: false at the first that was not, or can't be read.
fn all_before(d: &Path, cutoff: SystemTime) -> bool {
    let before = |p: &Path| {
        let changed = fs::symlink_metadata(p).and_then(|m| m.modified());
        changed.is_ok_and(|t| t < cutoff)
    };
    let Ok(ns) = cutoff.duration_since(SystemTime::UNIX_EPOCH) else {
        return false;
    };
    let ns = i128::try_from(ns.as_nanos()).unwrap_or(i128::MAX);
    if !before(d) {
        return false;
    }
    let Ok(all) = crate::sys::fs::list(d) else {
        return false;
    };
    all.into_iter().all(|e| match e.stamp {
        Some(s) => s.mtime_ns < ns,
        None if e.kind == crate::sys::fs::Kind::Dir => all_before(&d.join(e.name), cutoff),
        None => before(&d.join(e.name)),
    })
}

/// The profile dirs of `target`: `<target>/<profile>` and `<target>/<triple>/<profile>`,
/// real dirs only.
fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    let subdirs = |d: &Path| -> Vec<PathBuf> {
        entries(d)
            .into_iter()
            .map(|n| d.join(n))
            .filter(|p| real_dir(p))
            .collect()
    };
    let top = subdirs(target);
    top.iter()
        .cloned()
        .chain(top.iter().flat_map(|d| subdirs(d)))
        .collect()
}

/// `incremental/<name>-<hash>` dirs of `target`'s profile dirs (as (profile dir, relative
/// path)) whose newest file is older than `cutoff`: incremental state (cargo's, or the
/// `cache-first` mode's) no compile used since. Anything unreadable stays.
pub fn stale_incremental(target: &Path, cutoff: SystemTime) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for p in profile_dirs(target) {
        let inc = p.join("incremental");
        if !real_dir(&inc) {
            continue;
        }
        for f in entries(&inc) {
            let d = inc.join(&f);
            // `<crate>-<base-36 hash>`, as rustc names a crate's sessions dir.
            let named = f.rsplit_once('-').is_some_and(|(n, h)| {
                !n.is_empty()
                    && h.len() >= 8
                    && h.bytes()
                        .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
            });
            if named && real_dir(&d) && all_before(&d, cutoff) {
                out.push((p.clone(), Path::new("incremental").join(f)));
            }
        }
    }
    out.sort();
    out
}

/// Bytes `p` frees once deleted along with the rest of a prune, as a whole-dir reclaim counts
/// them ([`janitor::freed_by`]): a file's private bytes, none of the blocks a
/// clone shares with the store (a cache hit's restore); a file with more links only once the
/// prune has met them all (`links` counts them).
fn freed_bytes(p: &Path, links: &mut HashMap<(u64, u64), u64>) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else {
        return 0;
    };
    if m.is_dir() {
        fs::read_dir(p)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| freed_bytes(&e.path(), links))
            .sum()
    } else if m.is_file() {
        janitor::freed_by(p, &m, links)
    } else {
        0
    }
}

/// Prune dead units `dead` of target dir `target_dir` (their [`unit_paths`]) under
/// [`prune_paths`]'s checks. `None`: a profile dir is in use.
pub fn prune(
    target_dir: &Path,
    dead: &[UnitId],
    trash: &JournalLock<'_>,
) -> io::Result<Option<u64>> {
    let paths = unit_paths(target_dir, dead);
    let p = prune_paths(target_dir, &paths, &[], trash, &mut |_| {})?;
    Ok(p.busy.is_empty().then_some(p.bytes))
}

/// One profile dir's moves into its trash dir.
struct Moves {
    profile: PathBuf,
    trash: PathBuf,
    moved: Vec<PathBuf>,
}

/// What a prune did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Freed once the janitor empties the trash.
    pub bytes: u64,
    /// The profile dirs left as they were, a lock being held there or a file in use, each with
    /// its lock files ([`locks_of`]).
    pub busy: BTreeMap<PathBuf, Vec<PathBuf>>,
}

/// Move `paths` ((profile dir, path relative to it), all inside target dir `target_dir`) into
/// the journaled trash, each profile dir's by itself ([`prune_profile`]): a release build under
/// way keeps nothing of `debug`. `gone` is told each profile dir whose paths went before its
/// locks are let go: a cargo that waits for them builds the same units again at once. A dir that
/// is not a plain cargo target dir is refused (an `InvalidInput` error).
pub fn prune_paths(
    target_dir: &Path,
    paths: &[(PathBuf, PathBuf)],
    checkouts: &[PathBuf],
    trash: &JournalLock<'_>,
    gone: &mut dyn FnMut(&Path),
) -> io::Result<Pruned> {
    let mut done = Pruned::default();
    if paths.is_empty() {
        return Ok(done);
    }
    let locks = prunable(target_dir, paths)?;
    let mut by_profile: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
    for (p, rel) in paths {
        by_profile.entry(p).or_default().push(rel);
    }
    let mut pruned = false;
    for (profile, rels) in by_profile {
        let mut held = janitor::Held::default();
        let locks = locks_of(profile, &locks);
        let moved = match held.take(&locks) {
            Ok(true) => prune_profile(target_dir, profile, &rels, &mut held, checkouts, trash),
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        match moved {
            Ok(Some(moved)) => {
                gone(profile);
                // Cargo may go on: counting takes a look at every file.
                drop(held);
                done.bytes += trashed_bytes(&moved, &rels);
                pruned = true;
            }
            Ok(None) => {
                done.busy.insert(profile.to_path_buf(), locks);
            }
            // What went before it is told all the same.
            Err(e) if pruned => {
                tracing::debug!("pruning in {}: {e}", profile.display());
                done.busy.insert(profile.to_path_buf(), locks);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

/// What deleting trash dir `moved`, with `rels` in it, frees.
pub(crate) fn trashed_bytes(moved: &Path, rels: &[&Path]) -> u64 {
    let mut links = HashMap::new();
    (rels.iter())
        .map(|rel| freed_bytes(&moved.join(rel), &mut links))
        .sum()
}

/// Whether `paths` of target dir `target_dir` may be pruned at all: the lock files of the whole
/// dir. It walks the dir, so it is asked before any lock is held.
fn prunable(target_dir: &Path, paths: &[(PathBuf, PathBuf)]) -> io::Result<Vec<PathBuf>> {
    let refuse = |why: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not pruning in {}: {why}", target_dir.display()),
        ))
    };
    let record = TargetRecord {
        dir: target_dir.to_path_buf(),
        dev: None,
        checkouts: Vec::new(),
        last_used: UNIX_EPOCH,
    };
    if let Some(why) = janitor::unsafe_to_reclaim(&record) {
        return refuse(why);
    }
    let plain = |rel: &Path| {
        rel.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    };
    let mut profiles: HashSet<&Path> = HashSet::new();
    for (p, rel) in paths {
        if !plain(rel) || (profiles.insert(p) && !inside(target_dir, p)) {
            return refuse("a path outside its profile dirs");
        }
    }
    match janitor::scan(target_dir)? {
        Ok(s) => Ok(s.locks),
        Err(why) => refuse(why),
    }
}

/// Those of a target dir's `locks` a cargo takes to use profile dir `profile`: the ones in it.
/// The one a waiting cargo stands at comes first.
fn locks_of(profile: &Path, locks: &[PathBuf]) -> Vec<PathBuf> {
    let mut mine: Vec<PathBuf> = (locks.iter())
        .filter(|l| l.starts_with(profile))
        .cloned()
        .collect();
    mine.sort_by_key(|l| (l.components().count(), !l.ends_with(".cargo-build-lock")));
    mine
}

/// Move `rels`, below profile dir `profile` of target dir `target_dir`, into the journaled
/// trash, `held` being every lock of the profile dir ([`locks_of`]) and staying so to the end.
/// What is asked first ([`prunable`]) holds. Then:
/// 1. refuse while a run has the pool slot `target_dir` is, or a process may use one of the
///    files, a cargo in one of `checkouts` among them ([`janitor::Below`]): `cargo test` holds no
///    lock while it starts one test program after another;
/// 2. journal `<profile>.mmrc-trash-<n>` as pending, write its manifest, and move the files into
///    it (same relative paths);
/// 3. check again (new locks, processes on the files where they were and where they are): if
///    anything is in use, put everything back; else mark the trash dir ready.
///
/// `Ok(None)` if anything is held or in use (nothing moved); else the trash dir.
pub(crate) fn prune_profile(
    target_dir: &Path,
    profile: &Path,
    rels: &[&Path],
    held: &mut janitor::Held,
    checkouts: &[PathBuf],
    trash: &JournalLock<'_>,
) -> io::Result<Option<PathBuf>> {
    let files: Vec<PathBuf> = rels.iter().map(|rel| profile.join(rel)).collect();
    // Only looked at: a run that takes the slot from now on waits for the locks held here.
    if janitor::is_pool_slot(target_dir) && janitor::slot_lease(target_dir).is_none() {
        return Ok(None);
    }
    if !janitor::Below::new(target_dir, &files, checkouts).idle_twice() {
        return Ok(None);
    }
    let done = [move_into_trash(profile, rels, trash)?];
    // Test hook: the daemon dies with the files moved and the trash still pending.
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_PRUNE_EXIT").is_some() {
        std::process::exit(86);
    }
    let moved = done[0].trash.clone();
    let mut watched = files;
    watched.push(moved.clone());
    let new_locks: Vec<PathBuf> = (entries(profile).into_iter())
        .filter(|f| f.starts_with(".cargo") && f.ends_with("lock"))
        .map(|f| profile.join(f))
        .collect();
    let still_free = held.take(&new_locks).unwrap_or(false)
        && matches!(
            janitor::Below::new(target_dir, &watched, checkouts).in_use(),
            Ok(false)
        );
    if !still_free {
        put_back(&done, trash);
        return Ok(None);
    }
    if let Err(e) = trash.ready(&moved) {
        put_back(&done, trash);
        return Err(e);
    }
    Ok(Some(moved))
}

/// Journal a trash dir for `profile`, write its manifest of `rels`, and move them into it.
/// On an error, what moved is put back.
fn move_into_trash(profile: &Path, rels: &[&Path], trash: &JournalLock<'_>) -> io::Result<Moves> {
    let t = janitor::trash_name(profile);
    trash.add(&t)?;
    let mut m = Moves {
        profile: profile.to_path_buf(),
        trash: t.clone(),
        moved: Vec::new(),
    };
    let mut manifest = Vec::new();
    for r in rels {
        manifest.extend_from_slice(r.as_os_str().as_bytes());
        manifest.push(b'\n');
    }
    let res = fs::create_dir(&t).and_then(|()| fs::write(t.join(PRUNE_MANIFEST), manifest));
    if let Err(e) = res {
        put_back(std::slice::from_ref(&m), trash);
        return Err(e);
    }
    for r in rels {
        let (from, to) = (profile.join(r), t.join(r));
        let res = to
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::rename(&from, &to));
        match res {
            Ok(()) => m.moved.push(r.to_path_buf()),
            // Gone meanwhile: nothing to prune.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                put_back(std::slice::from_ref(&m), trash);
                return Err(e);
            }
        }
    }
    Ok(m)
}

/// Put back what `done` moved (where nothing is in its place now), and drop their trash dirs
/// from the journal; a trash dir left empty is removed. One that could not be emptied stays,
/// out of the journal (logged): it is never deleted unchecked.
fn put_back(done: &[Moves], trash: &JournalLock<'_>) {
    for m in done {
        let mut left = false;
        for r in &m.moved {
            let (from, to) = (m.trash.join(r), m.profile.join(r));
            if fs::symlink_metadata(&to).is_ok() || fs::rename(&from, &to).is_err() {
                left = true;
            }
        }
        trash.remove(&m.trash);
        if left {
            tracing::error!(
                "putting back pruned files of {} (in use): some stay in {}",
                m.profile.display(),
                m.trash.display()
            );
        } else if let Err(e) = remove_emptied(&m.trash) {
            tracing::warn!("removing {}: {e}", m.trash.display());
        }
    }
}

/// Remove trash dir `t` whose moved files went back: only its manifest and directories are
/// left, which is checked file by file.
fn remove_emptied(t: &Path) -> io::Result<()> {
    fn only_dirs(d: &Path, top: bool) -> io::Result<bool> {
        for e in fs::read_dir(d)? {
            let e = e?;
            let ft = e.file_type()?;
            if ft.is_dir() {
                if !only_dirs(&e.path(), false)? {
                    return Ok(false);
                }
            } else if !(top && e.file_name() == PRUNE_MANIFEST) {
                return Ok(false);
            }
        }
        Ok(true)
    }
    match fs::symlink_metadata(t) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    if only_dirs(t, true)? {
        fs::remove_dir_all(t)
    } else {
        Err(io::Error::other("it still holds files"))
    }
}

/// Whether trash dir `t` is a prune's (it holds [`PRUNE_MANIFEST`]). One whose prune was cut
/// short (still pending in the journal) is deleted, not put back: putting files
/// back would write into a live target dir without cargo's locks, while cargo rebuilds a unit
/// whose files are missing.
pub fn is_prune_trash(t: &Path) -> bool {
    fs::symlink_metadata(t.join(PRUNE_MANIFEST)).is_ok_and(|m| m.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);

    fn uid(profile: &str, name: &str, hash: &str) -> UnitId {
        UnitId {
            profile_dir: Path::new(profile).into(),
            name: name.into(),
            hash: hash.into(),
        }
    }

    #[test]
    fn unit_of_path_shapes() {
        let u = |p: &str| unit_of_path(Path::new(p));
        assert_eq!(
            u("/t/debug/deps/libfoo_bar-0123abcd.rlib"),
            Some(uid("/t/debug", "foo_bar", "0123abcd"))
        );
        for ext in ["rmeta", "so", "dylib", "a"] {
            assert_eq!(
                u(&format!("/t/debug/deps/libfoo_bar-0123abcd.{ext}")),
                Some(uid("/t/debug", "foo_bar", "0123abcd")),
                "{ext}"
            );
        }
        assert_eq!(
            u("/t/debug/deps/app-0123abcd"),
            Some(uid("/t/debug", "app", "0123abcd"))
        );
        assert_eq!(
            u("/t/debug/deps/app-0123abcd.d"),
            Some(uid("/t/debug", "app", "0123abcd"))
        );
        assert_eq!(
            u("/t/debug/.fingerprint/foo-bar-0123abcd"),
            Some(uid("/t/debug", "foo-bar", "0123abcd"))
        );
        assert_eq!(
            u("/t/debug/build/foo-0123abcd"),
            Some(uid("/t/debug", "foo", "0123abcd"))
        );
        assert_eq!(
            u("/t/debug/build/foo-0123abcd/out"),
            Some(uid("/t/debug", "foo", "0123abcd"))
        );
        assert_eq!(u("/t/debug/deps/foo"), None);
        assert_eq!(u("/t/debug/deps/libfoo.rlib"), None);
        // An rlib must be `lib`-prefixed; an unknown extension is not a unit's.
        assert_eq!(u("/t/debug/deps/foo-0123abcd.rlib"), None);
        assert_eq!(u("/t/debug/deps/foo-0123abcd.txt"), None);
        // Not hex, or too short.
        assert_eq!(u("/t/debug/deps/libfoo-bar.rlib"), None);
        assert_eq!(u("/t/debug/deps/libfoo-0123.rlib"), None);
        // cargo 1.100's build-dir layout: the unit's dir names it, wherever in it.
        assert_eq!(
            u("/t/debug/build/a-dep/d7f0fdd8ebb64f46/out/libalib-d7f0fdd8ebb64f46.rlib"),
            Some(uid("/t/debug", "a-dep", "d7f0fdd8ebb64f46"))
        );
        assert_eq!(
            u("/t/debug/build/a-dep/40365d2e0c46577b/out"),
            Some(uid("/t/debug", "a-dep", "40365d2e0c46577b"))
        );
        assert_eq!(
            u("/t/aarch64-apple-darwin/release/build/app/294834d43348cdee"),
            Some(uid(
                "/t/aarch64-apple-darwin/release",
                "app",
                "294834d43348cdee"
            ))
        );
        assert_eq!(u("/t/debug/build/app"), None);
        // Anchored: a target dir under a `build/<x>/<hex>` of its own.
        let deep = "/w/build/proj/2024abcd/target/debug";
        assert_eq!(
            u(&format!("{deep}/deps/libfoo-0123abcd0123abcd.rlib")),
            Some(uid(deep, "foo", "0123abcd0123abcd"))
        );
        assert_eq!(
            u(&format!(
                "{deep}/build/a-dep/d7f0fdd8ebb64f46/out/libalib-d7f0fdd8ebb64f46.rlib"
            )),
            Some(uid(deep, "a-dep", "d7f0fdd8ebb64f46"))
        );
        assert_eq!(
            u(&format!("{deep}/.fingerprint/foo-0123abcd0123abcd/lib-foo")),
            Some(uid(deep, "foo", "0123abcd0123abcd"))
        );
        assert_eq!(u(&format!("{deep}/examples/ex")), None);
        assert_eq!(u("/w/build/proj/2024abcd/target"), None);
    }

    #[test]
    fn units_of_compiles_and_out_dirs() {
        let p = Path::new;
        // Build-dir layout: the out dir names the unit, a build script's compile's too.
        assert_eq!(
            unit_of_compile(p("/t/debug/build/app/294834d43348cdee/out"), "app", ""),
            Some(uid("/t/debug", "app", "294834d43348cdee"))
        );
        assert_eq!(
            unit_of_compile(
                p("/t/debug/build/a-dep/aeab97ac92c4715c/out"),
                "build_script_build",
                ""
            ),
            Some(uid("/t/debug", "a-dep", "aeab97ac92c4715c"))
        );
        // Classic: a build script's compile is named by its out dir in `build`.
        assert_eq!(
            unit_of_compile(
                p("/t/debug/build/a-dep-aeab97ac92c4715c"),
                "build_script_build",
                "-aeab97ac92c4715c"
            ),
            Some(uid("/t/debug", "a-dep", "aeab97ac92c4715c"))
        );
        assert_eq!(
            unit_of_compile(
                p("/t/debug/deps"),
                "build_script_build",
                "-aeab97ac92c4715c"
            ),
            None
        );
        // Classic: the crate and its extra filename, in `deps`.
        assert_eq!(
            unit_of_compile(p("/t/debug/deps"), "foo_bar", "-0123abcd0123abcd"),
            Some(uid("/t/debug", "foo_bar", "0123abcd0123abcd"))
        );
        assert_eq!(unit_of_compile(p("/t/debug/deps"), "foo_bar", ""), None);
        assert_eq!(
            unit_of_compile(p("/t/debug/examples"), "x", "-0123abcd"),
            None
        );
        assert_eq!(
            unit_of_out_dir(p("/t/debug/build/a-dep/40365d2e0c46577b/out")),
            Some(uid("/t/debug", "a-dep", "40365d2e0c46577b"))
        );
        assert_eq!(
            unit_of_out_dir(p("/t/debug/build/a-dep-40365d2e0c46577b/out")),
            Some(uid("/t/debug", "a-dep", "40365d2e0c46577b"))
        );
        assert_eq!(unit_of_out_dir(p("/somewhere/out")), None);
        assert_eq!(
            extern_kind(p("/t/debug/deps/libfoo_bar-0123abcd.rlib")).as_deref(),
            Some("lib foo_bar")
        );
        // An `.rmeta` is written by a check and by a pipelined build alike: unsure.
        assert_eq!(
            extern_kind(p("/t/debug/deps/libfoo_bar-0123abcd.rmeta")).as_deref(),
            Some("?lib foo_bar")
        );
        assert_eq!(kind_of("it", false, true, true), "test it");
        assert_eq!(kind_of("app", true, false, true), "bin app");
        assert_eq!(kind_of("alib", false, false, true), "lib alib");
        // `cargo check`, clippy: metadata only.
        assert_eq!(kind_of("alib", false, false, false), "lib-meta alib");
        assert_eq!(kind_of("app", true, false, false), "bin-meta app");
    }

    /// A record at `now - seen_ago` (seen), produced `produced_ago` before `now`.
    fn rec(
        now: SystemTime,
        id: &UnitId,
        kind: &str,
        produced_ago: Duration,
        seen_ago: Option<Duration>,
        build: u64,
        inputs: &[&UnitId],
    ) -> UnitRecord {
        UnitRecord {
            id: id.clone(),
            kind: kind.into(),
            produced: now - produced_ago,
            last_seen: seen_ago.map_or(UNIX_EPOCH, |a| now - a),
            last_referenced: UNIX_EPOCH,
            last_build: build,
            inputs: inputs.iter().map(|i| (*i).clone()).collect(),
            first_build: build,
            target: TARGET_UNKNOWN,
            uses: Vec::new(),
        }
    }

    #[test]
    fn dead_units_rule() {
        let now = SystemTime::now();
        let keep = 7 * DAY;
        let p = "/t/debug";
        // `a`: an old version and the newest; `top` 2 builds them.
        let (a1, a2) = (
            uid(p, "a", "0000000000000001"),
            uid(p, "a", "0000000000000002"),
        );
        let (top1, top2) = (
            uid(p, "top", "0000000000000011"),
            uid(p, "top", "0000000000000012"),
        );
        // Everything old, and a newer build (9) in this profile dir.
        let base = vec![
            rec(now, &a1, "lib a", 40 * DAY, Some(30 * DAY), 1, &[]),
            rec(now, &a2, "lib a", 20 * DAY, Some(10 * DAY), 2, &[]),
            rec(now, &top1, "bin top", 40 * DAY, Some(30 * DAY), 1, &[&a1]),
            rec(now, &top2, "bin top", 20 * DAY, Some(10 * DAY), 2, &[&a2]),
        ];
        let dead = |rs: &[UnitRecord]| {
            let shared: Vec<Arc<UnitRecord>> = rs.iter().cloned().map(Arc::new).collect();
            dead_units(&shared, now, keep)
        };
        // Build 2 is the newest: its units stay; build 1's are dead.
        assert_eq!(dead(&base), vec![a1.clone(), top1.clone()]);

        // (a): an unrecorded unit is never returned (only records are judged).
        let unrecorded = uid(p, "zzz", "00000000deadbeef");
        assert!(!dead(&base).contains(&unrecorded));

        // (b) alone keeps: the newest of its name (and kind) is never dead, however old.
        let mut b = base.clone();
        b.push(rec(
            now,
            &uid(p, "solo", "0000000000000021"),
            "lib solo",
            90 * DAY,
            Some(60 * DAY),
            1,
            &[],
        ));
        assert_eq!(dead(&b), vec![a1.clone(), top1.clone()]);
        // Not while room is short: a program built once goes with the library only it used,
        // unless it was used lately; the newest build stays.
        let (once, a0) = (
            uid(p, "once", "0000000000000031"),
            uid(p, "a0", "0000000000000032"),
        );
        let solo = b[4].id.clone();
        let mut c = b.clone();
        c.push(rec(now, &a0, "lib a0", 40 * DAY, Some(30 * DAY), 1, &[]));
        c.push(rec(
            now,
            &once,
            "bin once",
            40 * DAY,
            Some(30 * DAY),
            1,
            &[&a0],
        ));
        let unused = |rs: &[UnitRecord]| {
            let shared: Vec<Arc<UnitRecord>> = rs.iter().cloned().map(Arc::new).collect();
            unused_units(&shared, now, keep)
        };
        let mut all = vec![a1.clone(), top1.clone(), solo.clone(), a0.clone(), once];
        all.sort();
        assert_eq!(dead(&c), vec![a1.clone(), top1.clone()]);
        assert_eq!(unused(&c), all);
        c[6].last_referenced = now - DAY;
        assert_eq!(unused(&c), vec![a1.clone(), solo, top1.clone()]);
        // A newer unit of another kind (a test of `a`) supersedes nothing.
        let mut b = base.clone();
        b[0].kind = "test a".into();
        assert_eq!(dead(&b), vec![top1.clone()]);

        // (c) alone keeps: referenced, or seen, within the window (top1 still dead: a1 being
        // used does not reach top1).
        let mut c = base.clone();
        c[0].last_referenced = now - 6 * DAY;
        assert_eq!(dead(&c), vec![top1.clone()]);
        let mut c = base.clone();
        c[0].last_seen = now - DAY;
        // Build 2 stays the newest.
        c[1].last_seen = now - Duration::from_secs(3600);
        c[3].last_seen = now - Duration::from_secs(3600);
        assert_eq!(dead(&c), vec![top1.clone()]);

        // (d) alone keeps: reachable from a unit seen within the window...
        let mut d = base.clone();
        let user = uid(p, "user", "0000000000000031");
        d.push(rec(now, &user, "bin user", DAY, Some(DAY), 2, &[&top1]));
        // ...through two edges (user -> top1 -> a1).
        assert_eq!(dead(&d), Vec::<UnitId>::new());
        // ...or from a unit of the newest build, seen 30 days ago.
        let mut d = base.clone();
        for r in &mut d {
            r.last_seen = now - 31 * DAY;
        }
        d[3].last_seen = now - 30 * DAY;
        d[3].last_build = 5;
        d[3].inputs = vec![a1.clone()];
        // top2 is of the newest build (5) and reaches a1; a2 is reachable from nothing and
        // superseded by nothing; top1 is superseded and unreachable.
        assert_eq!(dead(&d), vec![top1.clone()]);

        // Units of another profile dir are judged within their own.
        let q = "/t/release";
        let mut e = base.clone();
        e.push(rec(
            now,
            &uid(q, "a", "0000000000000041"),
            "lib a",
            DAY,
            Some(DAY),
            7,
            &[],
        ));
        assert_eq!(dead(&e), vec![a1.clone(), top1.clone()]);

        // Failing all four: dead.
        let all = dead(&base);
        assert!(all.contains(&a1) && all.contains(&top1));

        // A check (metadata only) never supersedes a build, nor the other way round: `cargo
        // check` after `cargo build`, and `cargo build` after `cargo check`.
        let (am, topm) = (
            uid(p, "a", "00000000000000a1"),
            uid(p, "top", "00000000000000b1"),
        );
        let mut f = base.clone();
        f.truncate(1);
        f.push(rec(
            now,
            &top1,
            "bin top",
            40 * DAY,
            Some(30 * DAY),
            1,
            &[&a1],
        ));
        f.push(rec(
            now,
            &am,
            "lib-meta a",
            20 * DAY,
            Some(10 * DAY),
            2,
            &[],
        ));
        f.push(rec(
            now,
            &topm,
            "bin-meta top",
            20 * DAY,
            Some(10 * DAY),
            2,
            &[&am],
        ));
        assert_eq!(dead(&f), Vec::<UnitId>::new(), "a check pruned a build");
        for r in &mut f {
            r.kind = match r.kind.as_str() {
                "lib a" => "lib-meta a".into(),
                "bin top" => "bin-meta top".into(),
                "lib-meta a" => "lib a".into(),
                _ => "bin top".into(),
            };
        }
        assert_eq!(dead(&f), Vec::<UnitId>::new(), "a build pruned a check");
        // A unit only known from an `.rmeta` neither supersedes nor is superseded.
        let mut g = base.clone();
        g[0].kind = "?lib a".into();
        g[0].last_seen = UNIX_EPOCH;
        assert_eq!(dead(&g), vec![top1.clone()]);
        let mut g = base.clone();
        g[1].kind = "?lib a".into();
        assert_eq!(dead(&g), vec![top1.clone()]);
        // A kept (not superseded) unit keeps its inputs, even when old and of an old build.
        let mut h = base.clone();
        let run1 = uid(p, "a", "00000000000000c1");
        let run2 = uid(p, "a", "00000000000000c2");
        h.push(rec(now, &run1, KIND_RUN, 40 * DAY, None, 0, &[]));
        h.push(rec(now, &run2, KIND_RUN, 20 * DAY, None, 0, &[]));
        h.push(rec(
            now,
            &am,
            "lib-meta a",
            40 * DAY,
            Some(30 * DAY),
            1,
            &[&run1],
        ));
        let got = dead(&h);
        assert!(!got.contains(&run1) && !got.contains(&am), "{got:?}");
    }

    /// What a command built stays in use for as long as the command runs, though cargo asks again
    /// only for what is not fresh, and though a smaller build came after it. What the command has
    /// since built anew goes, as does what no command that ran lately built.
    #[test]
    fn fresh_units_of_a_command_that_ran_lately_are_in_use() {
        const MIN: Duration = Duration::from_secs(60);
        let now = SystemTime::now();
        let id = |name: &str, n: u64| uid("/t/debug", name, &format!("{n:016x}"));
        // `name`, asked for by build `build` of `command` so long ago.
        let one = |name: &str, n: u64, ago: Duration, build: u64, command: u64| {
            let mut r = rec(
                now,
                &id(name, n),
                &format!("test {name}"),
                ago,
                Some(ago),
                build,
                &[],
            );
            r.target = 100 + name.bytes().map(u64::from).sum::<u64>();
            r.uses = vec![Use {
                command,
                build,
                at: now - ago,
            }];
            Arc::new(r)
        };
        let (tests, check, other) = (7, 8, 9);
        let records = [
            one("a", 1, 300 * MIN, 1, tests),
            one("b", 2, 300 * MIN, 1, tests),
            one("b", 3, 20 * MIN, 2, tests),
            one("c", 4, 10 * MIN, 3, check),
            one("d", 5, 300 * MIN, 1, other),
        ];
        let unused = |keep| unused_units(&records, now, keep);
        assert_eq!(unused(30 * MIN), [id("b", 2), id("d", 5)]);
        // The round of tests is long ago too.
        assert_eq!(
            unused(15 * MIN),
            [id("a", 1), id("b", 2), id("b", 3), id("d", 5)]
        );
    }

    /// A build script's run that is kept keeps the script's compile, and so what only the script
    /// was built from: without that cargo makes them all again, and all that is built on them.
    #[test]
    fn a_kept_run_keeps_what_its_build_script_was_built_from() {
        let now = SystemTime::now();
        let (host, cross) = ("/t/debug", "/t/some-triple/debug");
        let old = |id: &UnitId, kind: &str, inputs: &[&UnitId]| {
            Arc::new(rec(now, id, kind, 9 * DAY, Some(9 * DAY), 1, inputs))
        };
        let unused = |records: &[Arc<UnitRecord>]| unused_units(records, now, DAY);
        for profile in [host, cross] {
            let helper = uid(host, "helper", "00000000000000a1");
            let script = uid(host, "sys", "00000000000000a2");
            let run = uid(profile, "sys", "00000000000000a3");
            let sys = uid(profile, "sys", "00000000000000a4");
            let app = uid(profile, "app", "00000000000000a5");
            // Of a package nothing kept runs the script of, and of another target dir.
            let (gone, only) = (
                uid(host, "gone", "00000000000000b1"),
                uid(host, "only", "00000000000000b2"),
            );
            let elsewhere = uid("/u/debug", "sys", "00000000000000b3");
            let mut records = vec![
                old(&helper, "lib helper", &[]),
                old(&script, "bin build_script_build", &[&helper]),
                Arc::new(rec(now, &run, KIND_RUN, 9 * DAY, None, 0, &[])),
                old(&sys, "lib sys", &[&run]),
                old(&only, "lib only", &[]),
                old(&gone, "bin build_script_build", &[&only]),
                old(&elsewhere, "bin build_script_build", &[]),
            ];
            let newest = |id: &UnitId| Arc::new(rec(now, id, "lib x", DAY, Some(DAY / 2), 2, &[]));
            // Each dir has a newer build, which keeps nothing by itself.
            records.push(newest(&uid(host, "x", "00000000000000c1")));
            records.push(newest(&uid("/u/debug", "x", "00000000000000c2")));
            records.push(newest(&uid(cross, "x", "00000000000000c3")));
            let mut all = vec![&helper, &script, &run, &sys, &only, &gone, &elsewhere];
            all.sort();
            assert_eq!(unused(&records).iter().collect::<Vec<_>>(), all);
            records.push(Arc::new(rec(
                now,
                &app,
                "bin app",
                DAY,
                Some(DAY / 2),
                2,
                &[&sys],
            )));
            assert_eq!(unused(&records), vec![gone, only, elsewhere], "{profile}");
        }
    }

    /// A unit goes once every command that asked for it has built with another unit of the same
    /// target since, and nothing left is built from it.
    #[test]
    fn replaced_units_rule() {
        let p = "/t/debug";
        let id = |name: &str, n: u32| uid(p, name, &format!("{n:016x}"));
        // Hour by hour: (unit, kind, target, command, build, inputs).
        type Seen<'a> = (UnitId, &'a str, u64, u64, u64, Vec<(UnitId, String)>);
        let td = tempfile::tempdir().unwrap();
        let start = SystemTime::now() - 10 * DAY;
        let at = |i: usize| start + Duration::from_secs(3600) * (i as u32);
        let replaced = |seen: &[Seen], failed: &[UnitId]| {
            let units = Units::open(&td.path().join("none"));
            for (i, (u, kind, target, command, build, inputs)) in seen.iter().enumerate() {
                units.seen(u.clone(), kind, inputs.clone(), *build, at(i));
                units.asked_for(u, *target, *command, *build, at(i));
            }
            let all = units.list();
            replaced_units(&all, SystemTime::now(), Duration::ZERO, &|u| {
                !failed.contains(u)
            })
        };
        let on = |u: &UnitId, kind: &str| (u.clone(), kind.to_string());
        const DEP: u64 = TARGET_DEPENDENCY;
        // `dep` of a registry, `lib` and `top` of the workspace, `top` with a build script's run.
        let (dep1, lib1, top1, run1) = (id("dep", 1), id("lib", 1), id("top", 1), id("run", 1));
        let (dep2, lib2, top2) = (id("dep", 2), id("lib", 2), id("top", 2));
        let first = vec![
            (dep1.clone(), "lib dep", DEP, 7, 1, vec![]),
            (
                lib1.clone(),
                "lib lib",
                10,
                7,
                1,
                vec![on(&dep1, "lib dep")],
            ),
            (
                top1.clone(),
                "bin top",
                11,
                7,
                1,
                vec![on(&lib1, "lib lib"), on(&run1, KIND_RUN)],
            ),
        ];
        let again = |command: u64| {
            vec![
                (dep2.clone(), "lib dep", DEP, command, 2, vec![]),
                (
                    lib2.clone(),
                    "lib lib",
                    10,
                    command,
                    2,
                    vec![on(&dep2, "lib dep")],
                ),
                (
                    top2.clone(),
                    "bin top",
                    11,
                    command,
                    2,
                    vec![on(&lib2, "lib lib")],
                ),
            ]
        };
        let none: Vec<UnitId> = Vec::new();
        assert_eq!(replaced(&first, &[]), none);
        let mut all = vec![dep1.clone(), lib1.clone(), run1.clone(), top1.clone()];
        all.sort();
        let both = [first.clone(), again(7)].concat();
        assert_eq!(replaced(&both, &[]), all);
        // The new program failed to compile: the old one stays, with all it is built from.
        assert_eq!(replaced(&both, std::slice::from_ref(&top2)), none);
        // By another command: the first still wants its own...
        let other = [first.clone(), again(8)].concat();
        assert_eq!(replaced(&other, &[]), none);
        // ...until it builds its own program from what the other one compiled.
        let top3 = id("top", 3);
        let own = [
            other.clone(),
            vec![(top3, "bin top", 11, 7, 3, vec![on(&lib2, "lib lib")])],
        ]
        .concat();
        assert_eq!(replaced(&own, &[]), all);
        // Another target of the same name (a test, other features) replaces nothing.
        let mut features = both.clone();
        features[5].2 = 12;
        assert_eq!(replaced(&features, &[]), none);
        // Two versions of a dependency in one build: only the changed one's old build goes.
        let (old, new) = (id("dep", 8), id("dep", 9));
        let mut two = both.clone();
        two.insert(0, (old.clone(), "lib dep", DEP, 7, 1, vec![]));
        two[3].5.push(on(&old, "lib dep"));
        two[6].5.push(on(&old, "lib dep"));
        two.push((new, "lib dep", DEP, 7, 2, vec![]));
        assert_eq!(replaced(&two, &[]), all);
        // A build script stays, and what it is built from.
        let (script1, script2) = (id("build_script_build", 1), id("build_script_build", 2));
        let kind = "bin build_script_build";
        let scripts = [
            (dep1.clone(), "lib dep", DEP, 7, 1, vec![]),
            (script1, kind, 20, 7, 1, vec![on(&dep1, "lib dep")]),
            (script2, kind, 20, 7, 2, vec![]),
        ];
        assert_eq!(replaced(&scripts, &[]), none);
        // An unknown command, and a unit asked for by none, tell nothing.
        let mut unknown = both.clone();
        unknown.iter_mut().for_each(|s| s.3 = COMMAND_UNKNOWN);
        assert_eq!(replaced(&unknown, &[]), none);
    }

    /// Commands that pick the same units are one; those that may pick others are not.
    #[test]
    fn commands_are_told_apart_by_the_units_they_pick() {
        let id = |c: &str| {
            let argv: Vec<String> = c.split(' ').map(Into::into).collect();
            command_id(Path::new("/w"), &argv)
        };
        for (a, b) in [
            ("cargo test -p core", "cargo test -p core one_test"),
            ("cargo test one", "cargo test two -- --nocapture"),
            ("cargo build", "cargo build -q -j 4 --message-format=json"),
            ("cargo run -p app", "cargo run -p app serve --features x"),
        ] {
            assert_eq!(id(a), id(b), "{a} | {b}");
        }
        for (a, b) in [
            ("cargo build", "cargo check"),
            ("cargo build -p a", "cargo build -p b"),
            ("cargo test --features a", "cargo test --features b"),
            ("cargo test --new-flag a", "cargo test --new-flag b"),
            ("cargo rustc -- -Cx", "cargo rustc -- -Cy"),
            ("cargo build", "cargo build --release"),
        ] {
            assert_ne!(id(a), id(b), "{a} | {b}");
        }
        let argv = ["cargo".to_string(), "build".to_string()];
        assert_ne!(
            command_id(Path::new("/w"), &argv),
            command_id(Path::new("/x"), &argv)
        );
    }

    /// What asked for a unit is saved with it; a file of before that is read without.
    #[test]
    fn uses_are_saved() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(UNITS_FILE);
        let units = Units::open(&path);
        let a = uid("/t/debug", "a", "0000000000000021");
        let now = from_ms(to_ms(SystemTime::now()));
        units.seen(a.clone(), "lib a", vec![], 3, now);
        units.asked_for(&a, 40, 7, 3, now);
        units.save_at_exit();
        let r = Units::open(&path).list().remove(0);
        assert_eq!((r.first_build, r.target), (3, 40));
        let used = Use {
            command: 7,
            build: 3,
            at: now,
        };
        assert_eq!(r.uses, [used]);
        let mut b = fs::read(&path).unwrap();
        let (_, uses) = postcard::take_from_bytes::<SavedUnits>(&b[1..]).unwrap();
        let end = b.len() - uses.len();
        b.truncate(end);
        b[0] = UNITS_FORMAT_NO_USES;
        fs::write(&path, b).unwrap();
        let r = Units::open(&path).list().remove(0);
        assert_eq!((r.id.clone(), r.last_seen, r.uses.len()), (a, now, 0));
    }

    /// A unit's kind and inputs follow its last sighting; a referenced input gets a record.
    #[test]
    fn units_record_seen_and_referenced() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(UNITS_FILE);
        let now = SystemTime::now();
        let units = Units::open(&path);
        let (top, run) = (
            uid("/t/debug", "top", "0000000000000011"),
            uid("/t/debug", "top", "0000000000000012"),
        );
        units.seen(
            top.clone(),
            "lib top",
            vec![(run.clone(), KIND_RUN.into())],
            3,
            now,
        );
        let all = units.list();
        assert_eq!(all.len(), 2);
        // One copy of the profile dir for both.
        assert!(Arc::ptr_eq(&all[0].id.profile_dir, &all[1].id.profile_dir));
        let t = all.iter().find(|r| r.id == top).unwrap();
        assert_eq!(
            (t.kind.as_str(), t.last_build, t.inputs.clone()),
            ("lib top", 3, vec![run.clone()])
        );
        let r = all.iter().find(|r| r.id == run).unwrap();
        assert_eq!(
            (r.kind.as_str(), r.last_seen, r.last_referenced),
            (KIND_RUN, UNIX_EPOCH, now)
        );
        // Saved at exit and read again whole.
        units.save_at_exit();
        let again = Units::open(&path);
        assert_eq!(again.list().len(), 2);
        // Forgotten by unit, and by target dir.
        again.forget(std::slice::from_ref(&run));
        assert_eq!(again.list().len(), 1);
        again.forget_dir(Path::new("/t"));
        assert!(again.list().is_empty());
        // An unsure kind (named by an `.rmeta`) gives way to a sure one, never the other way.
        let k = Units::open(&td.path().join("k"));
        let a = uid("/t/debug", "a", "0000000000000021");
        k.referenced(&a, "?lib a", now);
        k.referenced(&a, "lib a", now);
        k.referenced(&a, "?lib a", now);
        assert_eq!(k.list()[0].kind, "lib a");
        // A request only changes memory: nothing is written until a save.
        k.seen(top.clone(), "lib top", vec![], 3, now);
        assert!(!td.path().join("k").exists(), "written from a request");
        k.save_if_due();
        assert!(td.path().join("k").exists());
        // A file not saved at exit: the records used shortly before it was written count as
        // referenced lately; one idle for long keeps its times.
        let upath = td.path().join("u");
        let unclean = Units::open(&upath);
        unclean.seen(top.clone(), "lib top", vec![], 3, now - 30 * DAY);
        unclean.seen(
            run.clone(),
            KIND_RUN,
            vec![],
            3,
            now - Duration::from_secs(60),
        );
        unclean.save_if_due();
        let reread = Units::open(&upath);
        let t = reread.list().into_iter().find(|r| r.id == top).unwrap();
        assert!(t.last_referenced < now - 29 * DAY, "{t:?}");
        let r = reread.list().into_iter().find(|r| r.id == run).unwrap();
        assert!(r.last_referenced > now - Duration::from_secs(30), "{r:?}");
    }

    /// A cargo-looking target dir with a classic profile dir and a build-dir layout one.
    fn target(root: &Path) -> PathBuf {
        let t = root.join("t");
        fs::create_dir_all(t.join("debug/deps")).unwrap();
        fs::create_dir_all(t.join("debug/.fingerprint")).unwrap();
        fs::write(
            t.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
        fs::write(t.join("debug/.cargo-lock"), "").unwrap();
        t
    }

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unit_paths_are_the_units_and_nothing_else() {
        let td = tempfile::tempdir().unwrap();
        let t = target(td.path());
        let d = t.join("debug");
        let h = "0123abcd0123abcd";
        for f in [
            format!("deps/libfoo_bar-{h}.rlib"),
            format!("deps/libfoo_bar-{h}.rmeta"),
            format!("deps/foo_bar-{h}.d"),
            format!(".fingerprint/foo-bar-{h}/lib-foo_bar"),
            format!(".fingerprint/foo-bar-{h}/lib-foo_bar.json"),
            // Another unit of the same crate, and an unrelated one.
            "deps/libfoo_bar-ffffffffffffffff.rlib".to_string(),
            ".fingerprint/foo-bar-ffffffffffffffff/lib-foo_bar".to_string(),
            format!("deps/libother-{h}0.rlib"),
            // A build script's run dir and its compile dir.
            "build/foo-bar-1111111111111111/output".to_string(),
            "build/foo-bar-1111111111111111/out/gen.rs".to_string(),
            "build/foo-bar-2222222222222222/build-script-build".to_string(),
            "build/foo-bar-5555555555555555/build_script_main-5555555555555555".to_string(),
            // The build-dir layout.
            "build/app/3333333333333333/out/app".to_string(),
            "build/app/3333333333333333/fingerprint/bin-app".to_string(),
            "build/app/4444444444444444/out/build_script_build".to_string(),
            "build/app/4444444444444444/fingerprint/build-script-build-script-build".to_string(),
        ] {
            touch(&d.join(f));
        }
        let profile = d.to_str().unwrap();
        let dead = [
            uid(profile, "foo_bar", h),
            uid(profile, "foo-bar", "1111111111111111"),
            uid(profile, "foo-bar", "2222222222222222"),
            uid(profile, "foo-bar", "5555555555555555"),
            uid(profile, "app", "3333333333333333"),
            uid(profile, "app", "4444444444444444"),
            // Outside the target dir: never.
            uid("/elsewhere/debug", "foo_bar", h),
        ];
        let (paths, with_files) = unit_paths_told(&t, &dead);
        assert_eq!(
            with_files,
            [true, true, false, false, true, false, false],
            "the build script compiles have none"
        );
        let got: Vec<String> = paths
            .into_iter()
            .map(|(p, rel)| {
                assert_eq!(p, d);
                rel.display().to_string()
            })
            .collect();
        assert_eq!(
            got,
            [
                format!(".fingerprint/foo-bar-{h}"),
                "build/app/3333333333333333".to_string(),
                "build/foo-bar-1111111111111111".to_string(),
                format!("deps/foo_bar-{h}.d"),
                format!("deps/libfoo_bar-{h}.rlib"),
                format!("deps/libfoo_bar-{h}.rmeta"),
            ]
        );
    }

    /// Hold an exclusive `flock` on `p`, as a building cargo does.
    fn hold(p: &Path) -> fs::File {
        let f = fs::File::options().read(true).write(true).open(p).unwrap();
        // SAFETY: flock on a descriptor we own.
        assert_eq!(crate::sys::flock_rc(&f, crate::sys::LOCK_EX), 0);
        f
    }

    #[cfg(unix)]
    #[test]
    fn prune_moves_dead_units_to_trash_under_the_locks() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor::TrashJournal::open(&td.path().join("trash"));
        let t = target(td.path());
        let d = t.join("debug");
        let (old, new) = ("0123abcd0123abcd", "fedcba98fedcba98");
        for h in [old, new] {
            touch(&d.join(format!("deps/liba-{h}.rlib")));
            touch(&d.join(format!(".fingerprint/a-{h}/lib-a")));
        }
        let dead = [uid(d.to_str().unwrap(), "a", old)];
        // A held cargo lock: nothing moves.
        let held = hold(&d.join(".cargo-lock"));
        assert_eq!(prune(&t, &dead, &j.lock().unwrap()).unwrap(), None);
        assert!(d.join(format!("deps/liba-{old}.rlib")).is_file());
        assert!(j.list().is_empty());
        drop(held);
        // Released: moved into one journaled trash dir, ready; the newer unit untouched.
        let deadline = Instant::now() + Duration::from_secs(30);
        let bytes = loop {
            // Another test's fork may share a lock's descriptor for a moment.
            match prune(&t, &dead, &j.lock().unwrap()).unwrap() {
                Some(b) => break b,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                None => panic!("never pruned"),
            }
        };
        // Two 1-byte files: what deleting them frees, their blocks where those can be told.
        assert!((2..=2 * 65_536).contains(&bytes), "{bytes}");
        assert!(!d.join(format!("deps/liba-{old}.rlib")).exists());
        assert!(!d.join(format!(".fingerprint/a-{old}")).exists());
        assert!(d.join(format!("deps/liba-{new}.rlib")).is_file());
        assert!(d.join(format!(".fingerprint/a-{new}/lib-a")).is_file());
        let trash = j.list();
        assert_eq!(trash.len(), 1, "{trash:?}");
        assert!(trash[0].join(format!("deps/liba-{old}.rlib")).is_file());
        assert_eq!(j.empty(), 1);
        assert!(!trash[0].exists());
    }

    /// A build in one profile dir keeps nothing of another: what is dead there goes, and the busy
    /// one is told, with the locks to wait for. `gone` hears of a profile dir while its locks are
    /// held still.
    #[cfg(unix)]
    #[test]
    fn a_profile_dir_in_use_leaves_the_others_to_be_pruned() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor::TrashJournal::open(&td.path().join("trash"));
        let t = target(td.path());
        let (debug, release) = (t.join("debug"), t.join("release"));
        touch(&release.join(".cargo-lock"));
        let h = "0123abcd0123abcd";
        let dead: Vec<UnitId> = [&debug, &release]
            .map(|d| {
                touch(&d.join(format!("deps/liba-{h}.rlib")));
                uid(d.to_str().unwrap(), "a", h)
            })
            .to_vec();
        let paths = unit_paths(&t, &dead);
        let _building = hold(&release.join(".cargo-lock"));
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut gone = Vec::new();
        let done = loop {
            let done = prune_paths(&t, &paths, &[], &j.lock().unwrap(), &mut |p| {
                let f = fs::File::open(p.join(".cargo-lock")).unwrap();
                let op = crate::sys::LOCK_EX | crate::sys::LOCK_NB;
                assert!(crate::sys::flock(&f, op).is_err(), "its lock was let go");
                gone.push(p.to_path_buf());
            })
            .unwrap();
            // Another test's fork may share a lock's descriptor for a moment.
            if !done.busy.contains_key(&debug) {
                break done;
            }
            assert!(Instant::now() < deadline, "never pruned");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(gone, std::slice::from_ref(&debug));
        assert!(!debug.join(format!("deps/liba-{h}.rlib")).exists());
        assert!(release.join(format!("deps/liba-{h}.rlib")).is_file());
        let busy = BTreeMap::from([(release.clone(), vec![release.join(".cargo-lock")])]);
        assert_eq!(done.busy, busy);
    }

    /// A run holds its pool slot's lease to its end, also while `cargo test` starts what it has
    /// built and holds no lock of cargo's: nothing goes from the slot until then.
    #[cfg(unix)]
    #[test]
    fn nothing_goes_from_a_pool_slot_a_run_has() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor::TrashJournal::open(&td.path().join("trash"));
        let t = td.path().join("slot-0");
        fs::rename(target(td.path()), &t).unwrap();
        let lease = td.path().join("slot-0.lock");
        fs::write(&lease, "").unwrap();
        let d = t.join("debug");
        let old = "0123abcd0123abcd";
        let program = d.join(format!("deps/a-{old}"));
        touch(&program);
        touch(&d.join(format!(".fingerprint/a-{old}/test-lib-a")));
        let dead = [uid(d.to_str().unwrap(), "a", old)];
        let run = hold(&lease);
        assert_eq!(prune(&t, &dead, &j.lock().unwrap()).unwrap(), None);
        assert!(program.is_file());
        drop(run);
        let deadline = Instant::now() + Duration::from_secs(30);
        // Another test's fork may share a lock's descriptor for a moment.
        while prune(&t, &dead, &j.lock().unwrap()).unwrap().is_none() {
            assert!(Instant::now() < deadline, "never pruned");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!program.exists());
        // The slot is free for the next run at once.
        assert!(janitor::slot_lease(&t).is_some());
    }

    /// A prune counts what deleting its files frees, not their sizes: a file
    /// restored from the store as a clone shares its blocks with the blob and frees almost
    /// nothing (APFS; elsewhere sizes are all that can be told).
    #[cfg(target_os = "macos")]
    #[test]
    fn prune_counts_bytes_freed_not_apparent() {
        const LEN: u64 = 1 << 20;
        let td = tempfile::tempdir().unwrap();
        let j = janitor::TrashJournal::open(&td.path().join("trash"));
        let t = target(td.path());
        let d = t.join("debug");
        let (old, new) = ("0123abcd0123abcd", "fedcba98fedcba98");
        let blob = td.path().join("blob");
        fs::write(&blob, vec![5u8; LEN as usize]).unwrap();
        let rlib = d.join(format!("deps/liba-{old}.rlib"));
        if crate::fsutil::clone_file_raw(&blob, &rlib).is_err() {
            eprintln!("no clones on this volume: skipped");
            return;
        }
        touch(&d.join(format!("deps/liba-{new}.rlib")));
        for p in [&blob, &rlib] {
            fs::File::open(p).unwrap().sync_all().unwrap();
        }
        let dead = [uid(d.to_str().unwrap(), "a", old)];
        let deadline = Instant::now() + Duration::from_secs(30);
        let bytes = loop {
            match prune(&t, &dead, &j.lock().unwrap()).unwrap() {
                Some(b) => break b,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                None => panic!("never pruned"),
            }
        };
        assert!(!rlib.exists());
        assert!(
            bytes < LEN / 10,
            "a clone of a blob counted as {bytes} bytes freed"
        );
    }

    /// A prune cut short (pending in the journal) is deleted by the next `empty`, never put
    /// back: nothing is written into the target dir.
    #[test]
    fn pending_prune_is_deleted() {
        let td = tempfile::tempdir().unwrap();
        let j = janitor::TrashJournal::open(&td.path().join("trash"));
        let t = target(td.path());
        let d = t.join("debug");
        let h = "0123abcd0123abcd";
        touch(&d.join(format!("deps/liba-{h}.rlib")));
        touch(&d.join(format!("deps/liba-{h}.rmeta")));
        let rels = [
            PathBuf::from(format!("deps/liba-{h}.rlib")),
            PathBuf::from(format!("deps/liba-{h}.rmeta")),
        ];
        let refs: Vec<&Path> = rels.iter().map(PathBuf::as_path).collect();
        let m = move_into_trash(&d, &refs, &j.lock().unwrap()).unwrap();
        assert!(!d.join(&rels[0]).exists());
        assert!(is_prune_trash(&m.trash));
        // cargo rebuilt one meanwhile: its fresh file stays as cargo wrote it.
        fs::write(d.join(&rels[1]), b"fresh").unwrap();
        assert_eq!(j.list(), vec![m.trash.clone()]);
        assert_eq!(j.empty(), 1);
        assert!(!d.join(&rels[0]).exists(), "put back");
        assert_eq!(fs::read(d.join(&rels[1])).unwrap(), b"fresh");
        assert!(!m.trash.exists());
        assert!(j.list().is_empty());
        // A reclaim's pending trash (no manifest) is still put back whole.
        let r = t.join("debug.mmrc-trash-9");
        assert!(!is_prune_trash(&r));
    }

    /// The units file at the scale of many agents: 100k records over 50 profile dirs, 8 inputs
    /// each. Prints its size and save time and bounds both loosely.
    #[test]
    fn units_file_at_scale() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(UNITS_FILE);
        let units = Units::open(&path);
        let now = SystemTime::now();
        let id = |n: usize| {
            uid(
                &format!("/Users/someone/agents/worktree-{:02}/target/debug", n % 50),
                &format!("crate_{}", n % 2000),
                &format!("{:016x}", (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)),
            )
        };
        const N: usize = 100_000;
        for n in 0..N {
            let inputs = (1..=8)
                .map(|k| (id((n + k * 97) % N), "lib x".to_string()))
                .collect();
            units.seen(id(n), "lib crate", inputs, 1, now);
        }
        // What a save holds the requests' lock for: one pointer per record.
        let t = Instant::now();
        let snapshot = units.list();
        eprintln!(
            "snapshot of {} records in {:?}",
            snapshot.len(),
            t.elapsed()
        );
        assert_eq!(snapshot.len(), N);
        drop(snapshot);
        let t = Instant::now();
        units.save_at_exit();
        let took = t.elapsed();
        let size = fs::metadata(&path).unwrap().len();
        eprintln!(
            "units file: {N} records, {size} bytes ({} per record), saved in {took:?}",
            size / N as u64
        );
        assert!(size < 16 << 20, "{size} bytes");
        let t = Instant::now();
        let again = Units::open(&path);
        eprintln!("read back in {:?}", t.elapsed());
        assert_eq!(again.list().len(), N);
        let one = again.list().into_iter().find(|r| r.id == id(7)).unwrap();
        assert_eq!(one.inputs.len(), 8);
    }

    #[test]
    fn stale_incremental_dirs_only() {
        let td = tempfile::tempdir().unwrap();
        let t = target(td.path());
        let d = t.join("debug");
        touch(&d.join("incremental/app-16mo1dbviimdo/s-hp6g9ktgez-1i8n1kx/x.bin"));
        touch(&d.join("incremental/alib-1xuhuxn4mnunq/s-hp6gap8lum-1h9p6ey.lock"));
        touch(&d.join("incremental/notes.txt"));
        let cutoff = SystemTime::now() + Duration::from_secs(60);
        assert_eq!(
            stale_incremental(&t, cutoff),
            vec![
                (d.clone(), PathBuf::from("incremental/alib-1xuhuxn4mnunq")),
                (d.clone(), PathBuf::from("incremental/app-16mo1dbviimdo")),
            ]
        );
        assert!(stale_incremental(&t, SystemTime::now() - DAY).is_empty());
        // One file changed lately, deep in it, keeps a crate's.
        let x = d.join("incremental/app-16mo1dbviimdo/s-hp6g9ktgez-1i8n1kx/x.bin");
        let f = fs::File::options().write(true).open(x).unwrap();
        f.set_modified(cutoff + DAY).unwrap();
        let alib = PathBuf::from("incremental/alib-1xuhuxn4mnunq");
        assert_eq!(stale_incremental(&t, cutoff), vec![(d.clone(), alib)]);
    }
}
