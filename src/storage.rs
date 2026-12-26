//! The storage folder: one folder or drive per machine for the
//! store, the target-dir pools, peers' scratch dirs and an opted-in global build dir.
//!
//! - [`migrate`] moves what the state dir (or an earlier storage folder) holds into a new one:
//!   the store by a rename on the same volume, else by a copy that is verified (each file hashed
//!   as written and read back) before the old store is removed; pools by a rename on the same
//!   volume (each checkout's slots locked first, a busy one left for a later run), else removed
//!   (they rebuild from the store at clone speed); the old scratch dir removed.
//! - Setup holds `<state dir>/storage.lock` while it migrates ([`migration_lock`]); a daemon
//!   with a storage folder waits on it as it starts ([`wait_for_migration`]), so it never opens
//!   a store that is being moved.
//! - [`build_dir_file`]: the cargo config `mmrc setup --build-dir` writes on the storage
//!   drive, included optionally from `$CARGO_HOME/config.toml`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// `<chosen folder>/<STORAGE_SUBDIR>`: the folder mmrc keeps its storage in, inside the
/// folder the user chose: never the chosen folder's own children,
/// so a `scratch` or `store` of the user's on a drive is never taken over. `mmrc setup`
/// makes it and marks it ([`make_owned`]); nothing adopts one it did not make.
pub const STORAGE_SUBDIR: &str = "mmrc";

/// `<owned folder>/<READY_MARKER>`: mmrc made the folder and its store is in place. Without
/// it the storage counts as missing ([`is_ready`]): a drive unplugged, an unmounted mount point
/// (whose empty dir has no such file), a move not finished.
pub const READY_MARKER: &str = ".mmrc-storage";

/// `<owned folder>/<MOVING_MARKER>`: mmrc made the folder, and a move into it has not
/// finished: daemons and pools keep out of it until [`mark_ready`] (rerun `mmrc setup`).
pub const MOVING_MARKER: &str = ".mmrc-storage-moving";

/// The folder mmrc keeps its storage in, for the chosen folder `chosen`.
pub fn owned_in(chosen: &Path) -> PathBuf {
    chosen.join(STORAGE_SUBDIR)
}

#[cfg(test)]
thread_local! {
    /// Tests: [`is_ready`] can't read the folder this many times on this thread.
    pub(crate) static UNREADABLE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether `owned` is a storage folder mmrc made whose store is in place: marked
/// [`READY_MARKER`], and this user's ([`belongs_to_me`]). One that can't be read is not.
pub fn is_ready(owned: &Path) -> bool {
    #[cfg(test)]
    if UNREADABLE.with(|n| n.replace(n.get().saturating_sub(1))) > 0 {
        return false;
    }
    has_marker(owned, READY_MARKER) && belongs_to_me(owned)
}

/// Whether mmrc made `owned` (ready, or a move into it under way) for this user: marked, and
/// this user's ([`belongs_to_me`]).
pub fn is_ours(owned: &Path) -> bool {
    marked(owned) && belongs_to_me(owned)
}

/// Whether `owned` holds either marker.
fn marked(owned: &Path) -> bool {
    has_marker(owned, READY_MARKER) || has_marker(owned, MOVING_MARKER)
}

/// Whether `owned` is a dir and `owned/<name>` a regular file, neither of them a symlink.
fn has_marker(owned: &Path, name: &str) -> bool {
    fs::symlink_metadata(owned).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(owned.join(name)).is_ok_and(|m| m.file_type().is_file())
}

/// `<parent>/.<name><MAKING>`: where [`make_owned`] builds the storage folder `<parent>/<name>`
/// before renaming it into place, so that folder is never there unmarked.
const MAKING: &str = ".making";

/// Whether `owned` is a dir, not a symlink, that belongs to this user
/// ([`crate::sys::fs::is_mine`]): a marker copied into another user's dir does not make it
/// ours.
fn belongs_to_me(owned: &Path) -> bool {
    fs::symlink_metadata(owned).is_ok_and(|m| m.is_dir()) && crate::sys::fs::is_mine(owned)
}

/// Whether no one but its owner may enter `owned` by its mode (Unix: no group or other bits);
/// on Windows, where its access list says who, always.
fn private_mode(owned: &Path) -> bool {
    use crate::sys::fs::PermissionsExt;
    cfg!(windows) || fs::metadata(owned).is_ok_and(|m| m.permissions().mode() & 0o077 == 0)
}

/// Make `owned` (its parent exists), private to the user (mode 0700), marked [`MOVING_MARKER`]:
/// built aside ([`MAKING`]) and renamed into place, so a run cut short leaves no unmarked
/// `owned`, and what it left aside is cleared by the next. One mmrc made already is kept, made
/// private again if another user could get in (where the filesystem has permissions). A marked
/// dir of another user's, or any dir there that mmrc did not make, is an error: it is never
/// adopted.
pub fn make_owned(owned: &Path) -> io::Result<()> {
    use crate::sys::fs::DirBuilderExt;
    if marked(owned) {
        if !belongs_to_me(owned) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} belongs to another user: move it away, or pick another folder",
                    owned.display()
                ),
            ));
        }
        if crate::sys::fs::others_can_write(owned)?.is_some() || !private_mode(owned) {
            let _ = crate::sys::fs::make_private(owned);
        }
        return Ok(());
    }
    let not_ours = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} is there already and mmrc did not make it (no {READY_MARKER}): move it \
                 away, or pick another folder",
                owned.display()
            ),
        )
    };
    if fs::symlink_metadata(owned).is_ok() {
        return Err(not_ours());
    }
    let (Some(parent), Some(name)) = (owned.parent(), owned.file_name()) else {
        return Err(io::Error::other(format!(
            "{}: not a folder in a folder",
            owned.display()
        )));
    };
    let mut aside = std::ffi::OsString::from(".");
    aside.push(name);
    aside.push(MAKING);
    let aside = parent.join(aside);
    clear_aside(&aside)?;
    fs::DirBuilder::new().mode(0o700).create(&aside)?;
    let made = (if cfg!(windows) {
        crate::sys::fs::make_private(&aside)
    } else {
        Ok(())
    })
    .and_then(|()| write_marker(&aside, MOVING_MARKER))
    .and_then(|()| {
        if fs::symlink_metadata(owned).is_ok() {
            return Err(not_ours());
        }
        fs::rename(&aside, owned)
    });
    if made.is_err() {
        let _ = clear_aside(&aside);
    }
    made
}

/// Remove `aside` ([`make_owned`]'s folder, left by a run cut short) when it holds only
/// markers and their temporary files; one that holds anything else, or is no folder, is an
/// error.
fn clear_aside(aside: &Path) -> io::Result<()> {
    let foreign = |what: String| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} {what}, which mmrc did not put there: move it away",
                aside.display()
            ),
        )
    };
    match fs::symlink_metadata(aside) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) if !m.is_dir() => return Err(foreign("is there already".into())),
        Ok(_) => {}
    }
    let names = fs::read_dir(aside)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    if let Some(n) = names
        .iter()
        .find(|n| !n.to_string_lossy().starts_with(READY_MARKER))
    {
        return Err(foreign(format!("holds {n:?}")));
    }
    for n in names {
        fs::remove_file(aside.join(n))?;
    }
    fs::remove_dir(aside)
}

#[cfg(test)]
thread_local! {
    /// Makes [`write_marker`] fail on this thread, for tests.
    static MARKER_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Mark `owned` ready ([`READY_MARKER`]): its store is in place.
pub fn mark_ready(owned: &Path) -> io::Result<()> {
    write_marker(owned, READY_MARKER)?;
    match fs::remove_file(owned.join(MOVING_MARKER)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Write marker `name` in `owned`: a new file under a temporary name, renamed over the marker,
/// so a symlink there is replaced, never written through.
fn write_marker(owned: &Path, name: &str) -> io::Result<()> {
    use crate::sys::fs::OpenOptionsExt;
    #[cfg(test)]
    if MARKER_FAILS.with(std::cell::Cell::get) {
        return Err(io::Error::other("no space left"));
    }
    let tmp = owned.join(format!("{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(
                b"mmrc's storage folder, made by `mmrc setup --storage`: the store, target-dir \
                  pools, scratch and build dirs.\n",
            )
        })
        .and_then(|()| fs::rename(&tmp, owned.join(name)));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// `<storage>/<BUILD_DIR_FILE>`: the opted-in build dir's cargo config.
pub const BUILD_DIR_FILE: &str = "cargo-build-dir.toml";

/// `<state dir>/<MIGRATION_LOCK>`: held while storage is being moved.
pub const MIGRATION_LOCK: &str = "storage.lock";

/// The text of [`BUILD_DIR_FILE`] for storage folder `storage`: each workspace's intermediates
/// in `<storage>/build/<its path hash>` (named without the `\\?\` prefix of a Windows path,
/// under which cargo's `/` is no separator); final binaries stay in its `./target`.
pub fn build_dir_text(storage: &Path) -> String {
    format!(
        "# Written by `mmrc setup --build-dir`: cargo's intermediate files for every \
         workspace go to\n# the storage drive. `include`d optionally from \
         $CARGO_HOME/config.toml: with the drive\n# unplugged cargo skips this file and builds in \
         ./target. `mmrc uninstall` removes the include.\n[build]\nbuild-dir = {}\n",
        toml_string(&format!(
            "{}/{{workspace-path-hash}}",
            crate::sys::fs::simplified(&storage.join("build")).display()
        ))
    )
}

/// `s` as a TOML basic string.
fn toml_string(s: &str) -> String {
    toml_edit::Value::from(s).to_string().trim().to_string()
}

/// Write [`BUILD_DIR_FILE`] in `storage` (which must exist): its path.
pub fn build_dir_file(storage: &Path) -> io::Result<PathBuf> {
    let file = storage.join(BUILD_DIR_FILE);
    crate::cargo_config::replace(&file, &build_dir_text(storage))?;
    Ok(file)
}

/// Take [`MIGRATION_LOCK`] in `state_dir` exclusively, waiting for another holder: held until
/// the file is dropped.
pub fn migration_lock(state_dir: &Path) -> io::Result<File> {
    crate::config::create_state_dir(state_dir)?;
    let f = crate::pool::open_lock(&state_dir.join(MIGRATION_LOCK))?;
    lock(&f, crate::sys::LOCK_EX)?;
    Ok(f)
}

/// Wait while a migration holds [`MIGRATION_LOCK`] in `state_dir` (none: at once).
pub fn wait_for_migration(state_dir: &Path) {
    let Ok(f) = File::open(state_dir.join(MIGRATION_LOCK)) else {
        return;
    };
    let _ = lock(&f, crate::sys::LOCK_SH);
}

fn lock(f: &File, op: i32) -> io::Result<()> {
    loop {
        match crate::sys::flock(f, op) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() != io::ErrorKind::Interrupted => return Err(e),
            Err(_) => {}
        }
    }
}

/// Where things are, before or after a move.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Places {
    pub store: PathBuf,
    pub pools: PathBuf,
    pub scratch: PathBuf,
    /// The storage folder mmrc owns that holds them ([`owned_in`]); `None`: the state dir.
    #[serde(default)]
    pub folder: Option<PathBuf>,
}

/// `p` with its nearest existing ancestor resolved (symlinks, and the case a case-insensitive
/// volume stores), the rest as it is: two spellings of one folder resolve alike.
pub fn resolved(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut q = p;
    loop {
        if let Ok(mut c) = fs::canonicalize(q) {
            for r in rest.iter().rev() {
                c.push(r);
            }
            return c;
        }
        match (q.parent(), q.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name.to_os_string());
                q = up;
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// Why moving `from` into `to` is refused, if it is: a new place inside an old
/// place that moves, or holding one (a scratch removal would delete the moved store; a rename
/// into its own subdir fails half-way), or a new storage folder inside, or holding, one of
/// `keep_out` (the state dir). Places resolved alike are one place, which does not move.
pub fn overlap(from: &Places, to: &Places, keep_out: &[&Path]) -> Option<String> {
    let pairs = [
        ("store", &from.store, &to.store),
        ("pools", &from.pools, &to.pools),
        ("scratch", &from.scratch, &to.scratch),
    ];
    let mut new: Vec<PathBuf> = pairs.iter().map(|(_, _, b)| resolved(b)).collect();
    new.extend(to.folder.as_deref().map(resolved));
    let clash = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    for (what, a, b) in pairs {
        let old = resolved(a);
        if old == resolved(b) {
            continue;
        }
        if let Some(n) = new.iter().find(|n| clash(n, &old)) {
            return Some(format!(
                "{} and the old {what} {} are inside one another",
                n.display(),
                old.display()
            ));
        }
    }
    let folder = to.folder.as_deref().map(resolved)?;
    keep_out.iter().map(|k| resolved(k)).find_map(|k| {
        clash(&folder, &k).then(|| {
            format!(
                "{} and mmrc's state dir {} are inside one another",
                folder.display(),
                k.display()
            )
        })
    })
}

/// `<state dir>/<PENDING_FILE>`: the places a move started from that it has not finished
/// with: written before the config names the new place, cleared once all is
/// moved, so rerunning `mmrc setup` finishes it.
pub const PENDING_FILE: &str = "storage-move.toml";

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct PendingFile {
    #[serde(default)]
    from: Vec<Places>,
}

/// The places of moves not finished, in `state_dir` ([`PENDING_FILE`]).
pub fn pending(state_dir: &Path) -> io::Result<Vec<Places>> {
    let text = match fs::read_to_string(state_dir.join(PENDING_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    toml::from_str::<PendingFile>(&text)
        .map(|f| f.from)
        .map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{}: {}",
                    state_dir.join(PENDING_FILE).display(),
                    e.message()
                ),
            )
        })
}

/// Record `from` as the moves not finished in `state_dir` (none: the file removed).
pub fn set_pending(state_dir: &Path, from: &[Places]) -> io::Result<()> {
    let file = state_dir.join(PENDING_FILE);
    if from.is_empty() {
        return match fs::remove_file(&file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let text = toml::to_string(&PendingFile {
        from: from.to_vec(),
    })
    .map_err(io::Error::other)?;
    crate::cargo_config::replace(&file, &text)
}

/// What is left in an old storage folder `owned` once everything moved out of it: its markers
/// go, and so does the folder if nothing else is in it. The names of what is left (cargo's
/// build dir from before the move: a build may be running there, so it is never removed here).
pub fn retire(owned: &Path) -> io::Result<Vec<String>> {
    if !is_ours(owned) {
        return Ok(Vec::new());
    }
    // The markers, their temporary files ([`write_marker`]) and Finder's file.
    let marker = |n: &str| n.starts_with(READY_MARKER) || n == ".DS_Store";
    let (markers, left): (Vec<String>, Vec<String>) = fs::read_dir(owned)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .partition(|n| marker(n));
    if !left.is_empty() {
        return Ok(left);
    }
    for m in markers {
        let _ = fs::remove_file(owned.join(m));
    }
    match fs::remove_dir(owned) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(Vec::new()),
    }
}

/// The mount point in `/etc/fstab` that `p` is in (or is) and that is not mounted now:
/// its dir on the root filesystem stays, empty, so a folder made there would fill the
/// root disk and be hidden once the volume mounts. Linux only (`/Volumes/<name>` on macOS goes
/// when its drive does).
pub fn unmounted_mount_point(p: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let fstab = fs::read_to_string("/etc/fstab").unwrap_or_default();
        let mounted = fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .map(|t| mountinfo_points(&t));
        unmounted_in(&resolved(p), &fstab, mounted.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = p;
        None
    }
}

/// [`unmounted_mount_point`] of `p` for fstab text `fstab` and the mount points mounted now
/// (`None`: unknown, so a mount point counts as mounted while it is on another device than
/// its parent).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn unmounted_in(p: &Path, fstab: &str, mounted: Option<&[PathBuf]>) -> Option<PathBuf> {
    let is_mounted = |m: &Path| match mounted {
        Some(list) => list.iter().any(|x| x == m),
        None => match (crate::store::device_of(m), m.parent()) {
            (Some(d), Some(up)) => crate::store::device_of(up) != Some(d),
            _ => false,
        },
    };
    fstab_points(fstab)
        .into_iter()
        .filter(|m| m != Path::new("/") && p.starts_with(m))
        .find(|m| !is_mounted(m))
}

/// The mount points (second field) of fstab text, octal escapes (`\040`) decoded.
fn fstab_points(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().nth(1))
        .filter(|m| m.starts_with('/'))
        .map(unescape_mount)
        .collect()
}

/// The mount points (fifth field) of `/proc/self/mountinfo` text.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn mountinfo_points(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(unescape_mount)
        .collect()
}

/// A mount table path with its `\ooo` octal escapes decoded.
pub(crate) fn unescape_mount(s: &str) -> PathBuf {
    use crate::sys::fs::OsStringExt;
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let oct = b
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match (b[i], oct) {
            (b'\\', Some(d)) => {
                out.push(d.iter().fold(0u8, |a, c| a.wrapping_mul(8) + (c - b'0')));
                i += 4;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

/// How the store moved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreMove {
    /// Nothing to move (no old store, or it is the new one).
    Nothing,
    /// Renamed (same volume).
    Renamed,
    /// Copied (another volume), verified, and the old one removed: its bytes.
    Copied(u64),
    /// A non-empty store is at the new place already: the old one is left where it is.
    LeftOld(PathBuf),
}

/// What [`migrate`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    pub store: StoreMove,
    /// Checkout pools renamed into the new pool root, and removed (another volume).
    pub pools_moved: usize,
    pub pools_removed: usize,
    /// Checkout pools in use (a slot locked by a running `mmrc cargo`): left in place.
    pub pools_busy: Vec<PathBuf>,
}

/// Move `from` into `to` (see the module doc). `progress` is told each step, a line each.
pub fn migrate(from: &Places, to: &Places, progress: &mut dyn FnMut(&str)) -> io::Result<Moved> {
    migrate_with(from, to, &crate::store::same_device, progress)
}

/// [`migrate`], with `same(a, b)` saying whether two paths are on one volume (tests).
pub fn migrate_with(
    from: &Places,
    to: &Places,
    same: &dyn Fn(&Path, &Path) -> bool,
    progress: &mut dyn FnMut(&str),
) -> io::Result<Moved> {
    if let Some(why) = overlap(from, to, &[]) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    let store = move_store(&from.store, &to.store, same, progress)?;
    let (pools_moved, pools_removed, pools_busy) =
        move_pools(&from.pools, &to.pools, same, progress)?;
    if resolved(&from.scratch) != resolved(&to.scratch) && from.scratch.exists() {
        progress(&format!("removing {}", from.scratch.display()));
        remove_tree(&from.scratch)?;
    }
    Ok(Moved {
        store,
        pools_moved,
        pools_removed,
        pools_busy,
    })
}

/// Whether `dir` holds no regular file but those of an empty store a daemon made or a clean
/// left. One that can't be read through is an error, not empty.
fn holds_no_files(dir: &Path) -> io::Result<bool> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let empty = if e.file_type()?.is_dir() {
            holds_no_files(&e.path())?
        } else {
            [
                crate::store::STORE_MARKER,
                crate::store::BOOT_FILE,
                crate::store::SCRUB_CURSOR,
                crate::store::INDEX_FILE,
                ".DS_Store",
            ]
            .iter()
            .any(|n| e.file_name() == *n)
        };
        if !empty {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `<dir>/<name of p><suffix>`: a name beside `p`.
fn beside(p: &Path, suffix: &str) -> PathBuf {
    let name = p
        .file_name()
        .map_or_else(|| "store".into(), |n| n.to_string_lossy());
    p.with_file_name(format!("{name}{suffix}"))
}

/// Where a copy of the store is made before it is renamed into place ([`move_store`]); one a
/// killed run left is made again.
const STAGING: &str = ".migrating";
/// What the old store is renamed to once its copy is in place, then removed; one a run could
/// not remove whole is removed by the next.
const REMOVING: &str = ".removing";

fn move_store(
    old: &Path,
    new: &Path,
    same: &dyn Fn(&Path, &Path) -> bool,
    progress: &mut dyn FnMut(&str),
) -> io::Result<StoreMove> {
    let trash = beside(old, REMOVING);
    if trash.exists() {
        progress(&format!("removing {}", trash.display()));
        remove_tree(&trash)?;
    }
    let empty = |dir: &Path| {
        holds_no_files(dir)
            .map_err(|e| io::Error::new(e.kind(), format!("reading {}: {e}", dir.display())))
    };
    if resolved(old) == resolved(new) || !old.is_dir() || empty(old)? {
        return Ok(StoreMove::Nothing);
    }
    if new.exists() {
        if !empty(new)? {
            return Ok(StoreMove::LeftOld(old.to_path_buf()));
        }
        remove_tree(new)?;
    }
    if let Some(parent) = new.parent() {
        fs::create_dir_all(parent)?;
    }
    if same(old, new.parent().unwrap_or(new)) {
        progress(&format!("moving {} to {}", old.display(), new.display()));
        fs::rename(old, new)?;
        return Ok(StoreMove::Renamed);
    }
    // Only setup moves, under the migration lock: a staging copy there is a killed run's.
    let staging = beside(new, STAGING);
    if staging.exists() {
        remove_tree(&staging)?;
    }
    progress(&format!(
        "copying {} to {} (another drive: each file is verified)",
        old.display(),
        new.display()
    ));
    let mut bytes = 0;
    if let Err(e) = copy_tree(old, &staging, &mut bytes) {
        let _ = remove_tree(&staging);
        return Err(io::Error::new(
            e.kind(),
            format!(
                "copying {} to {}: {e} ({} is kept as it was)",
                old.display(),
                new.display(),
                old.display()
            ),
        ));
    }
    fs::rename(&staging, new)?;
    progress(&format!("removing {}", old.display()));
    let gone = fs::rename(old, &trash).and_then(|()| remove_tree(&trash));
    if let Err(e) = gone {
        return Err(io::Error::new(
            e.kind(),
            format!(
                "the store was copied to {}, but removing the old one failed: {e}",
                new.display()
            ),
        ));
    }
    Ok(StoreMove::Copied(bytes))
}

/// Copy dir `src` to the new dir `dst`: dirs (mode kept), regular files (mode and mtime kept,
/// each hashed as written and read back: a mismatch is an error), symlinks as links. Adds the
/// bytes copied to `bytes`.
fn copy_tree(src: &Path, dst: &Path, bytes: &mut u64) -> io::Result<()> {
    use crate::sys::fs::{DirBuilderExt, PermissionsExt};
    let mode = fs::metadata(src)?.permissions().mode() & 0o7777;
    fs::DirBuilder::new().mode(0o700).create(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let t = e.file_type()?;
        if t.is_dir() {
            copy_tree(&from, &to, bytes)?;
        } else if t.is_symlink() {
            crate::sys::fs::symlink(fs::read_link(&from)?, &to)?;
        } else if t.is_file() {
            *bytes += copy_verified(&from, &to)?;
        }
    }
    crate::sys::fs::set_mode(dst, mode)
}

/// Copy file `src` to the new file `dst`, verified: the bytes written hash to what was read,
/// read back from `dst`. Mode and mtime kept. Returns its length.
fn copy_verified(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut from = File::open(src)?;
    let md = from.metadata()?;
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let k = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..k])?;
        h.update(&buf[..k]);
        n += k as u64;
    }
    to.sync_all()?;
    drop(to);
    let mut back = blake3::Hasher::new();
    back.update_reader(File::open(dst)?)?;
    if back.finalize() != h.finalize() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} does not read back as written", dst.display()),
        ));
    }
    fs::set_permissions(dst, md.permissions())?;
    let f = File::options().write(true).open(dst).or_else(|_| {
        // A read-only copy (a store blob): its mtime is set through a writable moment.
        crate::sys::fs::set_mode(dst, 0o600)?;
        let f = File::options().write(true).open(dst);
        fs::set_permissions(dst, md.permissions())?;
        f
    });
    if let (Ok(f), Ok(m)) = (f, md.modified()) {
        let _ = f.set_modified(m);
    }
    Ok(n)
}

/// Remove `p` and everything in it, following no link; read-only dirs (on Windows, where some
/// drives refuse to remove them, read-only files too) are made writable first.
fn remove_tree(p: &Path) -> io::Result<()> {
    match fs::remove_dir_all(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            make_writable(p);
            match fs::remove_dir_all(p) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }
}

fn make_writable(p: &Path) {
    let Ok(m) = fs::symlink_metadata(p) else {
        return;
    };
    if m.is_dir() {
        let _ = crate::sys::fs::set_mode(p, 0o700);
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                make_writable(&e.path());
            }
        }
    } else if cfg!(windows) && m.is_file() {
        let _ = crate::sys::fs::set_mode(p, 0o600);
    }
}

/// Move each checkout pool (`<old>/<hash>`) whose slots are all free: renamed into `new` on the
/// same volume, else removed. Busy ones are left and listed. `old` itself goes once empty.
fn move_pools(
    old: &Path,
    new: &Path,
    same: &dyn Fn(&Path, &Path) -> bool,
    progress: &mut dyn FnMut(&str),
) -> io::Result<(usize, usize, Vec<PathBuf>)> {
    let (mut moved, mut removed, mut busy) = (0, 0, Vec::new());
    if resolved(old) == resolved(new) || !old.is_dir() {
        return Ok((0, 0, busy));
    }
    let rename = same(old, new.parent().unwrap_or(new));
    for e in fs::read_dir(old)?.flatten() {
        let ck = e.path();
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(held) = lock_slots(&ck)? else {
            busy.push(ck);
            continue;
        };
        let dst = new.join(e.file_name());
        if rename && !dst.exists() {
            fs::create_dir_all(new)?;
            // Windows renames no dir with a file open in it: the locks go first there, and a
            // pool a lease opened meanwhile is busy.
            if cfg!(windows) {
                drop(held);
            }
            match fs::rename(&ck, &dst) {
                Ok(()) => moved += 1,
                Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied => {
                    busy.push(ck)
                }
                Err(e) => return Err(e),
            }
        } else {
            remove_tree(&ck)?;
            removed += 1;
        }
    }
    if moved + removed > 0 {
        progress(&format!(
            "pools: {moved} moved, {removed} removed (they rebuild from the store), {} in use",
            busy.len()
        ));
    }
    if busy.is_empty() {
        let _ = fs::remove_dir(old);
    }
    Ok((moved, removed, busy))
}

/// Checkout pool `ck` locked as a reclaim locks it: its base lock
/// ([`crate::pool::BASE_LOCK`], which every lease holds shared) exclusively, then every
/// `slot-*.lock`, without waiting: `None` if one is held. Held, no lease can start in it.
fn lock_slots(ck: &Path) -> io::Result<Option<Vec<File>>> {
    let base_path = ck.join(crate::pool::BASE_LOCK);
    let base = crate::pool::open_lock(&base_path)?;
    if !crate::pool::flock(&base, crate::sys::LOCK_EX | crate::sys::LOCK_NB)
        || !crate::pool::still_at(&base, &base_path)
    {
        return Ok(None);
    }
    let mut held = vec![base];
    for e in fs::read_dir(ck)?.flatten() {
        let n = e.file_name();
        let n = n.to_string_lossy();
        if !(n.starts_with("slot-") && n.ends_with(".lock")) {
            continue;
        }
        let f = File::open(e.path())?;
        if !crate::pool::flock(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB) {
            return Ok(None);
        }
        held.push(f);
    }
    Ok(Some(held))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn places(root: &Path) -> Places {
        Places {
            store: root.join("store"),
            pools: root.join("pools"),
            scratch: root.join("scratch"),
            folder: None,
        }
    }

    /// A store with a read-only blob, an entry and a marker; a pool with two checkouts, one
    /// slot of the second held; a scratch dir.
    fn fill(root: &Path) -> File {
        let s = root.join("store");
        for d in crate::store::STORE_PARTS {
            fs::create_dir_all(s.join(d)).unwrap();
        }
        fs::write(s.join("blobs/ab"), b"blob bytes").unwrap();
        crate::sys::fs::set_mode(&s.join("blobs/ab"), 0o444).unwrap();
        fs::write(s.join("entries/cd"), b"entry").unwrap();
        fs::write(s.join(crate::store::STORE_MARKER), b"m").unwrap();
        for ck in ["c1", "c2"] {
            let c = root.join("pools").join(ck);
            fs::create_dir_all(c.join("slot-0/debug")).unwrap();
            fs::write(c.join("slot-0.lock"), b"").unwrap();
            crate::sys::fs::symlink("/nonexistent-cargo-home", c.join("slot-0.home")).unwrap();
        }
        fs::create_dir_all(root.join("scratch/1-2")).unwrap();
        let held = File::open(root.join("pools/c2/slot-0.lock")).unwrap();
        assert!(crate::pool::flock(
            &held,
            crate::sys::LOCK_EX | crate::sys::LOCK_NB
        ));
        held
    }

    /// Same volume: the store and the free checkout pool are renamed; the busy one stays.
    #[test]
    fn same_volume_renames_and_leaves_busy_pools() {
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        let _held = fill(&old);
        let mut said = Vec::new();
        let m = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |l| {
            said.push(l.to_string())
        })
        .unwrap();
        assert_eq!(m.store, StoreMove::Renamed);
        assert_eq!((m.pools_moved, m.pools_removed), (1, 0));
        assert_eq!(m.pools_busy, [old.join("pools/c2")]);
        assert_eq!(fs::read(new.join("store/blobs/ab")).unwrap(), b"blob bytes");
        assert!(!old.join("store").exists());
        assert!(new.join("pools/c1/slot-0/debug").is_dir());
        assert!(old.join("pools/c2/slot-0").is_dir());
        assert!(!old.join("scratch").exists());
        assert!(!said.is_empty());
    }

    /// Another volume: the store is copied (verified, modes kept), the old one removed; free
    /// pools are removed (they rebuild), never followed through their links.
    #[test]
    fn other_volume_copies_verified_and_removes_pools() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        let _held = fill(&old);
        let m = migrate_with(&places(&old), &places(&new), &|_, _| false, &mut |_| {}).unwrap();
        assert_eq!(m.store, StoreMove::Copied(16));
        assert_eq!((m.pools_moved, m.pools_removed), (0, 1));
        let blob = new.join("store/blobs/ab");
        assert_eq!(fs::read(&blob).unwrap(), b"blob bytes");
        assert_eq!(
            fs::metadata(&blob).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert!(new.join("store").join(crate::store::STORE_MARKER).is_file());
        assert!(!old.join("store").exists());
        assert!(!old.join("pools/c1").exists());
        assert!(old.join("pools/c2").exists());
        // No leftovers of the staging copy.
        let names: Vec<_> = fs::read_dir(&new)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.to_string_lossy().contains("migrating")),
            "{names:?}"
        );
    }

    /// A non-empty store at the new place is never overwritten; an empty one (a daemon made
    /// it) is replaced. Moving twice is a no-op.
    #[test]
    fn existing_store_kept_empty_one_replaced_and_idempotent() {
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        drop(fill(&old));
        for d in crate::store::STORE_PARTS {
            fs::create_dir_all(new.join("store").join(d)).unwrap();
        }
        // The scrubber was at it before it was emptied.
        fs::write(new.join("store").join(crate::store::SCRUB_CURSOR), "").unwrap();
        let m = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {}).unwrap();
        assert_eq!(m.store, StoreMove::Renamed);
        let again = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {}).unwrap();
        assert_eq!(again.store, StoreMove::Nothing);
        // Something at both places: the old one is left.
        drop(fill(&old));
        let m = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {}).unwrap();
        assert_eq!(m.store, StoreMove::LeftOld(old.join("store")));
        assert!(old.join("store/blobs/ab").exists());
    }

    /// A store at either place that can't be read through is not taken for an empty one: nothing
    /// of it is removed or left behind unsaid.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_store_is_not_an_empty_one() {
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        drop(fill(&old));
        fs::create_dir_all(new.join("store/blobs")).unwrap();
        fs::write(new.join("store/blobs/ef"), b"another blob").unwrap();
        for at in [&new, &old] {
            let blobs = at.join("store/blobs");
            crate::sys::fs::set_mode(&blobs, 0o000).unwrap();
            if fs::read_dir(&blobs).is_ok() {
                // Running as root: permissions don't stop a read.
                return;
            }
            // The entry of the old store tells that it is not empty before its blobs do.
            let _ = fs::remove_file(at.join("store/entries/cd"));
            let m = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {});
            crate::sys::fs::set_mode(&blobs, 0o700).unwrap();
            assert!(m.is_err(), "{m:?}");
        }
        assert!(new.join("store/blobs/ef").is_file() && old.join("store/blobs/ab").is_file());
    }

    /// A new place inside an old one that moves (or holding one) is refused before
    /// anything moves; the same folder by another spelling (a symlink) is the same place, and
    /// nothing in it moves or goes.
    #[test]
    fn overlapping_places_refused_and_aliases_are_one_place() {
        let td = tempfile::tempdir().unwrap();
        let old = td.path().join("state");
        drop(fill(&old));
        for new in [
            old.join("scratch/rf"),
            old.join("store/x"),
            old.join("pools/c1/y"),
        ] {
            let r = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {});
            assert!(r.is_err(), "{new:?}: {r:?}");
            assert!(old.join("store/blobs/ab").exists(), "{new:?}");
            assert!(old.join("pools/c1/slot-0").is_dir(), "{new:?}");
            assert!(!new.join("store").exists(), "{new:?}");
        }
        let alias = td.path().join("alias");
        crate::sys::fs::symlink(&old, &alias).unwrap();
        let m = migrate_with(&places(&old), &places(&alias), &|_, _| true, &mut |_| {}).unwrap();
        assert_eq!(m.store, StoreMove::Nothing);
        assert_eq!((m.pools_moved, m.pools_removed), (0, 0));
        assert!(old.join("store/blobs/ab").exists());
        assert!(old.join("pools/c1/slot-0").is_dir());
        assert!(old.join("scratch/1-2").is_dir());
    }

    /// A move cut short is finished by running it again: a staging copy a killed
    /// run left is replaced, and an old store a run renamed aside but could not remove whole
    /// goes.
    #[test]
    fn interrupted_move_is_finished_by_a_rerun() {
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        drop(fill(&old));
        // A copy killed part-way, and an earlier run's old store renamed aside.
        fs::create_dir_all(new.join("store.migrating/blobs")).unwrap();
        fs::write(new.join("store.migrating/blobs/half"), b"ha").unwrap();
        fs::create_dir_all(old.join("store.removing/blobs")).unwrap();
        let m = migrate_with(&places(&old), &places(&new), &|_, _| false, &mut |_| {}).unwrap();
        assert_eq!(m.store, StoreMove::Copied(16));
        assert!(!new.join("store/blobs/half").exists());
        for dir in [&new, &old] {
            let names: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                names
                    .iter()
                    .all(|n| !n.contains("migrating") && !n.contains("removing")),
                "{names:?}"
            );
        }
    }

    /// A checkout pool whose base a lease holds (`pool.lock` shared: a run about
    /// to take a slot) is busy, as a reclaim sees it: left where it is.
    #[test]
    fn pool_whose_base_is_held_is_busy() {
        let td = tempfile::tempdir().unwrap();
        let (old, new) = (td.path().join("state"), td.path().join("drive/rf"));
        drop(fill(&old));
        let base = crate::pool::open_lock(&old.join("pools/c1/pool.lock")).unwrap();
        assert!(crate::pool::flock(
            &base,
            crate::sys::LOCK_SH | crate::sys::LOCK_NB
        ));
        let m = migrate_with(&places(&old), &places(&new), &|_, _| true, &mut |_| {}).unwrap();
        assert_eq!((m.pools_moved, m.pools_removed), (1, 0));
        assert_eq!(m.pools_busy, [old.join("pools/c1")]);
        assert!(old.join("pools/c1/slot-0").is_dir());
    }

    /// mmrc's storage folder is one it makes and marks, private
    /// to the user; a folder of that name it did not make is never adopted. It is ready once
    /// its move is over, and retired (markers and all) once everything left it.
    #[test]
    fn owned_folder_is_made_marked_and_never_adopted() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let owned = owned_in(td.path());
        assert_eq!(owned, td.path().join(STORAGE_SUBDIR));
        make_owned(&owned).unwrap();
        let mode = fs::metadata(&owned).unwrap().permissions().mode();
        if cfg!(unix) {
            assert_eq!(mode & 0o777, 0o700);
        }
        assert!(is_ours(&owned) && !is_ready(&owned));
        make_owned(&owned).unwrap();
        mark_ready(&owned).unwrap();
        assert!(is_ready(&owned) && !owned.join(MOVING_MARKER).exists());
        fs::create_dir(owned.join("build")).unwrap();
        assert_eq!(retire(&owned).unwrap(), ["build"]);
        assert!(is_ready(&owned));
        fs::remove_dir(owned.join("build")).unwrap();
        assert!(retire(&owned).unwrap().is_empty());
        assert!(!owned.exists());
        // Someone else's `mmrc` folder: refused, left as it was, never retired.
        let other = tempfile::tempdir().unwrap();
        let theirs = owned_in(other.path());
        fs::create_dir(&theirs).unwrap();
        fs::write(theirs.join("notes"), "mine").unwrap();
        let e = make_owned(&theirs).unwrap_err();
        assert!(e.to_string().contains("did not make it"), "{e}");
        assert!(!is_ours(&theirs));
        assert_eq!(retire(&theirs).unwrap(), Vec::<String>::new());
        assert!(theirs.join("notes").exists());
    }

    /// A make cut short leaves no unmarked storage folder, so setup can be run again; what it
    /// left aside is cleared, unless it holds files mmrc did not put there.
    #[test]
    fn an_interrupted_make_can_be_run_again() {
        let td = tempfile::tempdir().unwrap();
        let owned = owned_in(td.path());
        MARKER_FAILS.with(|f| f.set(true));
        let failed = make_owned(&owned);
        MARKER_FAILS.with(|f| f.set(false));
        assert!(failed.is_err());
        assert!(!owned.exists());
        make_owned(&owned).unwrap();
        assert!(is_ours(&owned));
        // Killed while writing the marker aside.
        let other = tempfile::tempdir().unwrap();
        let aside = other.path().join(".mmrc.making");
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join(format!("{MOVING_MARKER}.tmp-1")), "").unwrap();
        make_owned(&owned_in(other.path())).unwrap();
        assert!(is_ours(&owned_in(other.path())) && !aside.exists());
        // Someone's files there are kept, and setup says so.
        let third = tempfile::tempdir().unwrap();
        let aside = third.path().join(".mmrc.making");
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("notes"), "mine").unwrap();
        let e = make_owned(&owned_in(third.path())).unwrap_err();
        assert!(e.to_string().contains("did not put there"), "{e}");
        assert!(aside.join("notes").exists() && !owned_in(third.path()).exists());
    }

    /// A marker that is a symlink, or a storage folder that is one, never counts, and marking
    /// the folder replaces such a marker instead of writing to what it points at.
    #[test]
    fn symlinked_markers_and_folders_are_not_ours() {
        use crate::sys::fs::symlink;
        let td = tempfile::tempdir().unwrap();
        let victim = td.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        let owned = owned_in(&td.path().join("drive"));
        fs::create_dir_all(&owned).unwrap();
        symlink(&victim, owned.join(READY_MARKER)).unwrap();
        assert!(!is_ready(&owned) && !is_ours(&owned));
        assert!(make_owned(&owned).is_err());
        symlink(&victim, owned.join(MOVING_MARKER)).unwrap();
        assert!(!is_ours(&owned));
        fs::remove_file(owned.join(MOVING_MARKER)).unwrap();
        fs::write(owned.join(MOVING_MARKER), "").unwrap();
        mark_ready(&owned).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(is_ready(&owned));
        assert!(
            !fs::symlink_metadata(owned.join(READY_MARKER))
                .unwrap()
                .is_symlink()
        );
        // A storage folder that is a symlink to one mmrc made.
        let other = owned_in(&td.path().join("other"));
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        symlink(&owned, &other).unwrap();
        assert!(!is_ready(&other) && !is_ours(&other));
    }

    /// A marked folder is ours only if it is this user's, and making it ours again makes it
    /// private again.
    #[test]
    // Unix only: mode bits.
    #[cfg(unix)]
    fn a_marked_folder_is_ours_only_as_this_users_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let owned = owned_in(td.path());
        make_owned(&owned).unwrap();
        mark_ready(&owned).unwrap();
        assert!(belongs_to_me(&owned));
        assert!(!belongs_to_me(&td.path().join("missing")));
        fs::set_permissions(&owned, fs::Permissions::from_mode(0o777)).unwrap();
        make_owned(&owned).unwrap();
        let mode = fs::metadata(&owned).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(is_ready(&owned));
    }

    /// The places of a move not finished are kept in the state dir until cleared.
    #[test]
    fn pending_moves_are_recorded_and_cleared() {
        let td = tempfile::tempdir().unwrap();
        assert!(pending(td.path()).unwrap().is_empty());
        let mut a = places(&td.path().join("a"));
        a.folder = Some(td.path().join("a"));
        let b = places(&td.path().join("b"));
        set_pending(td.path(), &[a.clone(), b.clone()]).unwrap();
        assert_eq!(pending(td.path()).unwrap(), [a, b]);
        set_pending(td.path(), &[]).unwrap();
        assert!(!td.path().join(PENDING_FILE).exists());
        fs::write(td.path().join(PENDING_FILE), "from = 3").unwrap();
        assert!(pending(td.path()).is_err());
    }

    /// A storage folder inside the state dir, or holding it, is refused; places
    /// that differ only by a symlink resolve alike.
    #[test]
    fn overlap_with_the_state_dir_refused() {
        let td = tempfile::tempdir().unwrap();
        let state = td.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let mut to = places(&state.join("x/mmrc"));
        to.folder = Some(state.join("x/mmrc"));
        assert!(overlap(&to, &to, &[&state]).is_some());
        let mut to = places(&td.path().join("mmrc"));
        to.folder = Some(td.path().join("mmrc"));
        assert!(overlap(&to, &to, &[&state]).is_none());
        let mut to = places(td.path());
        to.folder = Some(td.path().to_path_buf());
        assert!(overlap(&to, &to, &[&state]).is_some());
        crate::sys::fs::symlink(&state, td.path().join("link")).unwrap();
        assert_eq!(
            resolved(&td.path().join("link/x/y")),
            resolved(&state.join("x/y"))
        );
    }

    /// A folder under an fstab mount point with nothing mounted on it is found;
    /// one mounted, or one under no such mount point, is not.
    #[test]
    fn unmounted_fstab_mount_point_found() {
        let fstab = "# static\nUUID=1 / ext4 defaults 0 1\nUUID=2 /mnt/data ext4 nofail 0 2\n\
                     /dev/sdc1 /media/my\\040disk vfat noauto 0 0\nproc /proc proc defaults 0 0\n";
        let none: &[PathBuf] = &[];
        let data = [PathBuf::from("/mnt/data")];
        let p = Path::new("/mnt/data/rf");
        assert_eq!(
            unmounted_in(p, fstab, Some(none)),
            Some(PathBuf::from("/mnt/data"))
        );
        assert_eq!(unmounted_in(p, fstab, Some(&data)), None);
        assert_eq!(
            unmounted_in(Path::new("/media/my disk"), fstab, Some(&data)),
            Some(PathBuf::from("/media/my disk"))
        );
        assert_eq!(
            unmounted_in(Path::new("/home/u/rf"), fstab, Some(none)),
            None
        );
        assert_eq!(
            unmounted_in(Path::new("/mnt/database"), fstab, Some(none)),
            None
        );
        let info = "36 35 98:0 / /mnt/data rw,noatime master:1 - ext3 /dev/root rw\n";
        assert_eq!(mountinfo_points(info), data);
    }

    /// The build dir's file names `<storage>/build/{workspace-path-hash}`.
    #[test]
    fn build_dir_file_names_the_storage_build_root() {
        let td = tempfile::tempdir().unwrap();
        let f = build_dir_file(td.path()).unwrap();
        let v: toml::Value = toml::from_str(&fs::read_to_string(f).unwrap()).unwrap();
        assert_eq!(
            v["build"]["build-dir"].as_str().unwrap(),
            format!(
                "{}/{{workspace-path-hash}}",
                td.path().join("build").display()
            )
        );
    }

    /// A daemon waits for a migration under way, then goes on.
    #[test]
    fn daemon_waits_for_a_migration() {
        let td = tempfile::tempdir().unwrap();
        wait_for_migration(td.path());
        let held = migration_lock(td.path()).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = td.path().to_path_buf();
        std::thread::spawn(move || {
            wait_for_migration(&dir);
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err()
        );
        drop(held);
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    }
}
