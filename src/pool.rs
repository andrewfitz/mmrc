//! Target-dir pool: `mmrc cargo <args...>` leases a warm, reusable
//! target dir per checkout so concurrent cargo runs never share a target-dir lock.

use crate::config::Config;
use crate::fetch::{Net, Overlay};
use crate::fsutil::dir_size;
use crate::owndir::OwnDir;
#[cfg(unix)]
use signal_hook::iterator::Signals;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// A held exclusive lock on a slot, and the shared lock on its pool base ([`BASE_LOCK`]);
/// released when dropped (fd close).
struct Lease {
    _lock: File,
    _base: File,
    dir: PathBuf,
    last_used: PathBuf,
    /// Its slot's number.
    index: usize,
}

/// A checkout's pool grows past its `pool_size` slots, up to this many times that, while every
/// slot is held: a run builds in a slot of its own (crates the cache has are restored) instead
/// of waiting for one. Slots past `pool_size` go unused once builds stop contending, and are
/// reclaimed as any idle slot. Each may take tens of GiB, and none goes while it is held.
const GROW_FACTOR: usize = 2;

/// A pool does not grow while less than this share (percent) of its drive is free.
const GROW_FREE_PERCENT: u64 = 10;

/// How long a run waits for one of the first `pool_size` slots (warm ones) to free before it
/// takes one past them.
const GROW_AFTER: Duration = Duration::from_secs(3);

/// The most slots a pool of `k` grows to.
fn grown(k: usize) -> usize {
    k.max(1).saturating_mul(GROW_FACTOR)
}

/// The most slots a pool of `k` may have now, on a drive of `space` (total and free bytes, if
/// known): [`grown`], or `k` while the drive is low.
fn most(k: usize, space: Option<(u64, u64)>) -> usize {
    match space {
        Some((total, free)) if free < total / 100 * GROW_FREE_PERCENT => k.max(1),
        _ => grown(k),
    }
}

/// A drive with less than this share (percent) free is nearly full.
const NEARLY_FULL_PERCENT: u64 = 5;

/// The longest a run waits for its turn on a low drive: programs that never end (`cargo run` of
/// a server) may hold every slot that counts.
const TURN_WAIT: Duration = Duration::from_secs(10 * 60);

/// The most slots all checkouts together may hold for another run to start, on a drive of
/// `space`, with pools of `k`: no slot goes while it is held, nor what the cache shares with it,
/// so on a low drive the held ones are what fills it. `None`: any number.
fn most_held(k: usize, space: Option<(u64, u64)>) -> Option<usize> {
    let (total, free) = space?;
    let below = |percent| free < total / 100 * percent;
    if below(NEARLY_FULL_PERCENT) {
        Some(k.max(1))
    } else if below(GROW_FREE_PERCENT) {
        Some(grown(k))
    } else {
        None
    }
}

/// The slots runs hold now, of every pool under `pool_root`.
fn slots_held(pool_root: &Path) -> usize {
    (std::fs::read_dir(pool_root).into_iter().flatten().flatten())
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| {
            let base = e.path();
            (slot_numbers(&base).into_iter())
                .filter(|i| base.join(format!("slot-{i}")).is_dir())
                .filter(|i| held(&base.join(format!("slot-{i}.lock"))))
                .count()
        })
        .sum()
}

/// Wait, at most `most_wait`, until fewer slots are held under `pool_root` than its drive has
/// room for ([`most_held`] of `space()`). One run at a time goes on, so those that wait don't
/// all take the one slot let go: the turn is kept until what this returns is dropped.
fn wait_turn(
    pool_root: &Path,
    k: usize,
    most_wait: Duration,
    space: &dyn Fn() -> Option<(u64, u64)>,
    notices: &dyn Fn(u64, u32) -> crate::notice::Waiting,
) -> Option<File> {
    most_held(k, space())?;
    let started = Instant::now();
    let turn = open_lock(&pool_root.join(".turn.lock")).ok()?;
    let mut mine = false;
    let mut waiting = None;
    let mut pause = Duration::from_millis(50);
    loop {
        let now = space();
        let most = most_held(k, now)?;
        mine = mine || flock(&turn, crate::sys::LOCK_EX | crate::sys::LOCK_NB);
        if mine && slots_held(pool_root) < most {
            return Some(turn);
        }
        if started.elapsed() >= most_wait {
            return None;
        }
        waiting.get_or_insert_with(|| {
            notices(
                now.map_or(0, |(_, free)| free),
                u32::try_from(most).unwrap_or(u32::MAX),
            )
        });
        std::thread::sleep(pause);
        pause = (pause * 2).min(RESCAN_MAX);
    }
}

pub(crate) fn flock(f: &File, op: libc::c_int) -> bool {
    loop {
        match crate::sys::flock(f, op) {
            Ok(()) => return true,
            Err(e) if e.kind() != std::io::ErrorKind::Interrupted => return false,
            Err(_) => {}
        }
    }
}

/// Open the lock file. Rust opens with O_CLOEXEC, so cargo never inherits it.
pub(crate) fn open_lock(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

fn touch(path: &Path) {
    if let Ok(f) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
    {
        let _ = f.set_modified(SystemTime::now());
    }
}

/// The cargo to run: the cargo shim's real cargo, else `CARGO`, else the first on `PATH` that is
/// not mmrc's shim. Never the shim: it would take this run for a nested one and put the real
/// `CARGO_HOME` back in place of its overlay ([`restore_real_cargo_home`]).
pub(crate) fn cargo_bin() -> OsString {
    std::env::var_os(crate::cli::cargo::REAL_CARGO_ENV)
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("CARGO").filter(|v| !v.is_empty()))
        .or_else(|| crate::cli::cargo::real_on_path().map(PathBuf::into_os_string))
        .unwrap_or_else(|| "cargo".into())
}

/// The slot a pooled run builds in: the target dir of the programs it runs
/// ([`crate::cli::run`]), and what [`target_dir_asked`] knows the pool's `CARGO_TARGET_DIR` by.
pub(crate) const SLOT_ENV: &str = "MMRC_POOL_SLOT";

/// The user's own `CARGO_TARGET_DIR` in a pooled run ([`SLOT_ENV`]), if set.
const ASKED_TARGET_DIR_ENV: &str = "MMRC_ASKED_TARGET_DIR";

/// The variables that say where a cargo builds and that a build script has from mmrc, not from
/// the user, each with the user's own value (`None`: unset). Read with `getenv`.
pub(crate) fn target_dir_asked(
    getenv: impl Fn(&str) -> Option<OsString>,
) -> Vec<(&'static str, Option<OsString>)> {
    let ours = |var: &str, slot: &str| getenv(var).is_some_and(|v| getenv(slot) == Some(v));
    let mut out = Vec::new();
    if ours("CARGO_TARGET_DIR", SLOT_ENV) {
        out.push(("CARGO_TARGET_DIR", getenv(ASKED_TARGET_DIR_ENV)));
    }
    // Only ever set where the user has none.
    use crate::cli::run::{BUILD_DIR_ENV, RUN_BUILD_DIR_ENV};
    if ours(BUILD_DIR_ENV, RUN_BUILD_DIR_ENV) {
        out.push((BUILD_DIR_ENV, None));
    }
    out
}

/// Value of `--flag X` / `--flag=X` among cargo's own arguments ([`crate::fetch::own`]).
pub(crate) fn flag_value(args: &[OsString], long: &str) -> Option<OsString> {
    let mut it = crate::fetch::own(args).iter();
    while let Some(a) = it.next() {
        let Some(s) = a.to_str() else { continue };
        if s == long {
            return it.next().cloned();
        }
        if let Some(v) = s.strip_prefix(&format!("{long}=")) {
            return Some(v.into());
        }
    }
    None
}

/// The manifest `args` name: `--manifest-path X`, or its short `-m X`, `-mX` (cargo 1.100).
pub(crate) fn manifest_arg(args: &[OsString]) -> Option<OsString> {
    flag_value(args, "--manifest-path").or_else(|| {
        let own = crate::fetch::own(args);
        let (sub, _) = crate::fetch::subcommand(own)?;
        let mut it = own[sub + 1..].iter();
        let short = it.find_map(|a| a.to_str()?.strip_prefix("-m"))?;
        match short.strip_prefix('=').unwrap_or(short) {
            "" => it.next().cloned(),
            path => Some(path.into()),
        }
    })
}

/// The dir cargo runs in: the cwd, or `-C dir` relative to it, read as the cargo shim reads it
/// ([`crate::cli::cargo::directory_arg`]: `-C dir`, `-Cdir`, `--directory dir`,
/// `--directory=dir`, before the subcommand), so the pool, the fetch pre-check and the shim
/// all name the same workspace.
pub(crate) fn run_dir(args: &[OsString]) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match crate::cli::cargo::directory_arg(args) {
        Some(d) => cwd.join(d),
        None => cwd,
    }
}

/// Workspace root of the checkout containing the cwd (`None`: not in a project).
/// Honours `--manifest-path` and `-C dir`.
fn workspace_root(args: &[OsString]) -> Option<PathBuf> {
    let cwd = run_dir(args);
    let mut cmd = Command::new(cargo_bin());
    cmd.args(["locate-project", "--workspace", "--message-format", "plain"]);
    if let Some(m) = manifest_arg(args) {
        cmd.arg("--manifest-path").arg(m);
    }
    let out = cmd.current_dir(&cwd).output();
    let root = out
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            let p = PathBuf::from(s.trim());
            p.parent().map(Path::to_path_buf)
        })
        .filter(|p| !p.as_os_str().is_empty())?;
    Some(root.canonicalize().unwrap_or(root))
}

fn checkout_dir(pool_root: &Path, root: &Path) -> PathBuf {
    let h = blake3::hash(root.as_os_str().as_encoded_bytes());
    let hex: String = h.as_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    pool_root.join(hex)
}

/// A pool base's own lock file (`<base>/pool.lock`): every lease holds it shared for as long as
/// it holds its slot, or waits for one ([`hold_base`]); [`reclaim_stale`] removes a base only
/// while it holds it exclusively. It is never unlinked: it goes with its base, renamed away.
pub(crate) const BASE_LOCK: &str = "pool.lock";

/// How long a lease waits for a pool base that a reclaim holds ([`hold_base`]): a reclaim holds
/// it only to check the base and rename it away, so this is reached only if that process is
/// stopped; the run then goes without a pool.
const BASE_WAIT: Duration = Duration::from_secs(10);

/// Whether open file `f` is still the file at `path` (a reclaim renames a base away, so a lock
/// taken through its old path names a file no longer there).
pub(crate) fn still_at(f: &File, path: &Path) -> bool {
    match (crate::sys::fs::file_id_of(f), crate::sys::fs::file_id(path)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Hold pool base `base` (made if missing) shared ([`BASE_LOCK`]), so no reclaim removes it
/// meanwhile. A lock taken on a base a reclaim renamed away meanwhile is let go and the base,
/// made again, is taken instead. `Err` after [`BASE_WAIT`] (a reclaim holds it), or if the
/// base can't be made or locked (a file system without locks).
fn hold_base(base: &Path) -> std::io::Result<File> {
    use std::io::ErrorKind::{Interrupted, NotFound, WouldBlock};
    let started = std::time::Instant::now();
    let path = base.join(BASE_LOCK);
    loop {
        // Private to the user, as in the state dir, wherever the pools are.
        crate::sys::fs::create_private(base)?;
        let locked = open_lock(&path).and_then(|f| {
            crate::sys::flock(&f, crate::sys::LOCK_SH | crate::sys::LOCK_NB).map(|()| f)
        });
        match locked {
            Ok(f) if still_at(&f, &path) => return Ok(f),
            // Renamed away meanwhile: the base is made again.
            Ok(_) => {}
            // The same, or held exclusively.
            Err(e) if matches!(e.kind(), NotFound | WouldBlock | Interrupted) => {}
            Err(e) => return Err(e),
        }
        if started.elapsed() >= BASE_WAIT {
            return Err(std::io::Error::other(format!(
                "{} is held by `mmrc clean`",
                base.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A slot of pool base `base` of `k` slots, leased: one of them that frees within
/// [`GROW_AFTER`], else one past them free now (the pool grows, up to `max`), else whichever
/// of all of those frees first.
fn lease(
    base: &Path,
    k: usize,
    max: usize,
    notices: &dyn Fn(u32) -> crate::notice::Waiting,
) -> std::io::Result<Lease> {
    lease_within(base, k, max, GROW_AFTER, notices)
}

/// [`lease`] in a pool of `k` slots that grows to `max`, after `grow_after`.
fn lease_within(
    base: &Path,
    k: usize,
    max: usize,
    grow_after: Duration,
    notices: &dyn Fn(u32) -> crate::notice::Waiting,
) -> std::io::Result<Lease> {
    lease_or_none(base, k, max, grow_after, Some(notices))?
        .ok_or_else(|| std::io::Error::other("no pool slot"))
}

/// [`lease_within`]; without `notices`, `None` instead of the wait once `max` slots are held.
fn lease_or_none(
    base: &Path,
    k: usize,
    max: usize,
    grow_after: Duration,
    notices: Option<&dyn Fn(u32) -> crate::notice::Waiting>,
) -> std::io::Result<Option<Lease>> {
    let held = hold_base(base)?;
    let lock_path = |i: usize| base.join(format!("slot-{i}.lock"));
    let make = |i: usize, f: File| -> std::io::Result<Lease> {
        let dir = base.join(format!("slot-{i}"));
        std::fs::create_dir_all(&dir)?;
        Ok(Lease {
            _lock: f,
            _base: held,
            dir,
            last_used: base.join(format!("slot-{i}.last-used")),
            index: i,
        })
    };
    let open = |i: usize| open_lock(&lock_path(i));
    let (k, max) = (k.max(1), max.max(k.max(1)));
    // A warm slot that frees soon, else a slot past them free now.
    let warm = lock_first_free(k, 0, &open, grow_after, &mut |_| {}, Some(grow_after));
    let free_past = || {
        (k..max).find_map(|i| {
            let f = open(i).ok()?;
            flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB).then_some((i, f))
        })
    };
    // Said as a notice once a wait lasts (notice.rs's cadence), with a closing line.
    let mut waiting = None;
    let got = match warm {
        Ok(Wait::GaveUp) => match (free_past(), notices) {
            (Some((i, f)), _) => Ok(Wait::Got(i, f)),
            (None, None) => Ok(Wait::GaveUp),
            (None, Some(notices)) => lock_first_free(
                max,
                0,
                &open,
                Duration::ZERO,
                &mut |_| waiting = Some(notices(u32::try_from(max).unwrap_or(u32::MAX))),
                None,
            ),
        },
        other => other,
    };
    match got {
        Ok(Wait::Got(i, f)) => {
            drop(waiting);
            let lease = make(i, f)?;
            // Taken now: a slot's last use is also when its current lease began.
            touch(&lease.last_used);
            Ok(Some(lease))
        }
        Ok(Wait::GaveUp) => Ok(None),
        Err(e) => Err(failed(waiting, e)),
    }
}

/// Whichever is free first: a slot of pool base `base` ([`try_lease`]), or `own`, claimed for
/// this process (`None`).
fn lease_or_own(
    base: &Path,
    max: usize,
    own: &OwnDir,
    state_dir: &Path,
    notices: &dyn Fn(u32) -> crate::notice::Waiting,
) -> Option<Lease> {
    let mut waiting = None;
    let mut pause = Duration::from_millis(10);
    loop {
        if let Some(l) = try_lease(base, max) {
            return Some(l);
        }
        if own.claim(state_dir) {
            return None;
        }
        waiting.get_or_insert_with(|| notices(u32::try_from(max).unwrap_or(u32::MAX)));
        std::thread::sleep(pause);
        pause = (pause * 2).min(RESCAN_MAX);
    }
}

/// A slot of pool base `base` (of at most `max`) that is free now, leased;
/// `None` if every one is held (or the base can't be had).
fn try_lease(base: &Path, max: usize) -> Option<Lease> {
    let held = hold_base(base).ok()?;
    let (i, f) = (0..max).find_map(|i| {
        let f = open_lock(&base.join(format!("slot-{i}.lock"))).ok()?;
        flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB).then_some((i, f))
    })?;
    let dir = base.join(format!("slot-{i}"));
    std::fs::create_dir_all(&dir).ok()?;
    let lease = Lease {
        _lock: f,
        _base: held,
        dir,
        last_used: base.join(format!("slot-{i}.last-used")),
        index: i,
    };
    touch(&lease.last_used);
    Some(lease)
}

/// A wait for a slot ended in `e`: its notice, if any, closes without the line saying it ended.
fn failed(waiting: Option<crate::notice::Waiting>, e: std::io::Error) -> std::io::Error {
    if let Some(w) = waiting {
        w.fail();
    }
    e
}

/// Longest pause between two scans of the slots while waiting for one ([`lock_first_free`]).
const RESCAN_MAX: Duration = Duration::from_millis(500);

/// How [`lock_first_free`] ended.
#[derive(Debug)]
pub(crate) enum Wait {
    /// Slot `.0`'s file, locked.
    Got(usize, File),
    /// No slot freed within the wait's bound.
    GaveUp,
}

/// `flock(LOCK_EX)`, blocking, retried on EINTR.
fn lock_blocking(f: &File) -> std::io::Result<()> {
    loop {
        match crate::sys::flock(f, crate::sys::LOCK_EX) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() != std::io::ErrorKind::Interrupted => return Err(e),
            Err(_) => {}
        }
    }
}

/// Exclusively lock whichever of `n` slot lock files (`open(i)`) frees first, trying them from
/// `first` on: a non-blocking scan; then, all held, a blocking lock of
/// `first`'s file on a thread of its own (taken the moment that slot frees) while every slot is
/// tried again without blocking, at intervals growing to [`RESCAN_MAX`]. So a waiter never
/// stays on one long-held slot while another is free. A slot whose file can't be opened or
/// locked is passed over.
///
/// `notice(waited)` is called once, when a wait reaches `notice_after` (at once with
/// `Duration::ZERO`: as soon as every slot is found held). With `give_up`, a wait that long
/// ends in [`Wait::GaveUp`]. `Err` if `first`'s file can't be opened or its blocking lock
/// fails. The blocking thread outlives a wait won by a scan: should it get its slot later, it
/// lets go of it at once.
pub(crate) fn lock_first_free(
    n: usize,
    first: usize,
    open: &dyn Fn(usize) -> std::io::Result<File>,
    notice_after: Duration,
    notice: &mut dyn FnMut(Duration),
    give_up: Option<Duration>,
) -> std::io::Result<Wait> {
    let n = n.max(1);
    let scan = || {
        (0..n).map(|i| (first + i) % n).find_map(|i| {
            let f = open(i).ok()?;
            flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB).then_some((i, f))
        })
    };
    if let Some((i, f)) = scan() {
        return Ok(Wait::Got(i, f));
    }
    let started = std::time::Instant::now();
    let first = first % n;
    let f = open(first)?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Without a thread, the scans alone find the slot.
    let mut blocked = std::thread::Builder::new()
        .spawn(move || {
            let r = lock_blocking(&f).map(|()| f);
            // Nobody waits any more (a scan won): the file closes, the slot is let go.
            let _ = tx.send(r);
        })
        .is_ok();
    let mut pause = Duration::from_millis(10);
    let mut told = false;
    loop {
        let waited = started.elapsed();
        let mut wait = pause;
        if !told {
            wait = wait.min(notice_after.saturating_sub(waited));
        }
        if let Some(g) = give_up {
            wait = wait.min(g.saturating_sub(waited));
        }
        if blocked {
            match rx.recv_timeout(wait) {
                Ok(Ok(f)) => return Ok(Wait::Got(first, f)),
                Ok(Err(e)) => return Err(e),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => blocked = false,
            }
        } else {
            std::thread::sleep(wait);
        }
        let waited = started.elapsed();
        if !told && waited >= notice_after {
            told = true;
            notice(waited);
        }
        if let Some((i, f)) = scan() {
            return Ok(Wait::Got(i, f));
        }
        if give_up.is_some_and(|g| started.elapsed() >= g) {
            return Ok(Wait::GaveUp);
        }
        pause = (pause * 2).min(RESCAN_MAX);
    }
}

/// Where a run builds.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// Where cargo would anyway: outside any project, or with an explicit `--target-dir` (which
    /// beats the pool's `CARGO_TARGET_DIR`, even one naming `<root>/target`: a slot leased for
    /// it would go unused).
    Asked,
    /// In the target dir configured elsewhere than `<root>/target`; a [`movable`] run (`Some`)
    /// only if no other cargo builds there, else in a slot.
    Configured(Option<OwnDir>),
    /// In a slot; with every one held, a movable run (`Some`) also in `<root>/target`.
    Slot(Option<OwnDir>),
}

/// The [`Place`] of `cargo <args>` (an alias written out).
fn place(args: &[OsString], in_project: bool, root: &Path, cargo: &OsStr) -> Place {
    if !in_project || flag_value(args, "--target-dir").is_some() {
        return Place::Asked;
    }
    let Some(dirs) = metadata_dirs(args, Some(root), cargo) else {
        return Place::Slot(None);
    };
    let own = movable(args).then(|| own_dir(args, &dirs));
    if dirs.target == root.join("target") {
        Place::Slot(own)
    } else {
        Place::Configured(own)
    }
}

/// The subcommands whose outputs are rarely picked up by path (a test that opens
/// `target/debug/<bin>` does; the manual says so), so they may build in a pool slot while
/// another cargo holds the checkout's build dir ([`movable`]), with their aliases.
const BUSY_ROUTED: &[&str] = &["check", "c", "clippy", "test", "t", "bench", "run", "r"];

/// The profile dir cargo builds `args` in: `--profile`'s (for nextest, whose `--profile` is its
/// own, `--cargo-profile`'s; `dev` and `test` in `debug`, `release` and `bench` in `release`),
/// else `release` for `--release`, `-r` or `bench`, else `debug`.
fn profile_dir(args: &[OsString]) -> String {
    let flag = if nextest_run(args).is_some() {
        "--cargo-profile"
    } else {
        "--profile"
    };
    if let Some(p) = flag_value(args, flag) {
        return match p.to_string_lossy().as_ref() {
            "dev" | "test" => "debug".to_string(),
            "release" | "bench" => "release".to_string(),
            other => other.to_string(),
        };
    }
    let release = crate::fetch::own(args)
        .iter()
        .any(|a| a == "--release" || a == "-r");
    let bench = crate::fetch::subcommand(args).is_some_and(|(_, s)| s == "bench");
    if release || bench { "release" } else { "debug" }.to_string()
}

/// The lock files another cargo building `args` here would hold: in the profile dir
/// ([`profile_dir`]) of the build dir (`.cargo-build-lock`) and of the target dir
/// (`.cargo-artifact-lock`, and `.cargo-lock` of a cargo without a build dir), and of the
/// `--target` triple's dirs under them.
fn build_locks(args: &[OsString], target: &Path, build: Option<&Path>) -> Vec<PathBuf> {
    let profile = profile_dir(args);
    let triple = flag_value(args, "--target").filter(|t| !t.is_empty());
    let dirs = |root: &Path| {
        let mut v = vec![root.join(&profile)];
        if let Some(t) = &triple {
            v.push(root.join(t).join(&profile));
        }
        v
    };
    let mut locks = Vec::new();
    for d in dirs(build.unwrap_or(target)) {
        locks.push(d.join(".cargo-build-lock"));
    }
    for d in dirs(target) {
        locks.push(d.join(".cargo-artifact-lock"));
        locks.push(d.join(".cargo-lock"));
    }
    locks
}

/// Whether another process holds the lock file at `path` exclusively now (a shared lock
/// can't be had at once). A missing file is held by none.
pub(crate) fn held(path: &Path) -> bool {
    let Ok(f) = File::open(path) else {
        return false;
    };
    match crate::sys::flock(&f, crate::sys::LOCK_SH | crate::sys::LOCK_NB) {
        Ok(()) => {
            let _ = crate::sys::flock(&f, crate::sys::LOCK_UN);
            false
        }
        Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
    }
}

/// Whether `cargo <args>` (an alias written out) may build in a pool slot rather than wait for
/// another cargo of its checkout: a subcommand whose outputs nobody picks up by path
/// ([`BUSY_ROUTED`], `nextest run`; not with `--no-run`), without `--target-dir`.
pub(crate) fn movable(args: &[OsString]) -> bool {
    crate::fetch::subcommand(args)
        .is_some_and(|(_, s)| BUSY_ROUTED.contains(&s) || nextest_run(args).is_some())
        && !crate::fetch::own(args).iter().any(|a| a == "--no-run")
        && flag_value(args, "--target-dir").is_none()
}

/// Whether `args` (an alias written out) are `cargo nextest run`.
pub(crate) fn is_nextest_run(args: &[OsString]) -> bool {
    nextest_run(args).is_some()
}

/// The index of `run` in `cargo nextest run`.
pub(crate) fn nextest_run(args: &[OsString]) -> Option<usize> {
    let (i, _) = crate::fetch::subcommand(args).filter(|(_, s)| *s == "nextest")?;
    let run = args[i + 1..]
        .iter()
        .take_while(|a| *a != "--")
        .position(|a| a == "run" || a == "r")?;
    Some(i + 1 + run)
}

/// The dir `cargo <args>` (an alias written out) would wait for: another cargo of its checkout
/// builds there, or was just sent there, and the run may build elsewhere ([`movable`]). `None`
/// if not: the dir is then claimed for the cargo this process becomes ([`OwnDir::claim`]).
pub(crate) fn would_wait(args: &[OsString], state_dir: &Path) -> Option<OwnDir> {
    if !movable(args) || nearby(args).is_some_and(|own| own.claim(state_dir)) {
        return None;
    }
    let own = own_dir(args, &metadata_dirs(args, None, &cargo_bin())?);
    (!own.claim(state_dir)).then_some(own)
}

fn own_dir(args: &[OsString], dirs: &Dirs) -> OwnDir {
    OwnDir {
        locks: build_locks(args, &dirs.target, dirs.build.as_deref()),
    }
}

/// Where `cargo <args>` builds, as far as can be told without asking cargo, which reads every
/// manifest of the workspace first: nothing says where to build, so the locks are in `target`
/// beside the workspace's manifest, which is the nearest one or above it (those of each are
/// listed). `None`: ask cargo.
fn nearby(args: &[OsString]) -> Option<OwnDir> {
    let env = |k: &str| std::env::var_os(k);
    let set = [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ];
    if manifest_arg(args).is_some()
        || crate::cli::cargo::directory_arg(args).is_some()
        || set.iter().any(|k| env(k).is_some())
    {
        return None;
    }
    let cwd = run_dir(args);
    if crate::cargo_config::sets_build_place(args, &cwd, &env) {
        return None;
    }
    let mut roots = cwd
        .ancestors()
        .filter(|d| d.join("Cargo.toml").is_file())
        .peekable();
    // `package.workspace` may name a root that is not above it.
    let elsewhere = roots.peek().is_some_and(|d| {
        std::fs::read_to_string(d.join("Cargo.toml"))
            .ok()
            .and_then(|t| t.parse::<toml::Table>().ok())
            .is_none_or(|t| {
                t.get("package")
                    .is_some_and(|p| p.get("workspace").is_some())
            })
    });
    (!elsewhere).then(|| OwnDir {
        locks: roots
            .flat_map(|r| build_locks(args, &r.join("target"), None))
            .collect(),
    })
}

/// The dirs `cargo metadata` names for a run.
struct Dirs {
    target: PathBuf,
    /// `build_directory` (cargo 1.91 and later).
    build: Option<PathBuf>,
}

/// The target and build dirs `cargo metadata --format-version 1 --no-deps --offline` names for
/// this run without the pool, of the workspace at `ws_root` (else as cargo finds it from the
/// run's dir and `--manifest-path`): it honours `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`,
/// `build.target-dir` in any config file and the run's `--config` values. `None` if cargo
/// metadata fails.
fn metadata_dirs(args: &[OsString], ws_root: Option<&Path>, cargo: &OsStr) -> Option<Dirs> {
    let dir = run_dir(args);
    let mut c = Command::new(cargo);
    if let Some(tc) = args
        .first()
        .filter(|a| a.as_encoded_bytes().starts_with(b"+"))
    {
        c.arg(tc);
    }
    c.args([
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ]);
    match (ws_root, manifest_arg(args)) {
        (Some(root), _) => {
            c.arg("--manifest-path").arg(root.join("Cargo.toml"));
        }
        (None, Some(m)) => {
            c.arg("--manifest-path").arg(m);
        }
        (None, None) => {}
    }
    for v in config_values(args) {
        c.arg("--config").arg(v);
    }
    // A cargo that leads back to the shim (a spawn loop) stops one level down, quietly, as
    // the shim's `cargo -V` does: the query never re-enters the loop. A real cargo ignores both.
    use crate::cli::cargo::{DEPTH_ENV, QUIET_ENV, STOP_DEPTH};
    c.env(DEPTH_ENV, (STOP_DEPTH - 1).to_string())
        .env(QUIET_ENV, "1");
    // The pool reads an empty CARGO_TARGET_DIR as unset; cargo rejects it.
    if std::env::var_os("CARGO_TARGET_DIR").is_some_and(|v| v.is_empty()) {
        c.env_remove("CARGO_TARGET_DIR");
    }
    let out = c
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(Dirs {
        target: v.get("target_directory")?.as_str().map(PathBuf::from)?,
        build: v
            .get("build_directory")
            .and_then(|b| b.as_str())
            .map(PathBuf::from),
    })
}

/// The run's `--config` values (`--config V` and `--config=V`).
fn config_values(args: &[OsString]) -> Vec<&OsStr> {
    let mut out = Vec::new();
    let mut it = crate::fetch::own(args).iter();
    while let Some(a) = it.next() {
        if a == "--config" {
            out.extend(it.next().map(OsString::as_os_str));
        } else if let Some(v) = a.to_str().and_then(|s| s.strip_prefix("--config=")) {
            out.push(OsStr::new(v));
        }
    }
    out
}

/// The signal cargo died of (0: none), which [`main_with`] dies of too once its own work is
/// done: a shell loop then stops at a Ctrl-C as it does with plain cargo.
static DIED_OF: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Cargo's exit code, 128 + n if signal n killed it (kept in [`DIED_OF`]).
fn exit_code(st: std::process::ExitStatus) -> i32 {
    let signal = crate::sys::exit_signal(&st);
    if let Some(s) = signal {
        DIED_OF.store(s, std::sync::atomic::Ordering::Relaxed);
    }
    st.code().or_else(|| signal.map(|s| 128 + s)).unwrap_or(1)
}

/// Run cargo once to completion: a [`Net::Fetched`] run builds with `--offline` after the
/// subcommand (an argument, never `CARGO_NET_OFFLINE`, so nested cargo runs don't inherit it),
/// and with the environment `home` (the `CARGO_HOME` it runs with, [`slot_home`]). While cargo
/// runs, signals to the wrapper are handled as [`forwards`] says and SIGQUIT and SIGUSR2 are
/// absorbed, so the lease is held until cargo has really exited. `inv`: what
/// [`crate::cli::cargo::invocation_args`] said, if the caller (the shim) asked it already.
fn run_cargo(
    args: &[OsString],
    target: Option<&Path>,
    net: Net,
    home: &[(&str, &Path)],
    inv: Option<Inv>,
) -> i32 {
    let mut c = Command::new(cargo_bin());
    let run_args = if net == Net::Fetched {
        crate::fetch::with_offline(args)
    } else {
        args.to_vec()
    };
    // The slot is the target dir, and the build dir too (as cargo's default, build dir = target
    // dir): with a global `build.build-dir` every pooled run of the checkout would share one
    // build dir and its lock again. On the command line, before the run's own `--config`s (a
    // later one wins): not in the environment, which build scripts and proc macros inherit,
    // where a cargo one starts would wait for this build's lock while this build waits for it.
    // A config value is UTF-8: another path goes in the environment.
    let configs = match target {
        Some(t) if t.to_str().is_some() => slot_configs(args),
        _ => Vec::new(),
    };
    let run_args = match target {
        Some(t) if !configs.is_empty() => with_slot(&run_args, t, &configs),
        _ => run_args,
    };
    // Mmrc's runner and rustdoc for this invocation unless set; a
    // project with a rustc wrapper of its own gets cargo untouched.
    match inv.unwrap_or_else(|| crate::cli::cargo::invocation_args(args)) {
        Some((extra, named)) => {
            let cwd = run_dir(args);
            let spelled = crate::cargo_config::without_alias(&run_args, &cwd, &crate::fetch::env);
            let run_args = if crate::features::wanted(&spelled, &cwd, &crate::config::paths().dir) {
                c.envs(crate::features::ENV);
                crate::features::with_args(&spelled)
            } else {
                run_args
            };
            c.args(crate::cargo_config::with_config_args(&run_args, &extra));
            // The mmrc program, not the `cargo` link this runs as
            // ([`crate::service::mmrc_program`]). Not when something names mmrc already.
            if !named && let Ok(me) = crate::service::mmrc_program() {
                c.env("RUSTC_WRAPPER", me);
            }
        }
        None => {
            c.args(&run_args);
        }
    }
    if let Some(t) = target {
        if configs.contains(&TARGET_DIR_KEY) && !starts_builds_after(args) {
            // It would win over the `--config`.
            c.env_remove("CARGO_TARGET_DIR");
        } else {
            // Mmrc's build script trampoline takes it back ([`target_dir_asked`]).
            c.env("CARGO_TARGET_DIR", t);
        }
        c.env(SLOT_ENV, t);
        match std::env::var_os("CARGO_TARGET_DIR").filter(|v| !v.is_empty()) {
            Some(asked) => c.env(ASKED_TARGET_DIR_ENV, asked),
            None => c.env_remove(ASKED_TARGET_DIR_ENV),
        };
        if crate::fetch::subcommand(args).is_some_and(|(_, s)| s == "run" || s == "r") {
            c.env(crate::cli::run::RUN_BUILD_DIR_ENV, t);
        }
    }
    // That cargo may be the shim (first on `PATH`). Where this run builds is settled: the shim
    // doesn't take it for a run of its own.
    use crate::cli::cargo::DEPTH_ENV;
    if std::env::var(DEPTH_ENV).map_or(true, |d| d == "0") {
        c.env(DEPTH_ENV, "1");
    }
    for (k, v) in home {
        c.env(k, v);
    }
    // Caught before the spawn, so a signal sent meanwhile is forwarded once cargo exists.
    let signals = catch_signals();
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            eprintln!("mmrc: cannot run cargo: {e}");
            return 127;
        }
    };
    cargo_is(Cargo::Running(child.id()));
    let code = match wait_forwarding(&mut child, signals) {
        Ok(st) => exit_code(st),
        Err(e) => {
            eprintln!("mmrc: waiting for cargo failed: {e}");
            1
        }
    };
    cargo_is(Cargo::Done(code));
    code
}

/// Whether `cargo <args>` starts programs that may build with cargo what its tests then look
/// for next to themselves: nextest's setup scripts. They are told the slot in the environment,
/// or they would build in the checkout's own dir and the tests run what an earlier build left in
/// the slot. Its own build is over by then, so none waits for the other's lock; a build script
/// is not told ([`target_dir_asked`]).
fn starts_builds_after(args: &[OsString]) -> bool {
    nextest_run(args).is_some()
}

/// The first cargo with `build.build-dir` (stable in 1.91).
const BUILD_DIR_SINCE: (u64, u64) = (1, 91);

/// Cargo's config keys that name the slot.
const TARGET_DIR_KEY: &str = "build.target-dir";
const BUILD_DIR_KEY: &str = "build.build-dir";

/// The config keys by which the cargo `cargo <args>` runs here can be told its slot on the
/// command line ([`crate::cli::cargo::cargo_version`], asked once per process). None for a cargo
/// without `--config`, or of unknown version, and no target dir for an external subcommand but
/// `nextest run`, which cargo gives none of its `--config`s: `CARGO_TARGET_DIR` names it there.
fn slot_configs(args: &[OsString]) -> Vec<&'static str> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let version = crate::cli::cargo::cargo_version(args, &cwd);
    let since = |v| version.is_some_and(|have| have >= v);
    let reads = crate::fetch::build_like(args)
        || nextest_run(args).is_some()
        || crate::fetch::subcommand(args).is_some_and(|(_, s)| s == "package" || s == "publish");
    let mut keys = Vec::new();
    if reads && since(crate::cli::cargo::CONFIG_ARGS_SINCE) {
        keys.push(TARGET_DIR_KEY);
    }
    if since(BUILD_DIR_SINCE) {
        keys.push(BUILD_DIR_KEY);
    }
    keys
}

/// `args` with the slot `t` as the value of each of `keys`, `--config <key>="<t>"`: before the
/// run's own `--config`s, so a later one of the user's wins
/// ([`crate::cargo_config::with_config_args`]), or for `clippy` right after the subcommand, where
/// cargo-clippy hands it to its cargo (cargo gives an external subcommand none of its own
/// `--config`s; probed with cargo 1.100), and for `nextest run` after that `run`, which does the
/// same. Another external subcommand builds as plain cargo would.
fn with_slot(args: &[OsString], t: &Path, keys: &[&str]) -> Vec<OsString> {
    let v = toml_edit::Value::from(t.display().to_string()).to_string();
    let cfg: Vec<OsString> = keys
        .iter()
        .flat_map(|k| ["--config".into(), format!("{k}={}", v.trim()).into()])
        .collect();
    with_configs(args, &cfg)
}

/// `args` with the `--config`s `cfg` where the cargo that builds reads them (see [`with_slot`]).
pub(crate) fn with_configs(args: &[OsString], cfg: &[OsString]) -> Vec<OsString> {
    let after = match crate::fetch::subcommand(args) {
        Some((i, "clippy")) => Some(i),
        _ => nextest_run(args),
    };
    match after {
        Some(i) => {
            let mut out = args.to_vec();
            out.splice(i + 1..i + 1, cfg.iter().cloned());
            out
        }
        None => crate::cargo_config::with_config_args(args, cfg),
    }
}

/// What [`crate::cli::cargo::invocation_args`] says of a run.
type Inv = Option<(Vec<OsString>, bool)>;

/// How far this process's run of cargo got, for [`main_with`]'s recovery from a panic.
#[derive(Clone, Copy)]
enum Cargo {
    NotStarted,
    Running(u32),
    Done(i32),
}

static CARGO: Mutex<Cargo> = Mutex::new(Cargo::NotStarted);

fn cargo_is(c: Cargo) {
    if let Ok(mut g) = CARGO.lock() {
        *g = c;
    }
}

/// While cargo runs on Windows: Ctrl-C and Ctrl-Break, which the console sends cargo itself,
/// leave this process waiting for it.
#[cfg(windows)]
pub(crate) type Signals = crate::sys::windows::CtrlAbsorb;

/// Hold [`Signals`] until cargo has exited.
#[cfg(windows)]
pub(crate) fn catch_signals() -> Option<Signals> {
    Some(crate::sys::windows::absorb_ctrl())
}

/// Wait for `child` and reap it, `signals` held until then.
#[cfg(windows)]
pub(crate) fn wait_forwarding(
    child: &mut std::process::Child,
    signals: Option<Signals>,
) -> std::io::Result<std::process::ExitStatus> {
    let st = child.wait();
    drop(signals);
    st
}

/// Wait for `child` while `signals` (if any) pass on to it ([`forward_signals`]), then reap it.
/// The forwarding ends once the child has exited and before it is reaped, so a signal arriving
/// meanwhile never reaches a process that has since taken its pid.
#[cfg(unix)]
pub(crate) fn wait_forwarding(
    child: &mut std::process::Child,
    signals: Option<Signals>,
) -> std::io::Result<std::process::ExitStatus> {
    let pid = child.id() as crate::sys::Pid;
    let live = signals.map(|s| forward_signals(s, pid));
    if let Some(live) = live
        && wait_exited(pid).is_some()
    {
        // Held while a signal is sent: none is sent from here on.
        if let Ok(mut g) = live.lock() {
            *g = false;
        }
    }
    child.wait()
}

/// Block until child `pid` has exited, leaving it unreaped (`WNOWAIT`), and how it did
/// (`si_code`: 1 if it exited, 2 or 3 if a signal killed it). `None` if `waitid`
/// failed. A stopped child is waited out: macOS reports a stop through `waitid(WEXITED)` too,
/// at once and on every call, so only an exit, kill or dump (`si_code` 1, 2, 3 on macOS and
/// Linux) ends the wait.
#[cfg(unix)]
pub(crate) fn wait_exited(pid: crate::sys::Pid) -> Option<libc::c_int> {
    const EXITED: [libc::c_int; 3] = [1, 2, 3];
    loop {
        // SAFETY: an all-zero `siginfo_t` is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `pid` is our unreaped child; `info` outlives the call.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            if EXITED.contains(&info.si_code) {
                return Some(info.si_code);
            }
            std::thread::sleep(Duration::from_millis(20));
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Signals forwarded to cargo while it runs (see [`forwards`]).
#[cfg(unix)]
const FORWARD: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

/// Signals absorbed while cargo runs: SIGQUIT (cargo gets the terminal's from its process
/// group) and SIGUSR2 (which means nothing here, so one sent from outside changes nothing).
#[cfg(unix)]
const ABSORB: [libc::c_int; 2] = [libc::SIGQUIT, libc::SIGUSR2];

/// Catch [`FORWARD`] and [`ABSORB`] (a `signal-hook` iterator). A signal the wrapper inherited
/// as ignored (`nohup`, a background job) stays ignored, for cargo too, as with plain cargo.
/// Caught signals revert to their defaults in cargo when it execs.
#[cfg(unix)]
pub(crate) fn catch_signals() -> Option<Signals> {
    let sigs = FORWARD.iter().chain(&ABSORB).filter(|s| !ignored(**s));
    match Signals::new(sigs) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("mmrc: cannot forward signals to cargo: {e}");
            None
        }
    }
}

/// Pass the [`FORWARD`] signals `signals` catches on to child `pid` ([`forwards`]), on a
/// thread that is never stopped: the process exits right after its child does. Each is
/// sent holding the returned flag, and only while it is true: [`wait_forwarding`] clears it
/// before the child is reaped. A thread that can't be started forwards nothing (said once).
#[cfg(unix)]
fn forward_signals(mut signals: Signals, pid: crate::sys::Pid) -> std::sync::Arc<Mutex<bool>> {
    let live = std::sync::Arc::new(Mutex::new(true));
    let on = live.clone();
    let spawned = std::thread::Builder::new()
        .name("mmrc-signals".into())
        .spawn(move || {
            // The controlling terminal, if any (close-on-exec, so the child never inherits it).
            let tty = File::open("/dev/tty").ok();
            for sig in signals.forever() {
                if forwards(sig, tty.as_ref())
                    && let Ok(on) = on.lock()
                    && *on
                {
                    // SAFETY: signalling our own child, which is not reaped while `on` is held.
                    unsafe { libc::kill(pid, sig) };
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("mmrc: cannot forward signals to cargo: {e}");
    }
    live
}

/// Whether a signal the wrapper caught goes on to cargo. SIGTERM always does.
/// SIGINT and SIGHUP do unless the wrapper's process group is the foreground group of its
/// controlling terminal `tty`: then the terminal's Ctrl-C or hangup has already reached cargo,
/// which shares the group, and forwarding would deliver it twice. With no controlling terminal,
/// in a background job, or in another process group, they are forwarded. (The signal's sender
/// can't tell them apart: on macOS a terminal's Ctrl-C carries the pid of the process that
/// wrote to the terminal, as a `kill` carries its sender's.)
#[cfg(unix)]
fn forwards(sig: libc::c_int, tty: Option<&File>) -> bool {
    if !FORWARD.contains(&sig) {
        return false;
    }
    sig == libc::SIGTERM || !tty.is_some_and(in_foreground)
}

/// Whether this process's group is the foreground process group of the terminal `tty`.
#[cfg(unix)]
fn in_foreground(tty: &File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: a valid open fd; neither call changes anything.
    unsafe { libc::tcgetpgrp(tty.as_raw_fd()) == libc::getpgrp() }
}

/// Whether `sig`'s disposition is `SIG_IGN`.
#[cfg(unix)]
fn ignored(sig: libc::c_int) -> bool {
    // SAFETY: queries the disposition into a zeroed struct; changes nothing.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
    }
}

/// A `mmrc cargo` run inside an overlaid one (a build script or test running
/// `cargo` from `PATH`, which reaches here through the `cargo` shim) inherits the overlay's
/// `CARGO_HOME` and `MMRC_CARGO_HOME_REAL`: put back `CARGO_HOME` = the real one and drop
/// the variable, so it uses the real `CARGO_HOME` and its locks, as a plain cargo would (and may
/// get an overlay of its own). A `$CARGO` caller that runs the cargo binary directly bypasses
/// this. Must run before any thread exists.
pub fn restore_real_cargo_home() {
    let Some(real) = std::env::var_os(crate::key::REAL_CARGO_HOME_VAR) else {
        return;
    };
    // SAFETY: called first thing in `main`, before this process starts any thread.
    unsafe {
        if !real.is_empty() {
            std::env::set_var("CARGO_HOME", &real);
        }
        std::env::remove_var(crate::key::REAL_CARGO_HOME_VAR);
    }
}

/// Make the leased slot's `CARGO_HOME` link (if any) name the real `CARGO_HOME`
/// `real` again, whether or not this run gets an overlay: a run killed outright left it naming
/// its overlay, which is gone.
fn repair_link(link: &Path, real: &Path) {
    if std::fs::read_link(link).is_ok_and(|t| t != real) {
        let _ = Overlay::point_at(link, real);
    }
}

/// The extension of a slot's `CARGO_HOME` link (`slot-<i>.cargo-home`, beside its lock).
const OVERLAY_LINK: &str = "cargo-home";

/// File in a pool base naming the checkout (workspace root) it serves.
const ROOT_FILE: &str = "root";

/// File in a pool base naming the device the checkout was on ([`root_gone`]).
const ROOT_DEV_FILE: &str = "root-dev";

/// Record the checkout a pool serves, and its device, for [`reclaim_stale`].
fn record_root(base: &Path, root: &Path) {
    use crate::sys::fs::OsStrExt;
    let write_if_changed = |name: &str, bytes: &[u8]| {
        let p = base.join(name);
        if std::fs::read(&p).ok().as_deref() != Some(bytes) {
            let _ = std::fs::write(&p, bytes);
        }
    };
    write_if_changed(ROOT_FILE, root.as_os_str().as_bytes());
    if let Ok(dev) = crate::sys::fs::device(root) {
        write_if_changed(ROOT_DEV_FILE, dev.to_string().as_bytes());
    }
}

/// The device the checkout a pool base serves was on, if recorded.
fn recorded_dev(base: &Path) -> Option<u64> {
    std::fs::read_to_string(base.join(ROOT_DEV_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Whether the checkout pool base `base` serves is gone, as the janitor judges a checkout: it
/// is missing (`ENOENT`, not merely unreadable) and its nearest existing ancestor is on the
/// device it was on, so its volume is mounted. A checkout on an unmounted volume is not gone.
/// A pool recorded before its device was counts as gone only if the checkout's parent dir is
/// there. Pools without a recorded checkout are never gone.
fn root_gone(base: &Path) -> bool {
    let Some(root) = recorded_root(base) else {
        return false;
    };
    match std::fs::metadata(&root) {
        Ok(_) => false,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            missing_on_its_volume(&root, recorded_dev(base))
        }
        Err(_) => false,
    }
}

/// Missing path `p`'s nearest existing ancestor is on device `dev` (with `dev` unknown: is its
/// parent dir).
fn missing_on_its_volume(p: &Path, dev: Option<u64>) -> bool {
    let Some((at, m)) = p
        .ancestors()
        .skip(1)
        .find_map(|a| std::fs::metadata(a).ok().map(|m| (a, m)))
    else {
        return false;
    };
    match dev {
        Some(dev) => crate::sys::fs::stat_of(at, &m).is_ok_and(|st| st.dev == dev),
        None => Some(at) == p.parent() && m.is_dir(),
    }
}

/// The checkout a pool base serves, if recorded.
fn recorded_root(base: &Path) -> Option<PathBuf> {
    use crate::sys::fs::OsStrExt;
    let b = std::fs::read(base.join(ROOT_FILE)).ok()?;
    (!b.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&b)))
}

/// A slot dir `<base>/slot-<i>` (its `.lock` and `.last-used` files are beside it).
struct Slot {
    dir: PathBuf,
    /// When it was last used: its `.last-used` file's mtime, else the dir's.
    used: SystemTime,
    bytes: u64,
}

impl Slot {
    fn sibling(&self, ext: &str) -> PathBuf {
        self.dir.with_extension(ext)
    }
}

/// When slot dir `dir` was last used: its `.last-used` file's mtime, else the dir's.
fn last_used(dir: &Path) -> SystemTime {
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    mtime(&dir.with_extension("last-used"))
        .or_else(|| mtime(dir))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Every slot dir of every pool under `pool_root`, least recently used first, each sized once.
fn all_slots(pool_root: &Path) -> std::io::Result<Vec<Slot>> {
    let mut v = unmeasured_slots(pool_root)?;
    for s in &mut v {
        s.bytes = slot_bytes(s);
    }
    Ok(v)
}

/// What a slot took when it was last walked.
#[derive(Clone, Copy, Debug)]
struct SlotSize {
    /// Its last use then.
    used: SystemTime,
    at: Instant,
    bytes: u64,
}

/// The slots walked, by dir: a walk reads the metadata of every file of a slot, and on a nearly
/// full drive, the slowest there is, a pass goes over them each minute.
static SLOT_SIZES: Mutex<std::collections::BTreeMap<PathBuf, SlotSize>> =
    Mutex::new(std::collections::BTreeMap::new());

/// One walk at a time: who waits for it finds the slots it walked known.
static WALKING: Mutex<()> = Mutex::new(());

/// How long a slot's size holds once the slot was used again, and while it was not.
const SIZE_HOLDS: (Duration, Duration) = (Duration::from_secs(10 * 60), Duration::from_secs(3600));

/// The size of slot `s` as last walked, if it still holds ([`SIZE_HOLDS`], or `any` time).
fn known_bytes(s: &Slot, any: bool) -> Option<u64> {
    let sizes = SLOT_SIZES.lock().unwrap_or_else(|p| p.into_inner());
    let n = sizes.get(&s.dir)?;
    let holds = if n.used == s.used {
        SIZE_HOLDS.1
    } else {
        SIZE_HOLDS.0
    };
    (any || n.at.elapsed() < holds).then_some(n.bytes)
}

/// The bytes slot `s` takes, walked only if they are not known.
fn slot_bytes(s: &Slot) -> u64 {
    if let Some(n) = known_bytes(s, false) {
        return n;
    }
    let _one = WALKING.lock().unwrap_or_else(|p| p.into_inner());
    known_bytes(s, false).unwrap_or_else(|| {
        let n = SlotSize {
            used: s.used,
            at: Instant::now(),
            bytes: dir_size(&s.dir),
        };
        let mut sizes = SLOT_SIZES.lock().unwrap_or_else(|p| p.into_inner());
        sizes.insert(s.dir.clone(), n);
        n.bytes
    })
}

/// [`all_slots`] without their sizes (0), which take minutes on a busy drive.
fn unmeasured_slots(pool_root: &Path) -> std::io::Result<Vec<Slot>> {
    let rd = match std::fs::read_dir(pool_root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut v = Vec::new();
    for base in rd.flatten().map(|e| e.path()).filter(|b| b.is_dir()) {
        for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            let is_slot = e.file_name().to_str().is_some_and(|n| {
                n.strip_prefix("slot-")
                    .is_some_and(|i| i.parse::<usize>().is_ok())
            });
            if !is_slot || !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let dir = e.path();
            let used = last_used(&dir);
            v.push(Slot {
                dir,
                used,
                bytes: 0,
            });
        }
    }
    v.sort_by_key(|s| s.used);
    Ok(v)
}

/// [`pool_bytes`] as of the last eviction pass (or the last time it was computed), per pool
/// root: walking every slot is too slow to repeat on each call. Keyed by root, so processes
/// with several (in-process test daemons) don't recompute at each switch.
static POOL_BYTES: Mutex<std::collections::BTreeMap<PathBuf, u64>> =
    Mutex::new(std::collections::BTreeMap::new());

fn remember_pool_bytes(root: PathBuf, n: u64) {
    if let Ok(mut g) = POOL_BYTES.lock() {
        g.insert(root, n);
    }
}

/// The daemon's periodic pass over the pools: remove every unleased slot unused for longer
/// than `cfg.pool_idle()`, then the least recently used unleased slots until all pools fit in
/// `cfg.pool_max_bytes()`. Each slot is taken with its flock, non-blocking, so a leased slot is
/// never touched. Returns the bytes freed. With a config loaded for a state dir (the daemon's),
/// also merges the cargo usage pooled runs left pending there ([`crate::fetch::merge_pending`]).
pub fn evict_pools(cfg: &Config) -> std::io::Result<u64> {
    evict_pools_short(cfg, 0)
}

/// How long an unleased slot was not used before a nearly full drive takes it.
const SHORT_IDLE: Duration = Duration::from_secs(10 * 60);

/// [`evict_pools`] on a drive `short` bytes short of what is to be free there: until as much is
/// freed, the least recently used slots go that nobody used for [`SHORT_IDLE`], whatever all
/// pools may take. No slot is walked for its size before it goes; and while too little went, not
/// for the pools' cap either, which the next pass holds them to: the walks took the time in
/// which more slots grew old enough to go.
pub fn evict_pools_short(cfg: &Config, short: u64) -> std::io::Result<u64> {
    if let Some(dir) = cfg.loaded_for_dir() {
        crate::fetch::merge_pending(dir, crate::fetch::MUTATE_LOCK_WAIT);
    }
    let root = cfg.pool_root_dir();
    let mut slots = unmeasured_slots(&root)?;
    let idle_since = SystemTime::now().checked_sub(cfg.pool_idle());
    let mut freed = 0;
    // First what goes whatever the others take: a nearly full drive can't wait for their sizes
    // (seen: eleven minutes for 35 slots).
    slots.retain_mut(|s| {
        let idle = idle_since.is_some_and(|t| s.used < t);
        // As of now: a pass takes minutes there.
        let room = freed < short && s.used.elapsed().is_ok_and(|e| e > SHORT_IDLE);
        if !(idle || room) {
            return true;
        }
        s.bytes = match known_bytes(s, true) {
            Some(n) => n,
            None if short == 0 => slot_bytes(s),
            None => 0,
        };
        let known = s.bytes > 0;
        let before = crate::store::free_bytes(&root);
        let n = remove_slot(s);
        let gone = !s.dir.exists();
        freed += match (known, gone) {
            (false, true) => (crate::store::free_bytes(&root).zip(before))
                .map_or(0, |(now, before)| now.saturating_sub(before)),
            _ => n,
        };
        !gone
    });
    if freed < short {
        return Ok(freed);
    }
    for s in &mut slots {
        s.bytes = slot_bytes(s);
    }
    let mut total: u64 = slots.iter().map(|s| s.bytes).sum();
    for s in &slots {
        if total > cfg.pool_max_bytes() {
            let n = remove_slot(s);
            total = total.saturating_sub(n);
            freed += n;
        }
    }
    remember_pool_bytes(root, total);
    Ok(freed)
}

/// Remove an unleased slot's target dir and last-used file, holding its lease meanwhile. The
/// lock file stays: a run already waiting on it must share it with later ones. Returns the
/// bytes freed: none if the slot is leased, or was used since the pass sized it (leased and let
/// go meanwhile: no longer idle, nor least recently used); what went if only part of it could
/// be removed.
fn remove_slot(s: &Slot) -> u64 {
    let Ok(lock) = open_lock(&s.sibling("lock")) else {
        return 0;
    };
    if !flock(&lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB) || last_used(&s.dir) > s.used {
        return 0;
    }
    (SLOT_SIZES.lock().unwrap_or_else(|p| p.into_inner())).remove(&s.dir);
    match std::fs::remove_dir_all(&s.dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!("removing pool slot {}: {e}", s.dir.display());
            return s.bytes.saturating_sub(dir_size(&s.dir));
        }
    }
    let _ = std::fs::remove_file(s.sibling("last-used"));
    let _ = crate::sys::fs::remove_link(&s.sibling(OVERLAY_LINK));
    s.bytes
}

/// Bytes all pool slots take: the total left by the last eviction pass, or summed now if no
/// pass has run for this pool root.
pub fn pool_bytes(cfg: &Config) -> u64 {
    let root = cfg.pool_root_dir();
    if let Some(n) = POOL_BYTES.lock().ok().and_then(|g| g.get(&root).copied()) {
        return n;
    }
    let n = all_slots(&root).map_or(0, |v| v.iter().map(|s| s.bytes).sum());
    remember_pool_bytes(root, n);
    n
}

/// [`pool_bytes`] if it is known for this pool root (an eviction pass or a measurement ran):
/// never walks the slots (the daemon's `status` must not).
pub fn cached_pool_bytes(cfg: &Config) -> Option<u64> {
    let root = cfg.pool_root_dir();
    POOL_BYTES.lock().ok().and_then(|g| g.get(&root).copied())
}

/// Pool bases under `pool_root` whose checkout is gone ([`root_gone`]), unsized.
fn stale_bases(pool_root: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(pool_root) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| e.path())
        .filter(|b| b.is_dir())
        .filter(|b| root_gone(b))
        .collect();
    v.sort();
    v
}

/// Pool bases under `pool_root` whose checkout is gone (deleted worktrees; [`root_gone`]), with
/// their size. Pools without a recorded checkout are left alone.
pub fn stale_pools(pool_root: &Path) -> Vec<(PathBuf, u64)> {
    stale_bases(pool_root)
        .into_iter()
        .map(|b| {
            let n = dir_size(&b);
            (b, n)
        })
        .collect()
}

/// What [`reclaim_stale`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Pools removed entirely.
    pub pools: usize,
    /// Slots left in place because someone holds their lease.
    pub leased: usize,
    pub freed: u64,
}

/// Prefix of a reclaimed pool base renamed away for deletion (`<pool_root>/.trash-...`).
const TRASH_PREFIX: &str = ".trash-";

/// Remove the pools of deleted checkouts ([`root_gone`]). A base no lease holds goes whole:
/// holding its [`BASE_LOCK`] and every slot's lock exclusively (non-blocking), its checkout is
/// checked again, then it is renamed away and deleted, so a run that starts meanwhile makes a
/// fresh base. In a base someone leases, the slots nobody holds are emptied, their lock files
/// kept (a run already waiting on one must share it with later ones). Leftovers of a reclaim
/// cut short are deleted first.
pub fn reclaim_stale(pool_root: &Path) -> Reclaimed {
    reclaim_stale_with(pool_root, &mut |_| {})
}

/// [`reclaim_stale`], calling `held(base)` once each stale base's locks are taken, before its
/// checkout is checked again (tests).
fn reclaim_stale_with(pool_root: &Path, held: &mut dyn FnMut(&Path)) -> Reclaimed {
    let mut r = Reclaimed::default();
    for e in std::fs::read_dir(pool_root).into_iter().flatten().flatten() {
        if e.file_name()
            .as_encoded_bytes()
            .starts_with(TRASH_PREFIX.as_bytes())
        {
            r.freed += delete_trash(&e.path());
        }
    }
    for base in stale_bases(pool_root) {
        reclaim_base(pool_root, &base, &mut r, held);
    }
    r
}

/// The slot numbers of pool base `base`: of its `slot-<i>` dirs and `slot-<i>.<ext>` files.
fn slot_numbers(base: &Path) -> Vec<usize> {
    let mut v: Vec<usize> = std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            let i = n.strip_prefix("slot-")?.split('.').next()?;
            i.parse::<usize>().ok()
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// One stale base, for [`reclaim_stale_with`].
fn reclaim_base(pool_root: &Path, base: &Path, r: &mut Reclaimed, held: &mut dyn FnMut(&Path)) {
    let base_path = base.join(BASE_LOCK);
    let mut whole = open_lock(&base_path)
        .ok()
        .filter(|f| flock(f, crate::sys::LOCK_EX | crate::sys::LOCK_NB) && still_at(f, &base_path));
    let mut taken = Vec::new();
    let mut leased = 0;
    for i in slot_numbers(base) {
        match open_lock(&base.join(format!("slot-{i}.lock"))) {
            Ok(f) if flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB) => taken.push((i, f)),
            _ => leased += 1,
        }
    }
    held(base);
    // Again, now that nothing can start in it: a checkout made again at the same path (a
    // worktree removed and added back) keeps its pool.
    if !root_gone(base) {
        return;
    }
    if whole.is_some() && leased == 0 {
        let trash = pool_root.join(format!(
            "{TRASH_PREFIX}{}-{}-{}",
            base.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        // Windows refuses to rename a dir with a file open in it: there the locks go first,
        // and a rename refused (a run opened a file in it meanwhile) keeps the base.
        if cfg!(windows) {
            taken.clear();
            whole = None;
        }
        if std::fs::rename(base, &trash).is_ok() {
            drop(taken);
            drop(whole);
            r.freed += delete_trash(&trash);
            r.pools += 1;
            return;
        }
        if cfg!(windows) {
            r.leased += 1;
            return;
        }
    }
    // Someone holds the base or a slot: empty the slots held here, keeping their lock files.
    for (i, _lock) in &taken {
        let dir = base.join(format!("slot-{i}"));
        let n = dir_size(&dir);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => r.freed += n,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("mmrc: removing {}: {e}", dir.display());
                r.freed += n.saturating_sub(dir_size(&dir));
                leased += 1;
                continue;
            }
        }
        let _ = std::fs::remove_file(dir.with_extension("last-used"));
        let _ = crate::sys::fs::remove_link(&dir.with_extension(OVERLAY_LINK));
    }
    // A run holding the base before it holds a slot keeps the base too.
    r.leased += leased.max(usize::from(whole.is_none()));
}

/// Delete a reclaimed base renamed to `trash`; the bytes that went.
fn delete_trash(trash: &Path) -> u64 {
    let n = dir_size(trash);
    match std::fs::remove_dir_all(trash) {
        Ok(()) => n,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => n.saturating_sub(dir_size(trash)),
        Err(e) => {
            eprintln!("mmrc: removing {}: {e}", trash.display());
            n.saturating_sub(dir_size(trash))
        }
    }
}

fn pool_status(pool_root: &Path, base: &Path, k: usize) -> i32 {
    println!("pool: {}", base.display());
    let mut slots = slot_numbers(base);
    slots.extend(0..k);
    slots.sort_unstable();
    slots.dedup();
    for i in slots {
        let dir = base.join(format!("slot-{i}"));
        if !dir.exists() {
            continue;
        }
        let busy = match open_lock(&base.join(format!("slot-{i}.lock"))) {
            Ok(f) => !flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            Err(_) => false,
        };
        let mb = dir_size(&dir) as f64 / (1024.0 * 1024.0);
        let age = std::fs::metadata(base.join(format!("slot-{i}.last-used")))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d: Duration| format!("{}s ago", d.as_secs()))
            .unwrap_or_else(|| "never".into());
        println!(
            "slot-{i}  {}  {mb:.1} MiB  last used {age}",
            if busy { "busy" } else { "free" }
        );
    }
    let stale = stale_pools(pool_root);
    if !stale.is_empty() {
        let mb = stale.iter().map(|(_, n)| n).sum::<u64>() as f64 / (1024.0 * 1024.0);
        println!(
            "{} pools of deleted checkouts ({mb:.1} MiB): `mmrc clean` reclaims them",
            stale.len()
        );
    }
    0
}

/// A config error on one line.
fn one_line(e: &crate::config::ConfigError) -> String {
    let s = e.to_string();
    let lines: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines.join(" ")
}

/// Entry point for `mmrc cargo <args...>` (args exclude the word `cargo`).
pub fn main(args: Vec<OsString>) -> i32 {
    main_with(args, None, None)
}

/// [`main`], with what [`crate::cli::cargo::invocation_args`] said if the caller (the shim)
/// asked it already. `busy`: the dir the shim found held ([`would_wait`]), so the run takes a
/// free slot even where a target dir is configured, or that dir if it is free first. A panic in
/// mmrc's part never fails a cargo that would
/// have worked: before cargo started, cargo runs as asked, without the pool;
/// after, its exit code stands. A cargo that a signal killed makes this process die of it too.
pub(crate) fn main_with(args: Vec<OsString>, inv: Option<Inv>, busy: Option<OwnDir>) -> i32 {
    crate::daemon::server::raise_nofile_for_cargo();
    let code = run_caught(args, inv, busy);
    match DIED_OF.load(std::sync::atomic::Ordering::Relaxed) {
        0 => code,
        sig => crate::wrapper::die_of(sig),
    }
}

/// [`main_with`] up to its end: the exit code.
fn run_caught(args: Vec<OsString>, inv: Option<Inv>, busy: Option<OwnDir>) -> i32 {
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pooled(&args, inv, busy)));
    let Err(payload) = run else {
        return run.unwrap_or(1);
    };
    // A test-hooks guard (an overlay over the user's real CARGO_HOME) stops the run:
    // running cargo anyway is what it guards against.
    #[cfg(feature = "test-hooks")]
    {
        let text = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied());
        if text.is_some_and(|t| t.starts_with("test-hooks: refusing")) {
            std::panic::resume_unwind(payload);
        }
    }
    drop(payload);
    let state = *CARGO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match state {
        Cargo::NotStarted => {
            eprintln!("mmrc: internal error. Running cargo without the pool");
            let err = crate::sys::exec(Command::new(cargo_bin()).args(&args));
            eprintln!("mmrc: cannot run cargo: {err}");
            127
        }
        // Cargo's exit code once it ends; 101 (a panic's) if that can't be had.
        #[cfg(windows)]
        Cargo::Running(pid) => crate::sys::windows::wait_pid(pid as crate::sys::Pid).unwrap_or(101),
        #[cfg(unix)]
        Cargo::Running(pid) => loop {
            let mut status = 0;
            // SAFETY: our child, not reaped yet; `status` outlives the call.
            let r = unsafe { libc::waitpid(pid as crate::sys::Pid, &mut status, 0) };
            if r == pid as crate::sys::Pid {
                break exit_code(std::os::unix::process::ExitStatusExt::from_raw(status));
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                break 101;
            }
        },
        Cargo::Done(code) => code,
    }
}

fn pooled(args: &[OsString], inv: Option<Inv>, busy: Option<OwnDir>) -> i32 {
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_POOL_PANIC").is_some_and(|v| v == "start") {
        panic!("test hook: MMRC_TEST_POOL_PANIC=start");
    }
    let args = args.to_vec();
    restore_real_cargo_home();
    let status = crate::fetch::own(&args)
        .iter()
        .any(|a| a.to_str() == Some("--pool-status"));
    let paths = crate::config::paths();
    let (cfg, err) = Config::load_or_last_good(&paths);
    if let Some(e) = err {
        let using = if cfg == Config::default() {
            "defaults"
        } else {
            "last good config"
        };
        eprintln!("mmrc: config error: {}. Using {using}", one_line(&e));
    }
    let state_dir = paths.dir;
    let cargo = cargo_bin();
    let spelled = crate::cargo_config::without_alias(&args, &run_dir(&args), &crate::fetch::env);
    let located = workspace_root(&spelled);
    let in_project = located.is_some();
    let root = located.unwrap_or_else(|| {
        let d = run_dir(&args);
        d.canonicalize().unwrap_or(d)
    });
    let decide = || {
        crate::fetch::net(
            &args,
            &crate::fetch::env,
            || root.clone(),
            &cargo,
            &state_dir,
        )
    };
    // `held`: the run's own dir is another cargo's. `own`: where it may build too.
    let mut held = busy.is_some();
    let mut own = busy;
    if !status && !held {
        let as_asked = match place(&spelled, in_project, &root, &cargo) {
            Place::Asked => true,
            Place::Configured(dir) => {
                own = dir.filter(|_| cfg.cargo_when_busy());
                held = own.as_ref().is_some_and(|o| !o.claim(&state_dir));
                !held
            }
            Place::Slot(dir) => {
                own = dir.filter(|_| cfg.cargo_when_busy());
                false
            }
        };
        if as_asked {
            return run_cargo(&args, None, decide(), &[], inv);
        }
    }
    let k = cfg.pool_slots();
    let pool_root = cfg.pool_root_dir();
    // Its folder is missing (a drive unplugged): nothing is made there, and
    // cargo builds in its own target dir.
    if let Some(gone) = cfg.storage_missing().filter(|s| pool_root.starts_with(s)) {
        eprintln!(
            "mmrc: the storage folder {} is missing (its drive unplugged?, or a move \
             `mmrc setup` has not finished); running \
             without a pool",
            gone.display()
        );
        if status {
            return 0;
        }
        return run_cargo(&args, None, decide(), &[], inv);
    }
    // From here on an alias is written out: `--offline` and the slot as build dir go in after
    // the subcommand it stands for.
    let args = spelled;
    // The default pool root is inside the state dir: create that private first. No build goes
    // into one that is refused: another user could change what it runs.
    let state = crate::config::create_state_dir(&state_dir);
    let base = checkout_dir(&pool_root, &root);
    if status {
        return pool_status(&pool_root, &base, k);
    }
    if let Err(e) = state
        && pool_root.starts_with(&state_dir)
    {
        eprintln!("mmrc: pool unavailable ({e}). Running without a pool");
        return run_cargo(&args, None, decide(), &[], inv);
    }
    // Fetch before leasing, so runs waiting on the fetch lock hold no slot. An offline run's
    // overlay is made here too: its pre-check runs inside it.
    let (net, mut overlay) =
        crate::fetch::net_and_overlay(&args, &crate::fetch::env, &root, &cargo, &state_dir, || {
            // The shim's own `cargo -V`, asked once.
            crate::cli::cargo::cargo_version(&args, &run_dir(&args))
                .and_then(|(major, minor)| (major == 1).then_some(minor))
                .and_then(|m| u32::try_from(m).ok())
        });
    let name = root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    // This run's turn on a low drive ([`wait_turn`]), until it has its slot, or has to wait for
    // one of its own checkout's: the others go on meanwhile.
    let turn = std::cell::RefCell::new(None);
    let notices = |busy: u32| {
        drop(turn.take());
        crate::notice::Waiting::start(
            &state_dir,
            &name,
            crate::notice::WaitState::TargetDir { busy },
        )
    };
    // Not a run of a run in a slot (a test that builds): that one waits for this.
    let space = || crate::sys::fs::volume_space(&pool_root);
    if std::env::var_os(SLOT_ENV).is_none() {
        let said = |free, most| {
            let state = crate::daemon::slots::drive_state(free, most);
            crate::notice::Waiting::start(&state_dir, &name, state)
        };
        turn.replace(wait_turn(&pool_root, k, TURN_WAIT, &space, &said));
    }
    let max = most(k, space());
    let leased = match &own {
        // A slot free now, else whichever is free first: a slot or the run's own dir.
        Some(own) if held => Ok(
            lease_or_own(&base, max, own, &state_dir, &notices).inspect(|l| {
                eprintln!(
                    "mmrc: another cargo is building {name}; this run builds in {} (units the \
                 cache has are restored, not rebuilt)",
                    l.dir.display()
                );
            }),
        ),
        _ => {
            let got = match &own {
                None => lease(&base, k, max, &notices).map(Some),
                Some(own) => lease_or_none(&base, k, max, GROW_AFTER, None)
                    .map(|l| l.or_else(|| lease_or_own(&base, max, own, &state_dir, &notices))),
            };
            got.inspect(|l| {
                if let Some(l) = l
                    && l.index >= k
                {
                    eprintln!(
                        "mmrc: every slot of {name}'s pool is busy. This run builds in {} (crates \
                         the cache has are restored, not rebuilt)",
                        l.dir.display()
                    );
                }
            })
        }
    };
    drop(turn.take());
    let lease = match leased {
        Ok(Some(l)) => l,
        // Its own dir, free first.
        Ok(None) => {
            drop(overlay);
            return run_cargo(&args, None, net, &[], inv);
        }
        Err(e) => {
            eprintln!("mmrc: pool unavailable ({e}). Running without a pool");
            // The overlay's pre-check passed with the real CARGO_HOME's contents linked.
            drop(overlay);
            return run_cargo(&args, None, net, &[], inv);
        }
    };
    record_root(&base, &root);
    // Counted for `stats` (`pool_runs`, through plain cargo's shim or not).
    crate::wrapper::events::record(
        &state_dir,
        &crate::wrapper::events::WrapperEvent::PoolRun,
        std::process::id(),
        "cargo",
    );
    let link = lease.dir.with_extension(OVERLAY_LINK);
    let real = crate::fetch::real_cargo_home_in(&run_dir(&args), &crate::fetch::env);
    repair_link(&link, &real);
    if let Some(o) = &mut overlay
        && let Err(e) = o.link_at(&link)
    {
        eprintln!("mmrc: no CARGO_HOME overlay ({e})");
        overlay = None;
    }
    let home = slot_home(&args, overlay.as_ref(), &link, &real);
    let code = run_cargo(&args, Some(&lease.dir), net, &home, inv);
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_POOL_PANIC").is_some_and(|v| v == "end") {
        panic!("test hook: MMRC_TEST_POOL_PANIC=end");
    }
    // The run is over: its link names the real CARGO_HOME again and the slot is let go before
    // the usage merge, which may wait on the real CARGO_HOME's lock.
    if let Some(o) = &mut overlay {
        o.release_link();
    }
    touch(&lease.last_used);
    drop(lease);
    if let Some(o) = overlay {
        o.merge_usage(&state_dir);
    }
    code
}

/// The `CARGO_HOME` environment of a pooled run in a slot whose link is `link`, the real
/// `CARGO_HOME` being `real`: the overlay's ([`Overlay::env`]) if it has one. Otherwise, for a
/// build-like run, `CARGO_HOME` = `link` (made to name `real`) and `MMRC_CARGO_HOME_REAL` =
/// `real` too: cargo's fingerprint keeps each registry package's path, so a slot whose
/// runs switch between an overlay (a new dependency not yet extracted, an online run, another
/// cargo) and none would otherwise rebuild every registry package at each switch; the wrapper
/// remaps and keys the link as the real `CARGO_HOME`, as in an overlay. Nothing (cargo's own
/// `CARGO_HOME`) for any other run, or when `real` is not an absolute dir (cargo creates a
/// missing one, which it could not do through a link) or the link can't be made.
fn slot_home<'a>(
    args: &[OsString],
    overlay: Option<&'a Overlay>,
    link: &'a Path,
    real: &'a Path,
) -> Vec<(&'static str, &'a Path)> {
    if let Some(o) = overlay {
        return o.env().to_vec();
    }
    let linked = (crate::fetch::build_like(args) || nextest_run(args).is_some())
        && link.is_absolute()
        && real.is_absolute()
        && real.is_dir()
        && (std::fs::read_link(link).is_ok_and(|t| t == real)
            || Overlay::point_at(link, real).is_ok());
    if !linked {
        return Vec::new();
    }
    vec![
        ("CARGO_HOME", link),
        (crate::key::REAL_CARGO_HOME_VAR, real),
    ]
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The slot is a `--config` before the
    /// subcommand (after `+toolchain`, before the user's own), or after `clippy`, which hands
    /// it to its cargo.
    #[test]
    fn slot_goes_on_the_command_line() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let t = Path::new("/p/slot-0");
        let cfg = "build.build-dir=\"/p/slot-0\"";
        assert_eq!(
            with_slot(
                &a(&["+nightly", "--config", "x=1", "build"]),
                t,
                &[BUILD_DIR_KEY]
            ),
            a(&["+nightly", "--config", cfg, "--config", "x=1", "build"])
        );
        let target = "build.target-dir=\"/p/slot-0\"";
        assert_eq!(
            with_slot(
                &a(&["clippy", "--", "-D", "warnings"]),
                t,
                &[TARGET_DIR_KEY, BUILD_DIR_KEY]
            ),
            a(&[
                "clippy", "--config", target, "--config", cfg, "--", "-D", "warnings"
            ])
        );
    }
    use std::time::Instant;

    fn quiet(_busy: u32) -> crate::notice::Waiting {
        crate::notice::Waiting::start_with(
            "test",
            crate::notice::WaitState::TargetDir { busy: 0 },
            Duration::from_secs(3600),
            Duration::from_secs(3600),
            |_| {},
        )
    }

    /// With every slot busy, a waiter takes whichever slot frees first, not only the one
    /// it happened to pick (a long-held slot, here the oldest, must not hold every waiter).
    #[test]
    fn waiter_takes_any_slot_that_frees() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("pool");
        // Slot 0 is held "for hours" (a dev server); slot 1 by a build that ends soon.
        let long = lease(&base, 2, grown(2), &quiet).unwrap();
        let short = lease(&base, 2, grown(2), &quiet).unwrap();
        assert_ne!(long.dir, short.dir);
        // Slot 1 looks recently used, slot 0 never: slot 0 is the "oldest".
        touch(&short.last_used);
        let b = base.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let l = lease(&b, 2, grown(2), &quiet);
            let _ = tx.send(l.map(|l| l.dir));
        });
        std::thread::sleep(Duration::from_millis(200));
        let freed = short.dir.clone();
        drop(short);
        let started = Instant::now();
        let got = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the waiter never took the freed slot")
            .unwrap();
        assert_eq!(got, freed);
        assert!(started.elapsed() < Duration::from_secs(20));
        drop(long);
    }

    /// With every slot held past the grace, the pool grows: a run takes a slot past them, up
    /// to its most; beyond that it waits for whichever frees first.
    #[test]
    fn a_busy_pool_grows_to_its_most() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("pool");
        let grace = Duration::from_millis(100);
        let first = lease_within(&base, 1, 2, grace, &quiet).unwrap();
        assert_eq!(first.index, 0);
        let started = Instant::now();
        let grown = lease_within(&base, 1, 2, grace, &quiet).unwrap();
        assert_eq!(grown.index, 1, "a slot past the configured one");
        assert!(started.elapsed() >= grace, "after the grace");
        let b = base.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(lease_within(&b, 1, 2, grace, &quiet));
        });
        assert!(
            rx.recv_timeout(grace * 5).is_err(),
            "no third slot: it waits"
        );
        drop(grown);
        let got = rx.recv_timeout(Duration::from_secs(20)).unwrap().unwrap();
        assert_eq!(got.index, 1, "the slot that freed");
        assert_eq!(
            try_lease(&base, 3).map(|l| l.index),
            Some(2),
            "busy runs grow too"
        );
        drop(first);
        assert_eq!(grown_slots(&base), 3);
    }

    /// A pool grows only while its drive has room; of a drive that can't be asked, as if it had.
    #[test]
    fn a_pool_on_a_low_drive_does_not_grow() {
        assert_eq!(most(8, Some((1000, 99))), 8);
        assert_eq!(most(8, Some((1000, 100))), grown(8));
        assert_eq!(most(8, None), grown(8));
        assert_eq!(most(0, Some((1000, 0))), 1);
    }

    #[test]
    fn a_low_drive_takes_fewer_builds() {
        assert_eq!(most_held(8, Some((1000, 100))), None);
        assert_eq!(most_held(8, Some((1000, 99))), Some(grown(8)));
        assert_eq!(most_held(8, Some((1000, 49))), Some(8));
        assert_eq!(most_held(0, Some((1000, 0))), Some(1));
        assert_eq!(most_held(8, None), None);
    }

    /// On a low drive a run waits while other checkouts hold the slots there is room for, goes
    /// on once one is let go or the drive has room, and never waits for ever.
    #[test]
    fn a_run_waits_its_turn_on_a_low_drive() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("pools");
        let quiet = |_: u64, _: u32| {
            crate::notice::Waiting::start(
                Path::new("/nonexistent"),
                "x",
                crate::daemon::slots::drive_state(0, 0),
            )
        };
        let turn = |wait: u64, space: &dyn Fn() -> Option<(u64, u64)>| {
            let t = Instant::now();
            let got = wait_turn(&root, 1, Duration::from_millis(wait), space, &quiet);
            (got, t.elapsed())
        };
        let low = || Some((1000, 1));
        std::fs::create_dir(&root).unwrap();
        assert!(turn(5000, &low).0.is_some(), "nothing is held");
        let other = try_lease(&root.join("other"), 1).unwrap();
        assert_eq!(slots_held(&root), 1);
        let (got, took) = turn(300, &low);
        assert!(got.is_none() && took >= Duration::from_millis(300));
        // Room made meanwhile.
        let since = Instant::now();
        let freed = || {
            Some((
                1000,
                if since.elapsed().as_millis() < 200 {
                    1
                } else {
                    900
                },
            ))
        };
        let (got, took) = turn(20_000, &freed);
        assert!(got.is_none() && took < Duration::from_secs(10));
        // The other build ends; then one waiting run at a time.
        let end = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(other);
        });
        let (got, _) = turn(20_000, &low);
        assert!(got.is_some());
        end.join().unwrap();
        assert!(turn(200, &low).0.is_none(), "the turn is taken");
        drop(got);
        assert!(turn(5000, &low).0.is_some());
    }

    /// Slot dirs made in `base`.
    fn grown_slots(base: &Path) -> usize {
        (0..10)
            .filter(|i| base.join(format!("slot-{i}")).is_dir())
            .count()
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    /// An explicit `--target-dir`, even `<root>/target`, beats the pool's
    /// `CARGO_TARGET_DIR`: the pool steps aside instead of leasing a slot cargo won't use.
    #[test]
    fn explicit_target_dir_steps_aside() {
        let root = Path::new("/nonexistent/ws");
        let own = root.join("target");
        let at = |args: &[OsString], in_project: bool| {
            place(args, in_project, root, OsStr::new("/nonexistent/cargo"))
        };
        for args in [
            os(&["build", "--target-dir", own.to_str().unwrap()]),
            os(&["build", &format!("--target-dir={}", own.display())]),
            os(&["check", "--target-dir", "elsewhere"]),
        ] {
            assert_eq!(at(&args, true), Place::Asked, "{args:?}");
        }
        // cargo metadata can't say (no cargo here): the pool is used.
        assert_eq!(at(&os(&["build"]), true), Place::Slot(None));
        for programs in [
            os(&["run", "--", "--target-dir", "x"]),
            os(&["run", "-q", "serve", "--target-dir", "x"]),
        ] {
            assert_eq!(at(&programs, true), Place::Slot(None));
        }
        assert_eq!(at(&os(&["build"]), false), Place::Asked);
    }

    /// `-m` names the manifest as `--manifest-path` does.
    #[test]
    fn manifest_named_in_every_form() {
        let m = |args: &[&str]| manifest_arg(&os(args));
        for args in [
            &["build", "--manifest-path", "a/Cargo.toml"][..],
            &["build", "--manifest-path=a/Cargo.toml"],
            &["test", "-q", "-m", "a/Cargo.toml", "name"],
            &["run", "-ma/Cargo.toml", "serve"],
        ] {
            assert_eq!(m(args), Some("a/Cargo.toml".into()), "{args:?}");
        }
        assert_eq!(m(&["run", "serve", "-m", "x"]), None);
        assert_eq!(m(&["build", "--message-format", "json"]), None);
    }

    /// A build script gets the target dir the user asked for, not the slot: a cargo it starts
    /// would wait for this build, which waits for it.
    #[test]
    fn build_scripts_get_the_users_target_dir() {
        let asked = |env: &[(&str, &str)]| {
            let env: Vec<(String, OsString)> = env
                .iter()
                .map(|(k, v)| (k.to_string(), OsString::from(v)))
                .collect();
            target_dir_asked(|k| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()))
        };
        let slot = [("CARGO_TARGET_DIR", "/s"), (SLOT_ENV, "/s")];
        assert_eq!(asked(&slot), [("CARGO_TARGET_DIR", None)]);
        let [a, b] = slot;
        assert_eq!(
            asked(&[a, b, (ASKED_TARGET_DIR_ENV, "/mine")]),
            [("CARGO_TARGET_DIR", Some("/mine".into()))]
        );
        // The user's own, with or without a slot of an outer run.
        assert!(asked(&[("CARGO_TARGET_DIR", "/mine")]).is_empty());
        assert!(asked(&[("CARGO_TARGET_DIR", "/mine"), b]).is_empty());
        assert!(asked(&[]).is_empty());
        // Under a cargo that a `cargo run` program started.
        assert_eq!(
            asked(&[
                ("CARGO_BUILD_BUILD_DIR", "/s"),
                ("MMRC_RUN_BUILD_DIR", "/s")
            ]),
            [("CARGO_BUILD_BUILD_DIR", None)]
        );
    }

    /// The profile dir of a run, and the locks of its build and target dirs that another cargo
    /// building the same would hold.
    #[test]
    fn build_locks_follow_profile_and_target() {
        assert_eq!(profile_dir(&os(&["test"])), "debug");
        assert_eq!(profile_dir(&os(&["check", "--release"])), "release");
        assert_eq!(profile_dir(&os(&["run", "-r"])), "release");
        assert_eq!(profile_dir(&os(&["bench"])), "release");
        assert_eq!(profile_dir(&os(&["test", "--profile", "dev"])), "debug");
        assert_eq!(profile_dir(&os(&["test", "--profile=ci"])), "ci");
        assert_eq!(profile_dir(&os(&["run", "--", "--release"])), "debug");
        assert_eq!(profile_dir(&os(&["run", "serve", "-r"])), "debug");
        let (t, b) = (Path::new("/t"), Path::new("/b"));
        assert_eq!(
            build_locks(&os(&["check"]), t, Some(b)),
            [
                PathBuf::from("/b/debug/.cargo-build-lock"),
                PathBuf::from("/t/debug/.cargo-artifact-lock"),
                PathBuf::from("/t/debug/.cargo-lock"),
            ]
        );
        let locks = build_locks(
            &os(&["test", "--target", "x86_64-unknown-linux-gnu"]),
            t,
            None,
        );
        assert!(locks.contains(&PathBuf::from(
            "/t/x86_64-unknown-linux-gnu/debug/.cargo-build-lock"
        )));
        assert!(locks.contains(&PathBuf::from("/t/debug/.cargo-build-lock")));
    }

    /// A lock file another holder has exclusively is held; one held by none, shared, or
    /// missing is not.
    #[test]
    fn held_lock_files() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".cargo-build-lock");
        assert!(!held(&p), "missing");
        let f = open_lock(&p).unwrap();
        assert!(!held(&p), "free");
        assert!(flock(&f, crate::sys::LOCK_SH));
        assert!(!held(&p), "shared");
        assert!(flock(&f, crate::sys::LOCK_UN));
        assert!(flock(&f, crate::sys::LOCK_EX));
        assert!(held(&p), "exclusive");
        drop(f);
        // A program another test starts just then has a copy of it until its `exec`.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while held(&p) {
            assert!(std::time::Instant::now() < deadline, "let go");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Only check, clippy, test, bench, run and nextest's run (not with `--no-run`, nor
    /// `--target-dir`) may build in a slot instead of waiting, whatever options come first.
    #[test]
    fn movable_only_for_unpicked_outputs() {
        for args in [
            os(&["build"]),
            os(&["doc"]),
            os(&["test", "--no-run"]),
            os(&["check", "--target-dir", "x"]),
            os(&["nextest", "list"]),
            os(&["nextest", "run", "--no-run"]),
            os(&["--version"]),
        ] {
            assert!(!movable(&args), "{args:?}");
        }
        for args in [
            os(&["check"]),
            os(&["--config", "a=1", "test", "--", "--no-run"]),
            os(&["+nightly", "nextest", "--no-pager", "run", "-p", "a"]),
        ] {
            assert!(movable(&args), "{args:?}");
        }
    }

    /// nextest's `--profile` is its own; cargo's is `--cargo-profile`. The slot as build dir
    /// goes after its `run`.
    #[test]
    fn nextest_is_read_as_nextest() {
        let p = |a: &[&str]| profile_dir(&os(a));
        assert_eq!(p(&["nextest", "run", "--profile", "ci"]), "debug");
        assert_eq!(p(&["nextest", "run", "--cargo-profile=x"]), "x");
        assert_eq!(p(&["nextest", "run", "--release"]), "release");
        assert!(starts_builds_after(&os(&["nextest", "run", "-p", "a"])));
        assert!(!starts_builds_after(&os(&["test", "-p", "a"])));
        assert_eq!(p(&["test", "--profile", "ci"]), "ci");
        assert_eq!(
            with_slot(
                &os(&["nextest", "run", "-p", "a"]),
                Path::new("/s"),
                &[BUILD_DIR_KEY]
            ),
            os(&[
                "nextest",
                "run",
                "--config",
                "build.build-dir=\"/s\"",
                "-p",
                "a"
            ])
        );
    }

    /// With every slot held, a run also takes its own dir as soon as nobody builds there.
    #[test]
    fn a_free_own_dir_ends_the_wait_for_a_slot() {
        let d = tempfile::tempdir().unwrap();
        let (base, state) = (d.path().join("pool"), d.path().join("state"));
        let own = OwnDir {
            locks: vec![d.path().join("own.lock")],
        };
        let slots: Vec<_> = (0..grown(1))
            .map(|_| try_lease(&base, grown(1)).unwrap())
            .collect();
        let lock = File::create(&own.locks[0]).unwrap();
        assert!(flock(&lock, crate::sys::LOCK_EX));
        let wait = || lease_or_own(&base, grown(1), &own, &state, &quiet).map(|l| l.index);
        std::thread::scope(|s| {
            let got = s.spawn(wait);
            std::thread::sleep(Duration::from_millis(100));
            assert!(!got.is_finished());
            drop(lock);
            assert_eq!(got.join().unwrap(), None);
        });
        drop(slots);
        // A process another test starts just now holds copies of the locks until it execs.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while wait().is_none() {
            assert!(std::time::Instant::now() < until, "a free slot first");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A slot of `n` bytes (a sparse file) under `base`, last used `ago`.
    fn slot_of(base: &Path, i: usize, n: u64, ago: Duration) -> PathBuf {
        let dir = base.join(format!("slot-{i}"));
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        File::create(dir.join("debug/blob"))
            .unwrap()
            .set_len(n)
            .unwrap();
        File::create(dir.with_extension("last-used"))
            .unwrap()
            .set_modified(SystemTime::now() - ago)
            .unwrap();
        dir
    }

    /// A slot leased and let go after the eviction pass sized it is no longer
    /// idle nor least recently used: the pass leaves it.
    #[test]
    fn eviction_leaves_a_slot_used_since_it_was_sized() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("pools/0123456789abcdef");
        let dir = slot_of(&base, 0, 1 << 20, Duration::from_secs(30 * 24 * 3600));
        let slots = all_slots(&d.path().join("pools")).unwrap();
        assert_eq!(slots.len(), 1);
        // A run leases the slot and lets it go (lease and release both touch it).
        let l = lease(&base, 1, grown(1), &quiet).unwrap();
        touch(&l.last_used);
        drop(l);
        remove_slot(&slots[0]);
        assert!(
            dir.join("debug/blob").exists(),
            "a slot in use just now went"
        );
    }

    /// A slot only partly removed counts the bytes that went, so the pass doesn't
    /// go on to evict more slots than the cap needs.
    #[test]
    fn partly_removed_slot_counts_what_went() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let base = pools.join("0123456789abcdef");
        let dir = slot_of(&base, 0, 1 << 20, Duration::from_secs(60));
        File::create(base.join("slot-0.lock")).unwrap();
        // The slot's contents can go, but not the slot dir itself (its parent is read-only).
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o555)).unwrap();
        let cfg = Config {
            pool_root: Some(pools.clone()),
            pool_max_gb: Some(0),
            ..Config::default()
        };
        let freed = evict_pools(&cfg);
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(dir.exists() && !dir.join("debug").exists());
        assert_eq!(freed.unwrap(), 1 << 20);
        assert_eq!(pool_bytes(&cfg), 0);
    }

    /// On a nearly full drive the least recently used slots go until what it is short of is
    /// freed, though all fit in what pools may take; never one used in the last ten minutes.
    #[test]
    fn a_short_drive_takes_the_least_recently_used_slots() {
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let slot = |n: u32, minutes: u64| {
            let base = pools.join(format!("{n:016x}"));
            slot_of(&base, 0, 1 << 20, Duration::from_secs(minutes * 60))
        };
        let (oldest, old, fresh) = (slot(1, 60), slot(2, 30), slot(3, 2));
        let cfg = Config {
            pool_root: Some(pools.clone()),
            pool_max_gb: Some(1),
            ..Config::default()
        };
        assert_eq!(evict_pools(&cfg).unwrap(), 0, "all fit");
        assert_eq!(evict_pools_short(&cfg, 1).unwrap(), 1 << 20);
        assert!(!oldest.exists() && old.exists() && fresh.exists());
        assert_eq!(evict_pools_short(&cfg, 1 << 30).unwrap(), 1 << 20);
        assert!(!old.exists() && fresh.exists(), "used just now");
        // One never sized goes too, and what stays is not sized while the drive is short.
        let unknown = slot(4, 30);
        SLOT_SIZES.lock().unwrap().remove(&fresh);
        evict_pools_short(&cfg, 1 << 60).unwrap();
        assert!(!unknown.exists() && fresh.exists());
        assert!(!SLOT_SIZES.lock().unwrap().contains_key(&fresh));
    }

    /// A pass each minute does not walk a slot again that nobody used since.
    #[test]
    fn a_slot_is_walked_once_while_it_is_not_used() {
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let base = pools.join("0123456789abcdef");
        let dir = slot_of(&base, 0, 1 << 20, Duration::from_secs(60));
        let size = || all_slots(&pools).unwrap()[0].bytes;
        assert_eq!(size(), 1 << 20);
        std::fs::write(dir.join("debug/more"), "more").unwrap();
        assert_eq!(size(), 1 << 20, "as known");
        let long_ago = Instant::now().checked_sub(SIZE_HOLDS.0).unwrap();
        SLOT_SIZES.lock().unwrap().get_mut(&dir).unwrap().at = long_ago;
        assert_eq!(size(), 1 << 20, "not used since");
        File::create(dir.with_extension("last-used")).unwrap();
        assert_eq!(size(), (1 << 20) + 4);
    }

    /// A pool base for checkout `root` (made, then deleted) under `pools`, used once: slot 0
    /// holds a target dir.
    fn deleted_checkout_pool(pools: &Path, root: &Path) -> PathBuf {
        std::fs::create_dir_all(root).unwrap();
        let base = checkout_dir(pools, root);
        let l = lease(&base, 1, grown(1), &quiet).unwrap();
        record_root(&base, root);
        std::fs::create_dir_all(l.dir.join("debug")).unwrap();
        drop(l);
        std::fs::remove_dir(root).unwrap();
        assert_eq!(stale_bases(pools), std::slice::from_ref(&base));
        base
    }

    /// [`reclaim_stale`] until `done` (at most 20 times): a process another test spawns holds
    /// copies of this process's open files (lock files included) until it execs, so a lock
    /// taken without blocking can fail for a moment.
    fn reclaim_until(pools: &Path, done: &dyn Fn(&Reclaimed) -> bool) -> Reclaimed {
        let mut r = reclaim_stale(pools);
        for _ in 0..20 {
            if done(&r) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            r = reclaim_stale(pools);
        }
        r
    }

    /// A run that leases a slot while `clean` reclaims its (stale) pool base is
    /// never deleted under it: the reclaim holds the base, the run waits, then builds in a
    /// fresh base.
    #[test]
    fn reclaim_never_deletes_a_pool_leased_meanwhile() {
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let base = deleted_checkout_pool(&pools, &d.path().join("wt"));
        let (tx, rx) = std::sync::mpsc::channel();
        let r = reclaim_stale_with(&pools, &mut |b| {
            assert_eq!(b, base);
            let (b, tx) = (base.clone(), tx.clone());
            let (started_tx, started) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let l = lease(&b, 1, grown(1), &quiet).unwrap();
                let _ = started_tx.send(());
                let _ = tx.send(l);
            });
            // Give the run time to take a slot if it can.
            let _ = started.recv_timeout(Duration::from_millis(300));
        });
        let l = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(
            l.dir.is_dir(),
            "the run's slot was deleted under it ({r:?})"
        );
        assert!(still_at(&l._base, &base.join(BASE_LOCK)));
        if r.pools == 1 {
            assert!(
                !l.dir.join("debug").exists(),
                "the run builds in a fresh base"
            );
        }
    }

    /// A checkout made again at the same path while `clean` runs keeps its pool.
    #[test]
    fn recreated_checkout_keeps_its_pool() {
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let root = d.path().join("wt");
        let base = deleted_checkout_pool(&pools, &root);
        let r = reclaim_stale_with(&pools, &mut |_| std::fs::create_dir(&root).unwrap());
        assert_eq!((r.pools, r.freed), (0, 0), "{r:?}");
        assert!(base.join("slot-0/debug").is_dir());
    }

    /// In a stale base someone leases, the free slots are emptied but their lock
    /// files stay, so a run waiting on one never shares its slot with a later run.
    #[test]
    fn reclaim_keeps_slot_lock_files() {
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let base = deleted_checkout_pool(&pools, &d.path().join("wt"));
        // A run still holds one slot (its cwd survived the checkout); the other is free.
        let held = lease(&base, 2, grown(2), &quiet).unwrap();
        let free = lease(&base, 2, grown(2), &quiet).unwrap();
        std::fs::create_dir_all(free.dir.join("debug")).unwrap();
        let free_lock = free.dir.with_extension("lock");
        let free_dir = free.dir.clone();
        drop(free);
        let waiter = open_lock(&free_lock).unwrap();
        let r = reclaim_until(&pools, &|_| !free_dir.exists());
        assert_eq!(r.pools, 0, "{r:?}");
        assert!(r.leased >= 1, "{r:?}");
        assert!(held.dir.is_dir());
        assert!(!free_dir.exists(), "{r:?}");
        assert!(
            still_at(&waiter, &free_lock),
            "a slot's lock file was replaced"
        );
    }

    /// A checkout on a volume that is not mounted (its nearest existing ancestor is
    /// on another device) or that can't be read is not gone; one deleted from its volume is.
    #[test]
    fn unmounted_or_unreadable_checkout_is_not_gone() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let pools = d.path().join("pools");
        let base = deleted_checkout_pool(&pools, &d.path().join("wt"));
        let dev = recorded_dev(&base).expect("device recorded");
        std::fs::write(base.join(ROOT_DEV_FILE), (dev + 1).to_string()).unwrap();
        assert!(
            stale_pools(&pools).is_empty(),
            "an unmounted volume's checkout"
        );
        std::fs::write(base.join(ROOT_DEV_FILE), dev.to_string()).unwrap();
        assert_eq!(stale_bases(&pools), std::slice::from_ref(&base));
        // A checkout that can't be read (EACCES), not missing.
        let locked = d.path().join("locked");
        let root = locked.join("wt");
        std::fs::create_dir_all(&root).unwrap();
        let other = checkout_dir(&pools, &root);
        std::fs::create_dir_all(&other).unwrap();
        record_root(&other, &root);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let stale = stale_bases(&pools);
        let r = reclaim_until(&pools, &|r| r.pools == 1);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(stale, std::slice::from_ref(&base));
        assert_eq!(r.pools, 1, "{r:?}");
        assert!(other.exists() && !base.exists());
    }

    /// The pool reads cargo's `-C` as the shim does, `-Cdir` included.
    #[test]
    fn run_dir_reads_every_directory_form() {
        let cwd = std::env::current_dir().unwrap();
        for args in [
            os(&["-Zunstable-options", "-C../other", "build"]),
            os(&["-Zunstable-options", "-C", "../other", "build"]),
            os(&["--directory=../other", "build"]),
        ] {
            assert_eq!(run_dir(&args), cwd.join("../other"), "{args:?}");
        }
        assert_eq!(run_dir(&os(&["build", "--", "-C", "x"])), cwd);
    }

    /// The wait that ends signal forwarding outlasts a stopped child (macOS reports
    /// a stop through `waitid(WEXITED)` too), and ends when it exits, leaving it unreaped.
    #[test]
    fn wait_exited_outlasts_a_stopped_child() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as crate::sys::Pid;
        // SAFETY: our child, not reaped yet.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(wait_exited(pid));
        });
        let early = rx.recv_timeout(Duration::from_millis(500));
        // SAFETY: our child, still unreaped.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGCONT);
        }
        assert!(early.is_err(), "returned for a stopped child");
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(Some(2)));
        assert!(!child.wait().unwrap().success());
    }
}
