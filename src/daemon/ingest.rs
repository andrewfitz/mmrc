//! Storing a finished compile, and restoring a stored one into a target dir.
//!
//! Stored text has the target dir and checkout taken out ([`Roots`]): in the `.d`, the manifest's
//! paths and its env values they are replaced by [`key::TARGET_PLACEHOLDER`] and
//! [`key::SRC_PLACEHOLDER`]; stdout and stderr are stored as typed segments
//! ([`Roots::normalize_bytes`]), so any bytes round-trip. Restoring puts the requester's target
//! dir and checkout back.

use crate::Digest;
use crate::args::{EmitKind, RustcArgs};
use crate::daemon::state::State;
use crate::depinfo::{DepFile, DepInfo, Line, parse_dep_file, write_dep_file};
use crate::key::{self, Roots};
use crate::outputs::{debug_objects, expected_outputs};
use crate::store::{self, Entry, Occurrence, OutputRef, PendingGuard, Store};
use crate::sys::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use crate::sys::fs::{OsStrExt, OsStringExt};
use crate::toolchain::Toolchain;
use crate::variants;
use anyhow::{Context, bail};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One keyed rustc invocation, as the daemon sees it.
#[derive(Debug, Clone)]
pub struct Unit {
    pub args: RustcArgs,
    /// `[rustc]` or `[clippy-driver, rustc]`.
    pub tools: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Its target dir and checkout.
    pub roots: Roots,
    pub prekey: Digest,
    /// The toolchain it was keyed with (what a peer must have).
    pub tc: Arc<Toolchain>,
}

/// A stored compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ingested {
    /// Full key computed from the leader's own view.
    pub key: Digest,
    /// Where the entry is stored: `key`, or its `bound_key` for a dir-bound entry.
    pub entry_key: Digest,
    /// Absolute, target dir and checkout normalized.
    pub manifest: DepInfo,
    pub dir_bound: bool,
    /// An output other than the `.d` names the target dir or checkout (a path compiled in as
    /// a string, such as `env!("CARGO_MANIFEST_DIR")`): a peer's compile of it would name its
    /// own scratch dir there.
    pub outputs_bound: bool,
    /// With `outputs_bound`: where the crate's sources first name such a path
    /// ([`bound_cause`]).
    pub cause: Option<String>,
}

/// What, in a crate's source, may put a checkout's or target dir's path into its outputs.
const PATH_MACROS: [&str; 3] = [
    "env!(\"CARGO_MANIFEST_DIR\")",
    "env!(\"OUT_DIR\")",
    "env!(\"CARGO_TARGET_DIR\")",
];

/// Where `files` (a compile's sources) first name a path macro ([`PATH_MACROS`]) outside
/// comments and before a file's `#[cfg(test)]` (the code compiled without `--test`), among
/// those under `package` (its package dir): `<file>:<line>: <code>`, the file relative to
/// `package`. Files named `tests.rs` or under a `tests` dir are skipped.
pub fn bound_cause(files: &[PathBuf], package: &Path) -> Option<String> {
    for f in files {
        let Ok(rel) = f.strip_prefix(package) else {
            continue;
        };
        let in_tests = rel.components().any(|c| c.as_os_str() == "tests")
            || rel.file_name().is_some_and(|n| n == "tests.rs");
        if in_tests || f.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(f) else {
            continue;
        };
        for (i, line) in text.lines().enumerate() {
            let code = line.trim();
            if code.starts_with("#[cfg(test)]") {
                break;
            }
            if code.starts_with("//") {
                continue;
            }
            if PATH_MACROS.iter().any(|m| code.contains(m)) {
                let code: String = code.chars().take(100).collect();
                return Some(format!("{}:{}: {code}", rel.display(), i + 1));
            }
        }
    }
    None
}

/// The dep-info file this invocation writes, if it emits one.
pub fn dep_info_path(args: &RustcArgs) -> Option<PathBuf> {
    crate::outputs::emitted(args, EmitKind::DepInfo)
}

/// The metadata file this invocation writes, if it emits one.
pub fn rmeta_path(args: &RustcArgs) -> Option<PathBuf> {
    crate::outputs::emitted(args, EmitKind::Metadata)
}

/// Manifest with the roots replaced by their placeholders in paths (only a leading root,
/// [`Roots::normalize_path`]) and env values (input already absolute). `None` if a path is not
/// UTF-8.
pub fn normalize_manifest(abs: &DepInfo, roots: &Roots) -> Option<DepInfo> {
    let files = abs
        .files
        .iter()
        .map(|f| f.to_str().map(|s| PathBuf::from(roots.normalize_path(s))))
        .collect::<Option<Vec<_>>>()?;
    let env = abs
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.as_deref().map(|v| roots.normalize(v))))
        .collect();
    Some(DepInfo { files, env })
}

/// The `.d` this invocation wrote, absolutized against its cwd (rustc writes workspace paths
/// relative to it). `Ok(None)` if there is none.
pub fn read_abs_manifest(args: &RustcArgs) -> io::Result<Option<DepInfo>> {
    let Some(p) = dep_info_path(args) else {
        return Ok(None);
    };
    match std::fs::read(&p) {
        Ok(b) => Ok(Some(key::absolutize(&parse_dep(&b)?.info(), &args.cwd))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A `.d` in rustc's format that [`write_dep_file`] gives back byte for byte; `InvalidData`
/// otherwise.
fn parse_dep(b: &[u8]) -> io::Result<DepFile> {
    let d = parse_dep_file(b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if write_dep_file(&d) != b {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dep-info does not round-trip",
        ));
    }
    Ok(d)
}

/// True if this invocation's `.d` was written at or after `since`. rustc leaves the previous
/// build's `.d` in place when it fails before writing one (parse errors, missing modules).
pub fn dep_info_fresh(args: &RustcArgs, since: impl Since) -> bool {
    dep_info_path(args)
        .and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m)))
        .is_some_and(|(p, m)| since.modified_since(&p, &m))
}

/// A compile's start, for telling the files it wrote from older ones (by mtime).
pub trait Since {
    /// True if file `path` (its metadata `meta`) was modified at or after the start.
    fn modified_since(&self, path: &Path, meta: &std::fs::Metadata) -> bool;
}

/// A wall-clock start (a peer's job), compared as is.
impl Since for SystemTime {
    fn modified_since(&self, _path: &Path, meta: &std::fs::Metadata) -> bool {
        meta.modified().is_ok_and(|t| t >= *self)
    }
}

/// A [`Stamp`]: on another device than the stamp's, its floor counts in whole seconds, as in
/// [`changed_since`] (that filesystem's clock may be coarser, and a `.d` or debug object rustc
/// just wrote must not read as older).
///
/// A stamp that could not be created has the epoch as its floor: every file
/// then reads as written since, a previous build's `.d` and `.o` included. That is safe only
/// because every consumer also runs [`any_changed_since`], which is always true at the epoch,
/// so nothing is stored or offered to followers. Keep that check in any new consumer.
impl Since for &Stamp {
    fn modified_since(&self, path: &Path, meta: &std::fs::Metadata) -> bool {
        match crate::sys::fs::stat_of(path, meta) {
            Ok(st) => meta.modified().is_ok_and(|t| t >= self.floor_on(st.dev)),
            Err(_) => true,
        }
    }
}

/// The normalized manifest of a `.d` given as `bytes` (a remote compile's, naming this
/// invocation's paths), absolutized against its cwd; `None` if it is not in rustc's format.
pub fn manifest_of(bytes: &[u8], args: &RustcArgs, roots: &Roots) -> Option<DepInfo> {
    let abs = key::absolutize(&parse_dep(bytes).ok()?.info(), &args.cwd);
    normalize_manifest(&abs, roots)
}

/// The normalized manifest from this invocation's `.d`, if it exists, was written at or after
/// `since`, and is usable.
pub fn read_manifest(args: &RustcArgs, roots: &Roots, since: impl Since) -> Option<DepInfo> {
    if !dep_info_fresh(args, since) {
        return None;
    }
    let abs = read_abs_manifest(args).ok()??;
    normalize_manifest(&abs, roots)
}

/// Real paths of a normalized manifest's files for `roots` (placeholder paths whose root is
/// unset are skipped).
pub fn resolve_manifest(m: &DepInfo, roots: &Roots) -> Vec<PathBuf> {
    m.files
        .iter()
        .filter_map(|f| roots.resolve(f.to_str()?))
        .collect()
}

/// Text produced under roots `from`, as it reads under roots `to`.
pub fn rewrite(b: &[u8], from: &Roots, to: &Roots) -> Vec<u8> {
    if from == to {
        return b.to_vec();
    }
    to.denormalize_bytes(&from.normalize_bytes(b))
}

/// A floor for a compile's start, taken by the daemon right before it tells the wrapper to run
/// rustc: inputs changed at or after it may not be what rustc read.
///
/// The floor is the ctime of a file created in `dir` (the unit's target dir, else
/// `<MMRC_DIR>/stamps`), so both sides of every comparison are the kernel's timestamps for
/// that filesystem, at its granularity (Linux stamps files from a clock that lags real time by
/// up to a jiffy). A second floor may be taken the same way on another device
/// ([`Stamp::and_in`]). Clones share the files, which are removed when the last one is dropped.
#[derive(Debug, Clone)]
pub struct Stamp {
    floor: SystemTime,
    dev: u64,
    _file: Option<Arc<StampFile>>,
    /// A floor on another device, its device and its file.
    other: Option<(u64, SystemTime, Arc<StampFile>)>,
}

#[derive(Debug)]
struct StampFile(PathBuf);

impl Drop for StampFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl PartialEq for Stamp {
    fn eq(&self, o: &Stamp) -> bool {
        (self.floor, self.dev) == (o.floor, o.dev)
    }
}

impl Eq for Stamp {}

static STAMPS: AtomicU64 = AtomicU64::new(0);

impl Stamp {
    /// Create `<dir>/.mmrc-stamps/<pid>-<n>` (mode 0600): its ctime, device and file.
    fn take(dir: &Path) -> io::Result<(SystemTime, u64, Arc<StampFile>)> {
        let stamps = dir.join(".mmrc-stamps");
        let n = STAMPS.fetch_add(1, Ordering::Relaxed);
        let file = stamps.join(format!("{}-{n}", std::process::id()));
        // A crashed daemon with this pid may have left it: the stamp must be a new file.
        let _ = std::fs::remove_file(&file);
        let made = std::fs::create_dir_all(&stamps).and_then(|()| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&file)
        });
        match made.and_then(|f| crate::sys::fs::fstat(&f)) {
            Ok(st) => Ok((at_ns(st.ctime_ns), st.dev, Arc::new(StampFile(file)))),
            Err(e) => {
                let _ = std::fs::remove_file(&file);
                Err(e)
            }
        }
    }

    /// Create `<dir>/.mmrc-stamps/<pid>-<n>` (mode 0600). Never fails: without the file the
    /// floor is the epoch, so every input counts as changed and nothing is stored.
    pub fn begin(dir: &Path) -> Stamp {
        match Stamp::take(dir) {
            Ok((floor, dev, file)) => Stamp {
                floor,
                dev,
                _file: Some(file),
                other: None,
            },
            Err(e) => {
                // A full disk fails every compile's stamp.
                crate::log::limited("stamp", |n| {
                    tracing::warn!(
                        "stamp in {}: {e}; nothing from this compile is stored{}",
                        dir.display(),
                        crate::log::more(n)
                    )
                });
                Stamp {
                    floor: UNIX_EPOCH,
                    dev: 0,
                    _file: None,
                    other: None,
                }
            }
        }
    }

    /// This stamp with a second floor taken now in `dir`, when `dir` is on another device
    /// than the first: files on that device are compared with it as precisely as files on the
    /// first device are with the first. Taken after the first, it is still before the
    /// compile starts. Without it (the first failed, or creating it fails) files on that
    /// device count in whole seconds.
    pub fn and_in(mut self, dir: &Path) -> Stamp {
        if self._file.is_none() || self.other.is_some() {
            return self;
        }
        let elsewhere = (dir.ancestors().find_map(|a| crate::sys::fs::device(a).ok()))
            .is_none_or(|d| d != self.dev);
        if elsewhere
            && let Ok((floor, dev, file)) = Stamp::take(dir)
            && dev != self.dev
        {
            self.other = Some((dev, floor, file));
        }
        self
    }

    /// The stamp file's ctime: the compile started no earlier than this.
    pub fn floor(&self) -> SystemTime {
        self.floor
    }

    /// The device the stamp file is on.
    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// The floor a file on device `dev` is compared with: [`Stamp::floor`] on the stamp's
    /// device, the second floor on its device ([`Stamp::and_in`]), else truncated to whole
    /// seconds (that filesystem's clock may be coarser; erring toward "at or after" is safe).
    fn floor_on(&self, dev: u64) -> SystemTime {
        if dev == self.dev {
            return self.floor;
        }
        if let Some((d, floor, _)) = &self.other
            && *d == dev
        {
            return *floor;
        }
        let secs = self
            .floor
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    /// A stamp with this floor and device, and no file.
    #[cfg(test)]
    fn fixed(floor: SystemTime, dev: u64) -> Stamp {
        Stamp {
            floor,
            dev,
            _file: None,
            other: None,
        }
    }
}

/// A `.d` written under roots `from`, as it reads under roots `to`: parsed, each path and
/// `# env-dep:` value moved by the whole-path rule, written back with rustc's escaping. A `.d`
/// not in rustc's format is `InvalidData`.
pub fn rewrite_dep_info(bytes: &[u8], from: &Roots, to: &Roots) -> io::Result<Vec<u8>> {
    let mut d = parse_dep(bytes)?;
    map_dep_file(&mut d, &|b| denormalize_path(&normalize_path(b, from), to))?;
    Ok(write_dep_file(&d))
}

/// `b` (a path, or an env value) with the target dir and checkout replaced by their
/// placeholders wherever they appear as a whole path (the rule of [`Roots::tokens`]).
fn normalize_path(b: &[u8], roots: &Roots) -> Vec<u8> {
    roots
        .tokens(b)
        .into_iter()
        .flat_map(|t| match t {
            key::Token::Lit(l) => l,
            key::Token::Target | key::Token::TargetEscaped => {
                key::TARGET_PLACEHOLDER.as_bytes().to_vec()
            }
            key::Token::Src | key::Token::SrcEscaped => key::SRC_PLACEHOLDER.as_bytes().to_vec(),
        })
        .collect()
}

/// Undo [`normalize_path`] for `roots`, each root as the request spelled it (a `# env-dep:`
/// value then reads as cargo's live environment does). A placeholder whose root is unset stays.
fn denormalize_path(b: &[u8], roots: &Roots) -> Vec<u8> {
    let mut out = b.to_vec();
    for (ph, root) in [
        (key::TARGET_PLACEHOLDER, roots.target_as_spelled()),
        (key::SRC_PLACEHOLDER, roots.src_as_spelled()),
    ] {
        if let Some(r) = root {
            out = key::replace_whole_path_bytes(&out, ph.as_bytes(), r.as_os_str().as_bytes());
        }
    }
    out
}

/// Apply `f` to every path and `# env-dep:` value of `d`.
fn map_dep_file(d: &mut DepFile, f: &dyn Fn(&[u8]) -> Vec<u8>) -> io::Result<()> {
    d.map_paths(&mut |p| PathBuf::from(OsString::from_vec(f(p.as_os_str().as_bytes()))));
    for line in &mut d.lines {
        if let Line::EnvDep(_, Some(v)) = line {
            *v = String::from_utf8(f(v.as_bytes())).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "env-dep value not UTF-8")
            })?;
        }
    }
    Ok(())
}

/// True if a path, `# env-dep:` value or comment of `d` names one of `needles`.
fn dep_file_mentions(d: &DepFile, needles: &[Vec<u8>]) -> bool {
    // Comments (`# checksum:`) hold paths escaped.
    let escaped: Vec<Vec<u8>> = needles
        .iter()
        .map(|n| {
            let mut v = Vec::with_capacity(n.len());
            crate::depinfo::escape_dep_bytes(&mut v, n);
            v
        })
        .collect();
    d.lines.iter().any(|line| match line {
        Line::Rule(r) => std::iter::once(&r.target)
            .chain(&r.deps)
            .any(|p| contains_any(p.as_os_str().as_bytes(), needles)),
        Line::EnvDep(_, v) => v
            .as_deref()
            .is_some_and(|v| contains_any(v.as_bytes(), needles)),
        Line::Other(b) => contains_any(b, needles) || contains_any(b, &escaped),
    })
}

/// `ns` since the epoch as a time (the epoch itself for one before it).
fn at_ns(ns: i128) -> SystemTime {
    let ns = u128::try_from(ns).unwrap_or(0);
    let secs = u64::try_from(ns / 1_000_000_000).unwrap_or(u64::MAX / 2);
    UNIX_EPOCH + Duration::new(secs, (ns % 1_000_000_000) as u32)
}

/// File `path`'s change time (ctime, which can't be set back) and device, from its metadata
/// `m`; `None` if they can't be read.
fn change_of(path: &Path, m: &std::fs::Metadata) -> Option<(SystemTime, u64)> {
    let st = crate::sys::fs::stat_of(path, m).ok()?;
    Some((at_ns(st.ctime_ns), st.dev))
}

/// True if file `path` (its metadata `meta`) changed (ctime, which can't be set back) at or
/// after the stamp's floor, or its change time can't be read. On another device the floor is
/// truncated to whole seconds: that filesystem's clock may be coarser, and erring toward
/// "changed" is safe.
pub fn changed_since(path: &Path, meta: &std::fs::Metadata, s: &Stamp) -> bool {
    change_of(path, meta).is_none_or(|(c, dev)| changed_at(c, dev, s))
}

/// [`changed_since`] for a file with this ctime on device `dev`.
fn changed_at(ctime: SystemTime, dev: u64, s: &Stamp) -> bool {
    ctime >= s.floor_on(dev)
}

/// True if any of `files` changed at or after the stamp's floor ([`changed_since`]), or is gone.
/// A symlink counts too: pointed at another file, it gives a source whose own times are old.
pub fn any_changed_since(files: &[PathBuf], s: &Stamp) -> bool {
    files.iter().any(|f| {
        let Ok(own) = std::fs::symlink_metadata(f) else {
            return true;
        };
        if changed_since(f, &own, s) {
            return true;
        }
        own.file_type().is_symlink()
            && std::fs::metadata(f).map_or(true, |m| changed_since(f, &m, s))
    })
}

/// [`any_changed_since`] for an extern `f`. On Windows by the later of its creation and last
/// write times: Windows moves the change time of a file it loads as an image (a proc macro's
/// DLL) with no write.
pub fn extern_changed_since(f: &Path, s: &Stamp) -> bool {
    #[cfg(windows)]
    {
        let Ok(m) = std::fs::metadata(f) else {
            return true;
        };
        let Ok(st) = crate::sys::fs::stat_of(f, &m) else {
            return true;
        };
        let latest = [m.created(), m.modified()].into_iter().flatten().max();
        latest.is_none_or(|t| changed_at(t, st.dev, s))
    }
    #[cfg(not(windows))]
    {
        any_changed_since(&[f.to_path_buf()], s)
    }
}

/// Encoded output path: a target dir or checkout it starts with becomes its placeholder.
fn encode_output(p: &Path, roots: &Roots) -> Option<String> {
    Some(roots.normalize_path(p.to_str()?))
}

fn decode_output(s: &str, roots: &Roots) -> anyhow::Result<PathBuf> {
    let Some(p) = roots.resolve(s) else {
        bail!("entry output {s} needs a root this request lacks");
    };
    if !p.is_absolute() {
        bail!("relative entry output {s}");
    }
    Ok(p)
}

static TMP: AtomicU64 = AtomicU64::new(0);

/// A fresh sibling name for writing `p` atomically.
pub fn sibling_tmp(p: &Path) -> PathBuf {
    let n = TMP.fetch_add(1, Ordering::Relaxed);
    let mut name = p.as_os_str().to_owned();
    name.push(format!(".mmrc-{}-{n}", std::process::id()));
    PathBuf::from(name)
}

/// Write `bytes` to `dst` via a sibling temp file and rename.
pub fn write_atomic(dst: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let tmp = sibling_tmp(dst);
    let res = (|| {
        std::fs::write(&tmp, bytes)?;
        crate::sys::fs::set_mode(&tmp, mode)?;
        crate::sys::fs::rename(&tmp, dst)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Clone `src` over `dst` atomically (copy-on-write where the filesystem supports it).
pub fn clone_over(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = sibling_tmp(dst);
    let res = store::clone_file(src, &tmp).and_then(|()| crate::sys::fs::rename(&tmp, dst));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Bytes to search outputs for: the target dir and checkout, as given and canonicalized.
pub fn needles(roots: &Roots) -> Vec<Vec<u8>> {
    roots.needles()
}

/// True if any of `needles` occurs in `hay` as a whole path (not followed by a character that
/// would continue the last component: `/w/t` is not in `/w/tools`). `hay` is normalized text, so
/// a placeholder also ends the path: it replaced a root, which starts with `/`.
fn contains_any(hay: &[u8], needles: &[Vec<u8>]) -> bool {
    let continues = |c: u8| c.is_ascii_alphanumeric() || b"._-~+%@".contains(&c) || c >= 0x80;
    let ends = |rest: &[u8]| {
        rest.first().is_none_or(|&c| !continues(c))
            || [key::TARGET_PLACEHOLDER, key::SRC_PLACEHOLDER]
                .iter()
                .any(|ph| rest.starts_with(ph.as_bytes()))
    };
    needles.iter().any(|n| {
        !n.is_empty()
            && hay
                .windows(n.len())
                .enumerate()
                .any(|(i, w)| w == n.as_slice() && ends(&hay[i + n.len()..]))
    })
}

/// True if a normalized manifest still names the target dir or checkout (e.g. through a
/// canonical spelling, which normalization doesn't replace). Such a manifest only describes
/// these roots: another computing a key from it would hash these roots' files.
pub fn mentions_target(m: &DepInfo, needles: &[Vec<u8>]) -> bool {
    m.files
        .iter()
        .any(|f| contains_any(f.as_os_str().as_encoded_bytes(), needles))
        || m.env.iter().any(|(_, v)| {
            v.as_deref()
                .is_some_and(|v| contains_any(v.as_bytes(), needles))
        })
}

/// [`needles`] for the outputs of a compile with `args`: bitcode packs the characters of its
/// strings, so there each path is looked for in its packed forms too ([`crate::bitscan`]).
pub fn output_needles(args: &RustcArgs, roots: &Roots) -> Vec<Vec<u8>> {
    crate::bitscan::with_packed(args, needles(roots))
}

/// The rlib among `outputs` that took in objects of a static library nothing in the unit's key
/// names: `#[link(kind = "static")]` in the source of a crate without a build script, found in a
/// `-L` dir outside the target dir (`RUSTFLAGS`). With `-l`, or a build script's `OUT_DIR`, the
/// key has the library ([`crate::key`]).
fn unkeyed_archive<'a>(
    args: &RustcArgs,
    env: &[(String, String)],
    roots: &Roots,
    outputs: &'a [(PathBuf, FileStamp)],
) -> Option<&'a Path> {
    use crate::args::LibPathKind;
    let outside = |d: &Path| !roots.target.as_deref().is_some_and(|t| d.starts_with(t));
    let may = args.native_libs.is_empty()
        && crate::envutil::lookup(env, "OUT_DIR").is_none()
        && (args.lib_paths.iter())
            .any(|(k, d)| matches!(k, LibPathKind::Native | LibPathKind::All) && outside(d));
    if !may {
        return None;
    }
    (outputs.iter().map(|(p, _)| p.as_path()))
        .filter(|p| p.extension().is_some_and(|e| e == "rlib"))
        .find(|p| foreign_objects(p))
}

/// Whether the rlib at `p` holds a member rustc did not write itself: not its metadata, and no
/// object named as rustc names a codegen unit's. One that can't be read counts.
fn foreign_objects(p: &Path) -> bool {
    let Ok(data) = std::fs::read(p) else {
        return true;
    };
    let Ok(ar) = object::read::archive::ArchiveFile::parse(&*data) else {
        return true;
    };
    ar.members().any(|m| {
        m.map_or(true, |m| {
            let own = |e: &[u8]| m.name().ends_with(e);
            let meta = m.name().starts_with(b"lib.rmeta");
            !(meta || own(b".rcgu.o") || own(b".rcgu.obj") || own(b".dwo"))
        })
    })
}

/// Scan `file` for the target dir and checkout. Errors read as `Bound` (never share what we
/// can't check).
pub fn scan(file: &Path, needles: &[Vec<u8>]) -> Occurrence {
    scan_with_progress(file, needles, &|| {})
}

/// [`scan`], calling `progress` at least every 64 MiB.
pub fn scan_with_progress(file: &Path, needles: &[Vec<u8>], progress: &dyn Fn()) -> Occurrence {
    store::classify_with_progress(file, needles, progress).unwrap_or(Occurrence::Bound)
}

/// Identity of one file as (inode, size, mtime ns, ctime ns); `None` if it can't be stat'ed.
pub type FileStamp = Option<(u64, u64, i128, i128)>;

/// [`FileStamp`]s of `paths`: any rewrite (rename over, in-place write, touch) changes them.
pub fn fingerprint(paths: &[PathBuf]) -> Vec<(PathBuf, FileStamp)> {
    paths
        .iter()
        .map(|p| {
            let stamp = std::fs::metadata(p).ok().and_then(|m| {
                let st = crate::sys::fs::stat_of(p, &m).ok()?;
                Some((
                    st.ino,
                    m.len(),
                    m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
                    st.ctime_ns,
                ))
            });
            (p.clone(), stamp)
        })
        .collect()
}

/// True if every path still has its recorded stamp (ino, size, mtime, ctime). ctime can't be
/// set back, so an unchanged stamp means the file was not rewritten in between.
pub fn stamps_unchanged(stamps: &[(PathBuf, FileStamp)]) -> bool {
    stamps
        .iter()
        .all(|(p, s)| s.is_some() && fingerprint(std::slice::from_ref(p))[0].1 == *s)
}

/// Everything this invocation writes: expected outputs plus unpacked debug objects written
/// since `started`.
pub fn all_outputs(args: &RustcArgs, started: impl Since) -> Vec<PathBuf> {
    let mut outputs = expected_outputs(args);
    for o in debug_objects(args, &|p, m| started.modified_since(p, m)) {
        if !outputs.contains(&o) {
            outputs.push(o);
        }
    }
    outputs
}

/// The sources of the compile of `args` started at `stamp`: its crate root, and those the `.d`
/// it wrote names (if any).
pub fn sources(args: &RustcArgs, stamp: &Stamp) -> Vec<PathBuf> {
    let read = dep_info_fresh(args, stamp).then(|| read_abs_manifest(args));
    let mut files = read
        .and_then(|m| m.ok().flatten())
        .map_or_else(Vec::new, |m| m.files);
    files.extend(args.input.iter().cloned());
    files
}

/// Where a compile ran, and how long its rustc took (from its start to its exit: on a peer,
/// timed there).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ran<'a> {
    /// On a peer: the blob each output was restored from.
    pub remote: Option<&'a [(PathBuf, Digest)]>,
    pub rustc: std::time::Duration,
}

/// Store a successful compile. `Ok(None)` means it was not stored: no `.d`, a racy edit or an
/// output that is no longer the file rustc wrote (both counted in `racy_skips`), a missing
/// output, or a store failure (counted in `store_errors`; never fails the build). `exit_stamps`
/// are the outputs as stamped when rustc exited ([`fingerprint`] of [`all_outputs`]): each output
/// must still carry its stamp before it is read and again after it is in the store, so what is
/// stored is what rustc wrote, even if the leader's cargo has moved on and rebuilt the unit
/// meanwhile. `progress` is called as each output is stored (followers judge a stuck leader by
/// it). `ran`: where the compile ran and rustc's measured time; the entry records both
/// (`Entry::remote`, `Entry::compile_ms`). On a peer (`ran.remote`), its outputs were restored
/// here from the local store first, from the blobs given; an output still carrying its stamp
/// is stored as that blob, which the store has, without reading it again.
#[allow(clippy::too_many_arguments)]
pub fn ingest(
    state: &State,
    store: &Store,
    unit: &Unit,
    stamp: &Stamp,
    exit_stamps: &[(PathBuf, FileStamp)],
    stdout: &[u8],
    stderr: &[u8],
    progress: &dyn Fn(),
    ran: Ran<'_>,
) -> anyhow::Result<Option<Ingested>> {
    let racy = |what: &Path| {
        state.stats.racy_skips.fetch_add(1, Ordering::Relaxed);
        crate::log::limited("racy", |n| {
            tracing::info!(
                "{}: not stored: {} changed during the compile{}",
                unit.args.crate_name.as_deref().unwrap_or("?"),
                what.display(),
                crate::log::more(n)
            )
        });
        Ok(None)
    };
    // An output rustc did not write (or that is already gone) is "missing", not racy.
    if exit_stamps.iter().any(|(_, s)| s.is_none()) {
        return Ok(None);
    }
    if let Some((p, _)) = exit_stamps
        .iter()
        .find(|e| !stamps_unchanged(std::slice::from_ref(e)))
    {
        return racy(p);
    }
    let roots = &unit.roots;
    let args = &unit.args;
    if !dep_info_fresh(args, stamp) {
        // No `.d` from this compile (only a stale one, or none).
        return Ok(None);
    }
    let Some(abs) = read_abs_manifest(args).context("reading dep-info")? else {
        return Ok(None);
    };
    let Some(manifest) = normalize_manifest(&abs, roots) else {
        return Ok(None);
    };
    // Hash first, check ctimes after: a file unchanged since the stamp at check time was
    // unchanged both while rustc read it and while we hashed it.
    let key = key::full_key(&unit.prekey, &manifest, &unit.env, &state.hc, roots)
        .context("computing full key")?;
    // Pre-key inputs (crate root, externs, native libs, toolchain) were hashed when the request
    // arrived, possibly long before rustc started (queued for a slot): they must still match.
    let tc = state
        .tcs
        .get(&unit.tools, &unit.env, &args.cwd)
        .context("toolchain")?;
    let prekey_now = key::prekey(
        &tc,
        args,
        &unit.env,
        &state.cfg().env_extra,
        unit.tools.len() > 1,
        &state.hc,
        &state.link,
    )
    .context("recomputing pre-key")?;
    let sources = abs.files.clone();
    let mut inputs = abs.files.clone();
    inputs.extend(args.input.iter().cloned());
    if prekey_now != unit.prekey {
        return racy(&args.cwd);
    }
    if let Some(p) = inputs
        .iter()
        .find(|f| any_changed_since(std::slice::from_ref(f), stamp))
    {
        return racy(p);
    }
    if let Some(p) = (args.externs.iter().filter_map(|e| e.path.as_deref()))
        .find(|f| extern_changed_since(f, stamp))
    {
        return racy(p);
    }

    if let Some(p) = unkeyed_archive(args, &unit.env, roots, exit_stamps) {
        crate::log::limited("unkeyed_archive", |n| {
            tracing::info!(
                "{}: not stored: {} holds objects of a static library that only its source \
                 names{}",
                args.crate_name.as_deref().unwrap_or("?"),
                p.display(),
                crate::log::more(n)
            )
        });
        return Ok(None);
    }

    let dep_info = dep_info_path(args);
    let needles = needles(roots);
    let mut dir_bound = mentions_target(&manifest, &needles);
    let needles = output_needles(args, roots);
    let mut outputs_bound = false;
    let mut stored = Vec::with_capacity(exit_stamps.len());
    // Eviction keeps the blobs until the entry that uses them is stored.
    let mut held = store.pending(&[]);
    progress();
    for (out, stamp) in exit_stamps {
        let Ok(meta) = std::fs::metadata(out) else {
            // rustc succeeded but did not write what we expected: don't guess.
            return Ok(None);
        };
        if !stamps_unchanged(std::slice::from_ref(&(out.clone(), *stamp))) {
            return racy(out);
        }
        let Some(enc) = encode_output(out, roots) else {
            return Ok(None);
        };
        let executable = meta.permissions().mode() & 0o111 != 0;
        let dep = Some(out) == dep_info.as_ref();
        let put = if dep {
            put_normalized_dep_info(&mut held, out, roots).map(|(d, mentions, size)| {
                dir_bound |= mentions;
                (d, size)
            })
        } else {
            let restored = (ran.remote.unwrap_or_default().iter())
                .find(|(p, d)| p == out && store.has_blob_sized(d, meta.len()))
                .map(|(_, d)| *d);
            // A restored output is scanned as its blob, the same bytes, just written here. The
            // paths in a link side file bind nothing.
            let scanned = restored.and_then(|d| store.plain_blob(&d));
            if !crate::outputs::is_link_side_file(args, out)
                && scan_with_progress(scanned.as_deref().unwrap_or(out), &needles, progress)
                    == Occurrence::Bound
            {
                dir_bound = true;
                outputs_bound = true;
            }
            match restored {
                Some(d) => {
                    held.hold(&[d]);
                    Ok((d, meta.len()))
                }
                None => held
                    .put_blob_with_progress(out, progress)
                    .map(|d| (d, meta.len())),
            }
        };
        match put {
            Ok((digest, size)) => {
                // The store holds a snapshot (a clone, or the text read): still carrying the
                // Exit stamp afterwards proves it was taken from the file rustc wrote. The `.d`
                // was also read for the manifest above, before this check.
                if !stamps_unchanged(std::slice::from_ref(&(out.clone(), *stamp))) {
                    return racy(out);
                }
                // Its bytes are the blob's (the normalized `.d`'s are not): dependents' keys
                // read the digest from the memo. rustc has exited and cargo waits on this
                // request, so nothing writes the file meanwhile.
                if !dep {
                    let _ = state.hc.record(out, digest);
                }
                stored.push(OutputRef {
                    path: enc,
                    digest,
                    exec: executable,
                    size,
                });
                progress();
            }
            Err(e) => return Ok(store_error(state, "storing output", &e)),
        }
    }
    let entry = Entry {
        outputs: stored,
        stdout: roots.normalize_bytes(stdout),
        stderr: roots.normalize_bytes(stderr),
        manifest: manifest.clone(),
        dir_bound,
        compile_ms: u64::try_from(ran.rustc.as_millis()).unwrap_or(u64::MAX),
        prekey: Some(unit.prekey),
        unit: Some(variants::unit_info(args, &unit.env, &tc.host)),
        remote: ran.remote.is_some(),
    };
    let entry_key = if dir_bound {
        key::bound_key(&key, roots)
    } else {
        key
    };
    if let Err(e) = store.put(&entry_key, &entry) {
        return Ok(store_error(state, "storing entry", &e));
    }
    crate::daemon::handle::claim(store, &entry_key, &entry, roots);
    drop(held);
    if let Err(e) = store.add_manifest(&unit.prekey, &manifest) {
        return Ok(store_error(state, "storing manifest", &e));
    }
    let cause = outputs_bound
        .then(|| crate::envutil::lookup(&unit.env, "CARGO_MANIFEST_DIR"))
        .flatten()
        .and_then(|p| bound_cause(&sources, Path::new(p)));
    Ok(Some(Ingested {
        key,
        entry_key,
        manifest,
        dir_bound,
        outputs_bound,
        cause,
    }))
}

fn store_error(state: &State, what: &str, e: &io::Error) -> Option<Ingested> {
    // The cache key can't be had: `status` and `doctor` say so; not a store failure.
    if crate::store::is_key_unavailable(e) {
        crate::log::limited("store_no_key", |n| {
            tracing::warn!("not caching: {e}{}", crate::log::more(n))
        });
        return None;
    }
    state.stats.store_errors.fetch_add(1, Ordering::Relaxed);
    crate::log::limited("store_error", |n| {
        tracing::error!("{what}: {e}{}", crate::log::more(n))
    });
    None
}

/// Store the `.d` with the roots normalized in its paths and `# env-dep:` values. Also says
/// whether it still names a root (another spelling of it), and the stored size.
fn put_normalized_dep_info(
    held: &mut PendingGuard<'_>,
    p: &Path,
    roots: &Roots,
) -> io::Result<(Digest, bool, u64)> {
    let mut d = parse_dep(&std::fs::read(p)?)?;
    map_dep_file(&mut d, &|b| normalize_path(b, roots))?;
    let mentions = dep_file_mentions(&d, &needles(roots));
    let text = write_dep_file(&d);
    let tmp = sibling_tmp(p);
    let res = std::fs::write(&tmp, &text).and_then(|()| held.put_blob(&tmp));
    let _ = std::fs::remove_file(&tmp);
    res.map(|d| (d, mentions, text.len() as u64))
}

/// `entry`'s outputs decoded for this invocation, in order: an error unless each is one of its
/// expected outputs or unpacked debuginfo files ([`crate::outputs::is_debug_object`]), named
/// once. Paths compare by their components ([`key::lexical`]), so `..` never matches.
pub fn entry_outputs(
    entry: &Entry,
    args: &RustcArgs,
    roots: &Roots,
) -> anyhow::Result<Vec<PathBuf>> {
    let expected: Vec<PathBuf> = expected_outputs(args)
        .iter()
        .map(|p| key::lexical(p))
        .collect();
    let mut seen: Vec<PathBuf> = Vec::with_capacity(entry.outputs.len());
    let mut out = Vec::with_capacity(entry.outputs.len());
    for o in &entry.outputs {
        let p = decode_output(&o.path, roots)?;
        let l = key::lexical(&p);
        if !expected.contains(&l) && !crate::outputs::is_debug_object(args, &p) {
            bail!("{} is not one of this unit's outputs", p.display());
        }
        if seen.contains(&l) {
            bail!("{} is among the outputs twice", p.display());
        }
        seen.push(l);
        out.push(p);
    }
    Ok(out)
}

/// The bytes of blob `digest`, text stored normalized that is to be written to `dst`. One that
/// doesn't read well is restored to a temp name beside `dst` first, which removes a blob a power
/// cut tore, with its entries; bytes that still are not the blob's are `InvalidData`.
pub(crate) fn read_normalized(
    store: &Store,
    digest: &Digest,
    dst: &Path,
    progress: &dyn Fn(),
) -> io::Result<Vec<u8>> {
    store.read_blob(digest).or_else(|_| {
        let tmp = sibling_tmp(dst);
        let res = store
            .restore_blob_with_progress(digest, &tmp, false, progress)
            .and_then(|()| std::fs::read(&tmp));
        let _ = std::fs::remove_file(&tmp);
        let b = res?;
        if crate::hashcache::hash_bytes(&b) != *digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "its stored text is corrupt",
            ));
        }
        Ok(b)
    })
}

/// Materialize `entry`'s outputs for this invocation (placeholders → `roots`) and record
/// the digests of the restored files in the hash cache. `progress` is called as each
/// output lands and every 64 MiB of a plain copy (the wrapper's heartbeats depend on it).
pub fn restore_entry(
    state: &State,
    store: &Store,
    entry: &Entry,
    args: &RustcArgs,
    roots: &Roots,
    progress: &dyn Fn(),
) -> anyhow::Result<()> {
    restore_entry_except(state, store, entry, args, roots, None, progress)
}

/// [`restore_entry`], leaving `keep` alone: a follower's rmeta, delivered earlier, that
/// pipelined dependents may already be reading (replacing it would also give it a new ctime,
/// making their ingest see a racy extern).
pub fn restore_entry_except(
    state: &State,
    store: &Store,
    entry: &Entry,
    args: &RustcArgs,
    roots: &Roots,
    keep: Option<&Path>,
    progress: &dyn Fn(),
) -> anyhow::Result<()> {
    let dep_info = dep_info_path(args);
    let dsts = entry_outputs(entry, args, roots)?;
    // The dir made last: a unit's outputs are mostly in one.
    let mut made: Option<PathBuf> = None;
    for (
        OutputRef {
            digest,
            exec: executable,
            ..
        },
        dst,
    ) in entry.outputs.iter().zip(dsts)
    {
        progress();
        if Some(dst.as_path()) == keep && dst.is_file() {
            continue;
        }
        if let Some(parent) = dst.parent().filter(|p| made.as_deref() != Some(*p)) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            made = Some(parent.to_path_buf());
        }
        if Some(&dst) == dep_info.as_ref() {
            // Stored normalized: written back with these roots.
            let text = read_normalized(store, digest, &dst, progress)
                .with_context(|| format!("restoring {}", dst.display()))?;
            let mut d = parse_dep(&text).with_context(|| format!("parsing {}", dst.display()))?;
            map_dep_file(&mut d, &|b| denormalize_path(b, roots))?;
            let mode = if *executable { 0o755 } else { 0o644 };
            write_atomic(&dst, &write_dep_file(&d), mode)
                .with_context(|| format!("writing {}", dst.display()))?;
        } else {
            store
                .restore_blob_with_progress(digest, &dst, *executable, progress)
                .with_context(|| format!("restoring {}", dst.display()))?;
            // Nobody else writes a unit's outputs while we hold the request.
            let _ = state.hc.record(&dst, *digest);
        }
    }
    progress();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::TARGET_PLACEHOLDER;

    /// Roots with only a target dir.
    fn tr(t: &Path) -> Roots {
        Roots {
            target: Some(t.to_path_buf()),
            ..Roots::default()
        }
    }

    /// Roots with a target dir and a checkout.
    fn roots(t: &Path, src: &Path) -> Roots {
        Roots {
            target: Some(t.to_path_buf()),
            src: Some(src.to_path_buf()),
            aliases: vec![],
            ..Roots::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_paths_roundtrip_through_placeholder() {
        let t = tr(Path::new("/w/target"));
        let enc = encode_output(Path::new("/w/target/debug/deps/libx.rlib"), &t).unwrap();
        assert_eq!(enc, "@MMRC_TARGET@/debug/deps/libx.rlib");
        assert_eq!(
            decode_output(&enc, &tr(Path::new("/o/t2"))).unwrap(),
            PathBuf::from("/o/t2/debug/deps/libx.rlib")
        );
        let none = Roots::default();
        assert!(decode_output(&enc, &none).is_err());
        assert!(decode_output("rel/x", &none).is_err());
        assert_eq!(
            decode_output("/abs/x", &none).unwrap(),
            PathBuf::from("/abs/x")
        );
        // An output in the checkout goes through the src placeholder.
        let a = roots(Path::new("/A/target"), Path::new("/A"));
        let enc = encode_output(Path::new("/A/gen/out.rs"), &a).unwrap();
        assert_eq!(enc, "@MMRC_SRC@/gen/out.rs");
        let b = roots(Path::new("/B/target"), Path::new("/B"));
        assert_eq!(
            decode_output(&enc, &b).unwrap(),
            PathBuf::from("/B/gen/out.rs")
        );
        assert!(decode_output(&enc, &tr(Path::new("/t"))).is_err());
    }

    /// A stored path is normalized only at a root it starts with, as
    /// `Roots::resolve` reads it back. A root after `=` or a space inside a path, a root followed
    /// by `=`, and a relative `.d` path that spells a placeholder all stay literal, so each
    /// manifest file and output resolves to itself, and its contents reach the full key.
    #[cfg(unix)]
    #[test]
    fn stored_paths_resolve_to_themselves() {
        let r = roots(Path::new("/t/A"), Path::new("/w"));
        let raw = DepInfo {
            files: vec![
                "/x/a=/t/A/y.rs".into(),
                "/x/b /w/z.rs".into(),
                "/t/A=q/v.rs".into(),
                "@MMRC_TARGET@/q.rs".into(),
                "src/lib.rs".into(),
                "/t/A/out/g.rs".into(),
            ],
            env: vec![],
        };
        let abs = key::absolutize(&raw, Path::new("/w"));
        let m = normalize_manifest(&abs, &r).unwrap();
        assert_eq!(resolve_manifest(&m, &r), abs.files);
        // Moved to another checkout and target dir, only a leading root moves.
        let other = roots(Path::new("/t/B"), Path::new("/B"));
        let moved: Vec<PathBuf> = [
            "/x/a=/t/A/y.rs",
            "/x/b /w/z.rs",
            "/t/A=q/v.rs",
            "/B/@MMRC_TARGET@/q.rs",
            "/B/src/lib.rs",
            "/t/B/out/g.rs",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(resolve_manifest(&m, &other), moved);
        for p in &abs.files {
            let enc = encode_output(p, &r).unwrap();
            assert_eq!(&decode_output(&enc, &r).unwrap(), p);
        }
    }

    #[test]
    fn rewrite_moves_text_between_target_dirs() {
        let a = tr(Path::new("/w/tA"));
        let b = tr(Path::new("/w/tB"));
        let line = br#"{"artifact":"/w/tA/debug/deps/libx.rmeta","emit":"metadata"}"#;
        assert_eq!(
            rewrite(line, &a, &b),
            br#"{"artifact":"/w/tB/debug/deps/libx.rmeta","emit":"metadata"}"#.to_vec()
        );
        // Not a whole path prefix: untouched.
        assert_eq!(rewrite(b"/w/tAB/x", &a, &b), b"/w/tAB/x".to_vec());
        // Non-UTF-8 text still gets the target dir replaced.
        let raw = [b"\xff /w/tA/x".as_slice()].concat();
        assert_eq!(rewrite(&raw, &a, &b), b"\xff /w/tB/x".to_vec());
        // Checkouts move too; the target dir inside the checkout wins.
        let ca = roots(Path::new("/A/target"), Path::new("/A"));
        let cb = roots(Path::new("/t/B"), Path::new("/B"));
        assert_eq!(
            rewrite(b"/A/src/x.rs /A/target/d/y", &ca, &cb),
            b"/B/src/x.rs /t/B/d/y".to_vec()
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_uses_src_placeholder() {
        let td = tempfile::tempdir().unwrap();
        let w = td.path().join("A");
        let t = w.join("target");
        std::fs::create_dir_all(t.join("deps")).unwrap();
        let since = SystemTime::now() - Duration::from_secs(5);
        std::fs::write(
            t.join("deps/x.d"),
            format!(
                "{0}/deps/x.d: src/lib.rs src/m.rs /abs/e.rs {0}/out/g.rs\n\n# env-dep:D={1}/sub\n",
                t.display(),
                w.display()
            ),
        )
        .unwrap();
        let argv: Vec<std::ffi::OsString> = [
            "src/lib.rs",
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "--out-dir",
        ]
        .iter()
        .map(Into::into)
        .chain([t.join("deps").into_os_string()])
        .collect();
        let args = crate::args::parse(&argv, &w).unwrap();
        let r = roots(&t, &w);
        let m = read_manifest(&args, &r, since).unwrap();
        assert_eq!(
            m.files,
            vec![
                PathBuf::from("@MMRC_SRC@/src/lib.rs"),
                PathBuf::from("@MMRC_SRC@/src/m.rs"),
                PathBuf::from("/abs/e.rs"),
                PathBuf::from("@MMRC_TARGET@/out/g.rs"),
            ]
        );
        assert_eq!(m.env, vec![("D".into(), Some("@MMRC_SRC@/sub".into()))]);
        // Resolved for another checkout and target dir.
        let other = roots(Path::new("/t/B"), Path::new("/B"));
        assert_eq!(
            resolve_manifest(&m, &other),
            vec![
                PathBuf::from("/B/src/lib.rs"),
                PathBuf::from("/B/src/m.rs"),
                PathBuf::from("/abs/e.rs"),
                PathBuf::from("/t/B/out/g.rs"),
            ]
        );
    }

    #[test]
    fn manifest_normalized_paths_and_env() {
        let abs = DepInfo {
            files: vec![
                "/w/src/lib.rs".into(),
                "/w/t/debug/build/x/h/out/g.rs".into(),
            ],
            env: vec![
                ("OUT_DIR".into(), Some("/w/t/debug/build/x/h/out".into())),
                ("X".into(), None),
            ],
        };
        let m = normalize_manifest(&abs, &tr(Path::new("/w/t"))).unwrap();
        assert_eq!(
            m.files,
            vec![
                PathBuf::from("/w/src/lib.rs"),
                PathBuf::from("@MMRC_TARGET@/debug/build/x/h/out/g.rs")
            ]
        );
        assert_eq!(
            m.env[0].1.as_deref(),
            Some("@MMRC_TARGET@/debug/build/x/h/out")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ctime_change_counts_even_with_old_mtime() {
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("a.rs");
        std::fs::write(&f, "x").unwrap();
        let s = Stamp::begin(td.path());
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        assert!(any_changed_since(std::slice::from_ref(&f), &s));
        // A file changed in the same tick of the filesystem's clock (Linux's is coarse) counts
        // as changed: the later stamp is one taken on a later tick.
        let changed = change_of(&f, &std::fs::metadata(&f).unwrap()).unwrap().0;
        let later = loop {
            let later = Stamp::begin(td.path());
            if later.floor() > changed {
                break later;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(!any_changed_since(std::slice::from_ref(&f), &later));
        assert!(any_changed_since(&[td.path().join("gone.rs")], &later));
    }

    /// A source that is a symlink, pointed at another file during the compile, counts as
    /// changed though that file is older than the stamp.
    #[cfg(unix)]
    #[test]
    fn a_symlink_pointed_elsewhere_counts_as_changed() {
        let td = tempfile::tempdir().unwrap();
        let (one, two, link) = (
            td.path().join("one.rs"),
            td.path().join("two.rs"),
            td.path().join("lib.rs"),
        );
        std::fs::write(&one, "1").unwrap();
        std::fs::write(&two, "2").unwrap();
        std::os::unix::fs::symlink(&one, &link).unwrap();
        let made = std::fs::symlink_metadata(&link).unwrap();
        let made = change_of(&link, &made).unwrap().0;
        let s = loop {
            let s = Stamp::begin(td.path());
            if s.floor() > made {
                break s;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert!(!any_changed_since(std::slice::from_ref(&link), &s));
        let new = td.path().join("new");
        std::os::unix::fs::symlink(&two, &new).unwrap();
        std::fs::rename(&new, &link).unwrap();
        assert!(!any_changed_since(std::slice::from_ref(&two), &s));
        assert!(any_changed_since(std::slice::from_ref(&link), &s));
        // An edit of the file it points at counts as before.
        let s = loop {
            let s = Stamp::begin(td.path());
            if !any_changed_since(std::slice::from_ref(&link), &s) {
                break s;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        std::fs::write(&two, "3").unwrap();
        assert!(any_changed_since(std::slice::from_ref(&link), &s));
    }

    /// The floor comes from the filesystem's clock, so an edit made after the stamp never
    /// reads as older than it (a wall-clock floor can be ahead of Linux's coarse file times).
    #[test]
    fn stamp_floor_never_after_later_edit() {
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("a.rs");
        for i in 0..1000 {
            let s = Stamp::begin(td.path());
            assert_ne!(s.floor(), UNIX_EPOCH);
            std::fs::write(&f, i.to_string()).unwrap();
            let m = std::fs::metadata(&f).unwrap();
            let (c, dev) = change_of(&f, &m).unwrap();
            assert_eq!(dev, s.dev());
            assert!(
                changed_since(&f, &m, &s),
                "edit {i}: ctime {c:?} before floor {:?}",
                s.floor()
            );
        }
    }

    /// On another device the floor counts in whole seconds: a ctime 0.5 s before the floor but
    /// in the same second is changed.
    #[test]
    fn other_device_compared_at_seconds() {
        let at = |s: u64, ms: u64| UNIX_EPOCH + Duration::from_millis(s * 1000 + ms);
        let s = Stamp::fixed(at(100, 700), 1);
        assert!(!changed_at(at(100, 200), 1, &s), "same device: exact");
        assert!(changed_at(at(100, 200), 2, &s), "other device: same second");
        assert!(
            !changed_at(at(99, 900), 2, &s),
            "other device: second before"
        );
        assert!(changed_at(at(100, 700), 1, &s));

        // Through real metadata, with the stamp's device injected.
        let td = tempfile::tempdir().unwrap();
        let f = td.path().join("a.rs");
        std::fs::write(&f, "x").unwrap();
        let m = std::fs::metadata(&f).unwrap();
        let (changed, dev) = change_of(&f, &m).unwrap();
        let c = changed.duration_since(UNIX_EPOCH).unwrap();
        let floor = UNIX_EPOCH + Duration::new(c.as_secs(), 999_999_999);
        // Asserted, not a guard that would skip the checks (fails only for a
        // ctime of exactly .999999999 s).
        assert!(changed < floor, "ctime {c:?} is the floor");
        assert!(!changed_since(&f, &m, &Stamp::fixed(floor, dev)));
        assert!(changed_since(&f, &m, &Stamp::fixed(floor, dev + 1)));
    }

    /// A second floor taken on another device compares that device's files as precisely as
    /// the first device's: a source edited in the same second, before the compile, is not
    /// changed. Other devices still count in whole seconds.
    #[test]
    fn second_floor_compares_its_device_exactly() {
        let at = |s: u64, ms: u64| UNIX_EPOCH + Duration::from_millis(s * 1000 + ms);
        let td = tempfile::tempdir().unwrap();
        let mut s = Stamp::fixed(at(100, 700), 1);
        s.other = Some((2, at(100, 710), Arc::new(StampFile(td.path().join("x")))));
        assert!(!changed_at(at(100, 200), 2, &s), "second device: exact");
        assert!(changed_at(at(100, 710), 2, &s));
        assert!(changed_at(at(100, 200), 3, &s), "third device: same second");

        // Taken in a dir on the first's device, nothing is added.
        let first = Stamp::begin(td.path());
        let both = first.and_in(&td.path().join("same"));
        assert!(both.other.is_none());
        assert!(!td.path().join("same").exists());
    }

    /// The `.d` and debug objects a compile wrote count as its own by the same
    /// rule as inputs: on another device than the stamp's (no target dir, so the stamp is in
    /// `<MMRC_DIR>/stamps`), the floor counts in whole seconds, and a coarser filesystem's
    /// mtime in the stamp's second is not older than the compile.
    #[test]
    fn written_files_on_another_device_compared_at_seconds() {
        let td = tempfile::tempdir().unwrap();
        let out = td.path().join("deps");
        std::fs::create_dir_all(&out).unwrap();
        for f in ["x-a.d", "x-a.1.rcgu.o"] {
            std::fs::write(out.join(f), "").unwrap();
        }
        let argv: Vec<std::ffi::OsString> = [
            "--crate-name",
            "x",
            "src/lib.rs",
            "--emit=dep-info,link",
            "-C",
            "extra-filename=-a",
            "--out-dir",
        ]
        .iter()
        .map(Into::into)
        .chain([out.clone().into_os_string()])
        .collect();
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let m = std::fs::metadata(out.join("x-a.d")).unwrap();
        let dev = crate::sys::fs::device(&out.join("x-a.d")).unwrap();
        let mtime = m.modified().unwrap().duration_since(UNIX_EPOCH).unwrap();
        // Later in the same second than the files' mtime.
        let floor = UNIX_EPOCH + Duration::new(mtime.as_secs(), 999_999_999);
        assert!(
            m.modified().unwrap() < floor,
            "mtime {mtime:?} is the floor"
        );
        let object = out.join("x-a.1.rcgu.o");
        // The bare floor (what these checks compared with before) calls them older.
        assert!(!dep_info_fresh(&args, floor));
        assert!(!all_outputs(&args, floor).contains(&object));
        let same = Stamp::fixed(floor, dev);
        assert!(!dep_info_fresh(&args, &same));
        assert!(!all_outputs(&args, &same).contains(&object));
        let other = Stamp::fixed(floor, dev + 1);
        assert!(dep_info_fresh(&args, &other));
        assert!(all_outputs(&args, &other).contains(&object));
    }

    #[cfg(unix)]
    #[test]
    fn stamp_removed_on_drop() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join(".mmrc-stamps");
        let s = Stamp::begin(td.path());
        let files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let name = files[0].file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(&format!("{}-", std::process::id())),
            "{name}"
        );
        let m = std::fs::metadata(&files[0]).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert_eq!(s.floor(), change_of(&files[0], &m).unwrap().0);
        let shared = s.clone();
        drop(s);
        assert!(files[0].exists(), "a clone keeps the file");
        drop(shared);
        assert!(!files[0].exists());

        // No stamp file: the floor is the epoch, so everything counts as changed.
        std::fs::write(td.path().join("plain"), "").unwrap();
        let none = Stamp::begin(&td.path().join("plain"));
        assert_eq!(none.floor(), UNIX_EPOCH);
        assert!(any_changed_since(&[td.path().join("plain")], &none));
    }

    #[test]
    fn manifest_naming_another_spelling_of_the_target_is_bound() {
        let n = vec![b"/tmp/t".to_vec(), b"/private/tmp/t".to_vec()];
        let clean = DepInfo {
            files: vec!["/w/src/lib.rs".into(), "@MMRC_TARGET@/debug/x.rs".into()],
            env: vec![("OUT_DIR".into(), Some("@MMRC_TARGET@/o".into()))],
        };
        assert!(!mentions_target(&clean, &n));
        let mut sibling = clean.clone();
        sibling.files.push("/tmp/tools/x.rs".into());
        assert!(!mentions_target(&sibling, &n));
        let mut f = clean.clone();
        f.files.push("/private/tmp/t/debug/build/x/out/g.rs".into());
        assert!(mentions_target(&f, &n));
        let mut e = clean.clone();
        e.env
            .push(("OUT_DIR".into(), Some("/private/tmp/t/o".into())));
        assert!(mentions_target(&e, &n));
    }

    /// A root spelling that normalization leaves alone (the canonical checkout)
    /// is still found where the other root directly follows it: that root's placeholder ends
    /// the path as the root's own leading `/` did.
    #[test]
    fn spelling_followed_by_a_root_is_found() {
        let td = tempfile::tempdir().unwrap();
        // `)` is no path character, so the target dir right after it is a whole path.
        let real = td.path().join("ck(2)");
        std::fs::create_dir(&real).unwrap();
        let link = td.path().join("lnk");
        crate::sys::fs::symlink(&real, &link).unwrap();
        let r = roots(Path::new("/w/t"), &link);
        let raw = format!("{}/w/t/x.rs", real.canonicalize().unwrap().display());
        let n = needles(&r);
        let abs = DepInfo {
            files: vec![raw.clone().into()],
            env: vec![("OUT_DIR".into(), Some(raw.clone()))],
        };
        let m = normalize_manifest(&abs, &r).unwrap();
        // A path is normalized at its start only: this one starts with
        // no root it knows, so it stays as it was, and names the checkout plainly.
        assert_eq!(m.files[0].to_str().unwrap(), raw, "{m:?}");
        assert!(mentions_target(&m, &n), "{m:?}");
        // An env value is normalized wherever a root appears: the spelling is followed by
        // the target dir's placeholder, and still found.
        let env = m.env[0].1.as_deref().unwrap();
        assert!(env.contains(&format!("){TARGET_PLACEHOLDER}")), "{m:?}");
        let env_only = DepInfo {
            files: vec![],
            env: m.env.clone(),
        };
        assert!(mentions_target(&env_only, &n), "{m:?}");
        let mut d = parse_dep(format!("{raw}: {raw}\n").as_bytes()).unwrap();
        map_dep_file(&mut d, &|b| normalize_path(b, &r)).unwrap();
        assert!(dep_file_mentions(&d, &n), "{d:?}");
        assert!(!contains_any(b"/c/x@MMRC_TARGETX", &[b"/c/x".to_vec()]));
    }

    /// A lib `x` with source `src`, compiled by the real rustc in `<td>/w` (target dir
    /// `<td>/w/target`), ready to ingest into a store in `<td>/store`.
    struct Compiled {
        state: State,
        store: Store,
        unit: Unit,
        stamp: Stamp,
        exit: Vec<(PathBuf, FileStamp)>,
        tc: std::sync::Arc<crate::toolchain::Toolchain>,
    }

    fn compile_lib(td: &Path, src: &str) -> Compiled {
        use crate::config::{Config, Paths};
        use crate::daemon::server::Options;
        // Cargo's working dir is a real path; macOS's temp dir is reached through a link.
        let td = &crate::sys::fs::simplified(&td.canonicalize().unwrap());
        let paths = Paths {
            dir: td.join("state"),
            socket: td.join("state/d.sock"),
            config_file: td.join("none.toml"),
        };
        let cfg = Config {
            cores: Some(1),
            ..Config::default()
        };
        let state = State::new(&paths, cfg, Options::for_paths(&paths));
        let store = Store::open(&td.join("store"), u64::MAX).unwrap();
        let w = td.join("w");
        let deps = w.join("target/debug/deps");
        std::fs::create_dir_all(w.join("src")).unwrap();
        std::fs::create_dir_all(&deps).unwrap();
        let lib = w.join("src/lib.rs");
        std::fs::write(&lib, src).unwrap();
        let argv: Vec<OsString> = [
            "--crate-name",
            "x",
            "--edition=2021",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "opt-level=0",
            "--cfg",
            "feature=\"std\"",
            "-C",
            "extra-filename=-0123",
            "--out-dir",
            deps.to_str().unwrap(),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        // This process's env (for rustc) without what cargo set for the test binary.
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| !k.starts_with("CARGO_") || k == "CARGO_HOME")
            .collect();
        env.extend([
            ("CARGO_PKG_NAME".into(), "x".into()),
            ("CARGO_PKG_VERSION".into(), "0.1.0".into()),
            ("CARGO_MANIFEST_DIR".into(), w.to_str().unwrap().into()),
        ]);
        let tools = vec![PathBuf::from("rustc")];
        let tc = state.tcs.get(&tools, &env, &w).unwrap();
        // The wrapper's remaps first, as it runs every compile.
        let bare = crate::args::parse(&argv, &w).unwrap();
        let argv: Vec<OsString> =
            key::wrapper_remaps(&bare, &Roots::of(&bare, &env), Some(&tc.sysroot), None)
                .into_iter()
                .map(|(from, to)| format!("--remap-path-prefix={}={to}", from.display()).into())
                .chain(argv)
                .collect();
        let args = crate::args::parse(&argv, &w).unwrap();
        let prekey = key::prekey(
            &tc,
            &args,
            &env,
            &state.cfg().env_extra,
            false,
            &state.hc,
            &state.link,
        )
        .unwrap();
        let unit = Unit {
            roots: Roots::of(&args, &env),
            args,
            tools,
            env,
            prekey,
            tc: tc.clone(),
        };
        // A floor after the source was written (file times can be coarse).
        let stamp = loop {
            let s = Stamp::begin(&deps);
            if !any_changed_since(std::slice::from_ref(&lib), &s) {
                break s;
            }
        };
        let st = std::process::Command::new("rustc")
            .args(&unit.args.argv)
            .current_dir(&w)
            .env_clear()
            .envs(unit.env.iter().cloned())
            .env("MMRC_DISABLE", "1")
            .status()
            .unwrap();
        assert!(st.success());
        let exit = fingerprint(&all_outputs(&unit.args, &stamp));
        Compiled {
            state,
            store,
            unit,
            stamp,
            exit,
            tc,
        }
    }

    /// An entry whose output names its checkout (`env!("CARGO_MANIFEST_DIR")` kept as a string)
    /// says so apart from its manifest: a peer's compile of it would name its scratch dir.
    #[test]
    fn ingest_tells_an_output_naming_its_roots() {
        let ran = || Ran {
            remote: None,
            rustc: Duration::from_millis(1),
        };
        let td = tempfile::tempdir().unwrap();
        let c = compile_lib(
            td.path(),
            "pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n",
        );
        let (state, store, unit) = (&c.state, &c.store, &c.unit);
        let ing = ingest(
            state,
            store,
            unit,
            &c.stamp,
            &c.exit,
            b"",
            b"",
            &|| {},
            ran(),
        )
        .unwrap()
        .expect("stored");
        assert!(ing.outputs_bound && ing.dir_bound);
        assert_eq!(
            ing.cause.as_deref(),
            Some("src/lib.rs:1: pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }")
        );
        // A library is named in `status`; a binary (nothing depends on it) is not.
        state.bound_crate(unit, ing.cause.clone());
        state.bound_crate(unit, ing.cause.clone());
        let bound = state.bound_crates.lock().unwrap().clone();
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].krate, "x");
        let mut bin = c;
        bin.unit.args.crate_types = vec![crate::args::CrateType::Bin];
        bin.unit.args.crate_name = Some("y".into());
        bin.state.bound_crate(&bin.unit, None);
        assert_eq!(bin.state.bound_crates.lock().unwrap().len(), 1);
        let td = tempfile::tempdir().unwrap();
        let c = compile_lib(td.path(), "pub fn f() -> u32 { 1 }\n");
        let (state, store, unit) = (&c.state, &c.store, &c.unit);
        let ing = ingest(
            state,
            store,
            unit,
            &c.stamp,
            &c.exit,
            b"",
            b"",
            &|| {},
            ran(),
        )
        .unwrap()
        .expect("stored");
        assert!(!ing.outputs_bound && !ing.dir_bound);
        assert_eq!(ing.cause, None);
    }

    /// The cause of a bound crate is the first path macro in its sources outside comments,
    /// test files and the code after `#[cfg(test)]`.
    #[test]
    fn bound_cause_skips_comments_and_tests() {
        let td = tempfile::tempdir().unwrap();
        let pkg = td.path().join("p");
        std::fs::create_dir_all(pkg.join("src/tests")).unwrap();
        let file = |rel: &str, text: &str| {
            std::fs::write(pkg.join(rel), text).unwrap();
            pkg.join(rel)
        };
        let t1 = file(
            "src/tests.rs",
            "const A: &str = env!(\"CARGO_MANIFEST_DIR\");\n",
        );
        let t2 = file(
            "src/tests/x.rs",
            "const A: &str = env!(\"CARGO_MANIFEST_DIR\");\n",
        );
        let m = file(
            "src/m.rs",
            "fn f() {}\n#[cfg(test)]\nconst A: &str = env!(\"OUT_DIR\");\n",
        );
        let lib = file(
            "src/lib.rs",
            "// env!(\"CARGO_MANIFEST_DIR\")\n\n  const P: &str = env!(\"OUT_DIR\");\n",
        );
        let outside = td.path().join("o.rs");
        std::fs::write(&outside, "const A: &str = env!(\"OUT_DIR\");\n").unwrap();
        let files = [outside, t1, t2, m, lib];
        assert_eq!(
            bound_cause(&files, &pkg).as_deref(),
            Some("src/lib.rs:3: const P: &str = env!(\"OUT_DIR\");")
        );
        assert_eq!(bound_cause(&files[..4], &pkg), None);
    }

    /// Ingest leaves its outputs memoized: the dependents that hash them for their keys read
    /// no file. The `.d`, stored normalized, is not.
    #[test]
    fn ingest_leaves_outputs_memoized() {
        // Another program (a search index, a virus scanner) may mark a new file meanwhile, which
        // changes its ctime: such a one is rightly read again.
        const TRIES: usize = 20;
        let read_again: Vec<usize> = (0..TRIES)
            .map(|i| {
                std::thread::sleep(std::time::Duration::from_millis(50 * i as u64));
                outputs_read_after_ingest()
            })
            .take_while(|&n| n > 0)
            .collect();
        assert!(
            read_again.len() < TRIES,
            "outputs read again: {read_again:?}"
        );
    }

    /// How many of a compile's outputs are read when they are hashed after its ingest.
    fn outputs_read_after_ingest() -> usize {
        use crate::hashcache::Stamp;
        use std::sync::atomic::Ordering::SeqCst;
        let td = tempfile::tempdir().unwrap();
        let c = compile_lib(td.path(), "pub fn f() -> u32 { 1 }\n");
        let ran = Ran {
            remote: None,
            rustc: Duration::from_millis(1),
        };
        ingest(
            &c.state,
            &c.store,
            &c.unit,
            &c.stamp,
            &c.exit,
            b"",
            b"",
            &|| {},
            ran,
        )
        .unwrap()
        .expect("stored");
        // As [`compile_lib`] names them.
        let real = crate::sys::fs::simplified(&td.path().canonicalize().unwrap());
        let deps = real.join("w/target/debug/deps");
        let opens = c.state.hc.opens.load(SeqCst);
        for out in ["libx-0123.rlib", "libx-0123.rmeta"] {
            let p = deps.join(out);
            let (memo, now) = (c.state.hc.memoized(&p), Stamp::of_path(&p).unwrap());
            if memo != Some(now) {
                eprintln!("{out}: memoized {memo:?}, now {now:?}");
            }
            let want = crate::hashcache::hash_bytes(&std::fs::read(&p).unwrap());
            assert_eq!(c.state.hc.hash_file(&p).unwrap(), want, "{out}");
        }
        c.state.hc.opens.load(SeqCst) - opens
    }

    /// A stored entry records its cargo unit (package, target, profile,
    /// features), for `doctor`'s feature variants.
    #[test]
    fn ingest_records_unit_info() {
        use crate::store::UnitInfo;
        let td = tempfile::tempdir().unwrap();
        let Compiled {
            state,
            store,
            unit,
            stamp,
            exit,
            tc,
        } = compile_lib(td.path(), "pub fn f() {}\n");
        let local = Ran {
            remote: None,
            rustc: Duration::from_millis(1234),
        };
        let ing = ingest(
            &state,
            &store,
            &unit,
            &stamp,
            &exit,
            b"",
            b"",
            &|| {},
            local,
        )
        .unwrap()
        .expect("stored");
        let e = store.get(&ing.entry_key).unwrap();
        assert!(!e.remote);
        // The entry's compile time is rustc's as measured, not the time since the stamp (which
        // takes in the store's own work): what a hit of it saves.
        assert_eq!(e.compile_ms, 1234);
        // A peer's compile is recorded as one, with its time there.
        let ran = Ran {
            remote: Some(&[]),
            rustc: Duration::from_millis(870),
        };
        let again = ingest(&state, &store, &unit, &stamp, &exit, b"", b"", &|| {}, ran)
            .unwrap()
            .expect("stored");
        assert_eq!(again.entry_key, ing.entry_key);
        assert!(store.get(&ing.entry_key).unwrap().remote);
        assert_eq!(store.get(&ing.entry_key).unwrap().compile_ms, 870);
        assert_eq!(
            e.unit,
            Some(UnitInfo {
                package: "x".into(),
                version: "0.1.0".into(),
                target: tc.host.clone(),
                crate_types: vec!["lib".into()],
                profile: "opt-level=0".into(),
                features: vec!["std".into()],
            })
        );
    }

    /// An entry naming a path that is not one of the invocation's outputs, or naming one
    /// twice, restores nothing; one naming its outputs and unpacked debuginfo restores.
    #[cfg(unix)]
    #[test]
    fn restore_writes_only_the_invocations_outputs() {
        use crate::config::{Config, Paths};
        use crate::daemon::server::Options;
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let state = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let t = td.path().join("t");
        let src = td.path().join("blob");
        std::fs::write(&src, "bytes").unwrap();
        let d = store.put_blob(&src).unwrap();
        let out = |path: String| OutputRef {
            path,
            digest: d,
            exec: true,
            size: 5,
        };
        let entry = |paths: Vec<String>| Entry {
            outputs: paths.into_iter().map(out).collect(),
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        let argv: Vec<std::ffi::OsString> = [
            "src/lib.rs",
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "--emit=metadata,link",
            "-C",
            "extra-filename=-h",
            "--out-dir",
        ]
        .iter()
        .map(Into::into)
        .chain([t.join("./deps").into_os_string()])
        .collect();
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let rlib = format!("{TARGET_PLACEHOLDER}/deps/libx-h.rlib");
        let outside = td.path().join("outside");
        let escape = format!("{TARGET_PLACEHOLDER}/deps/../../outside");
        for bad in [
            vec![rlib.clone(), outside.to_str().unwrap().to_string()],
            vec![rlib.clone(), escape],
            vec![
                rlib.clone(),
                format!("{TARGET_PLACEHOLDER}/deps/liby-h.rlib"),
            ],
            vec![rlib.clone(), rlib.clone()],
        ] {
            let err = restore_entry(&state, &store, &entry(bad.clone()), &args, &tr(&t), &|| {});
            assert!(err.is_err(), "{bad:?}");
            assert!(!outside.exists(), "{bad:?}");
            assert!(!t.join("deps/libx-h.rlib").exists(), "{bad:?}");
        }
        let good = vec![
            format!("{TARGET_PLACEHOLDER}/deps/libx-h.rmeta"),
            rlib,
            format!("{TARGET_PLACEHOLDER}/deps/x-h.x.1a2b-cgu.0.rcgu.o"),
        ];
        restore_entry(&state, &store, &entry(good), &args, &tr(&t), &|| {}).unwrap();
        assert_eq!(std::fs::read(t.join("deps/libx-h.rlib")).unwrap(), b"bytes");
        assert!(t.join("deps/x-h.x.1a2b-cgu.0.rcgu.o").exists());
    }

    /// A restore reports progress per output (and per 64 MiB of plain copy), so a long one
    /// keeps its wrapper's heartbeats going.
    #[test]
    fn restore_reports_progress_per_output() {
        use crate::config::{Config, Paths};
        use crate::daemon::server::Options;
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let cfg = Config {
            cores: Some(1),
            ..Config::default()
        };
        let state = State::new(&paths, cfg, Options::for_paths(&paths));
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let t = td.path().join("t");
        let mut outputs = Vec::new();
        for (name, text) in [
            ("libx.rlib", "libx.rlib"),
            ("libx.rmeta", "libx.rmeta"),
            ("x.d", "@MMRC_TARGET@/deps/x.d: src/lib.rs\n"),
        ] {
            let src = td.path().join(name);
            std::fs::write(&src, text).unwrap();
            let d = store.put_blob(&src).unwrap();
            outputs.push(OutputRef {
                path: format!("{TARGET_PLACEHOLDER}/deps/{name}"),
                digest: d,
                exec: false,
                size: 1,
            });
        }
        let entry = Entry {
            outputs,
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        let argv: Vec<std::ffi::OsString> = [
            "src/lib.rs",
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "--out-dir",
        ]
        .iter()
        .map(Into::into)
        .chain([t.join("deps").into_os_string()])
        .collect();
        let args = crate::args::parse(&argv, td.path()).unwrap();
        let calls = std::cell::Cell::new(0);
        restore_entry(&state, &store, &entry, &args, &tr(&t), &|| {
            calls.set(calls.get() + 1)
        })
        .unwrap();
        assert!(calls.get() >= 3, "{} progress calls", calls.get());
        assert_eq!(
            std::fs::read(t.join("deps/libx.rlib")).unwrap(),
            b"libx.rlib"
        );
    }

    /// A stored `.d` names the checkout through the src placeholder; restoring it for another
    /// checkout writes that checkout's paths.
    #[cfg(unix)]
    #[test]
    fn restore_writes_requesters_checkout_into_dep_info() {
        use crate::config::{Config, Paths};
        use crate::daemon::server::Options;
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let cfg = Config {
            cores: Some(1),
            ..Config::default()
        };
        let state = State::new(&paths, cfg, Options::for_paths(&paths));
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        // Roots with spaces: in the `.d` a dependency's space is escaped, an output's isn't.
        let (wa, wb) = (td.path().join("A a"), td.path().join("B b"));
        let (ta, tb) = (td.path().join("t A"), td.path().join("t B"));
        let dot_d = |t: &Path, w: &Path| {
            let esc = |p: PathBuf| p.to_str().unwrap().replace(' ', "\\ ");
            let data = esc(w.join("shared/data.txt"));
            let gen_rs = esc(t.join("o/gen.rs"));
            format!(
                "{0}/deps/x.d: src/lib.rs {data} {gen_rs}\n\nsrc/lib.rs:\n{data}:\n{gen_rs}:\n\n\
                 # env-dep:OUT_DIR={1}/o\n",
                t.display(),
                t.display(),
            )
        };
        // The leader's `.d`, as rustc wrote it in checkout A.
        std::fs::create_dir_all(ta.join("deps")).unwrap();
        let dep = ta.join("deps/x.d");
        std::fs::write(&dep, dot_d(&ta, &wa)).unwrap();
        let (d, mentions, size) =
            put_normalized_dep_info(&mut store.pending(&[]), &dep, &roots(&ta, &wa)).unwrap();
        assert!(!mentions);
        let stored = io::read_to_string(store.open_blob(&d).unwrap()).unwrap();
        assert!(
            !stored.contains("t A") && !stored.contains("t\\ A"),
            "{stored}"
        );
        assert!(
            !stored.contains("A a") && !stored.contains("A\\ a"),
            "{stored}"
        );
        let entry = Entry {
            outputs: vec![OutputRef {
                path: format!("{TARGET_PLACEHOLDER}/deps/x.d"),
                digest: d,
                exec: false,
                size,
            }],
            stdout: vec![],
            stderr: vec![],
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 0,
            prekey: None,
            unit: None,
            remote: false,
        };
        let argv: Vec<std::ffi::OsString> = [
            "src/lib.rs",
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata",
            "--out-dir",
        ]
        .iter()
        .map(Into::into)
        .chain([tb.join("deps").into_os_string()])
        .collect();
        let args = crate::args::parse(&argv, &wb).unwrap();
        restore_entry(&state, &store, &entry, &args, &roots(&tb, &wb), &|| {}).unwrap();
        assert_eq!(
            std::fs::read_to_string(tb.join("deps/x.d")).unwrap(),
            dot_d(&tb, &wb)
        );
        // The follower's copy goes through the same rewrite.
        assert_eq!(
            rewrite_dep_info(
                dot_d(&ta, &wa).as_bytes(),
                &roots(&ta, &wa),
                &roots(&tb, &wb)
            )
            .unwrap(),
            dot_d(&tb, &wb).into_bytes()
        );
    }

    /// Paths move as whole paths, escaped as rustc escapes them; anything else is left
    /// alone; a `.d` not in rustc's format is `InvalidData`.
    #[test]
    fn rewrite_dep_info_is_structured() {
        let a = roots(Path::new("/w/my target"), Path::new("/w/a b"));
        let b = roots(Path::new("/x/t"), Path::new("/y/c#d"));
        let from = b"/w/my target/d/x.d: src/lib.rs /w/a\\ b/s.rs /w/a\\ bc/s.rs /w/my\\ target/o/g.rs\n\n\
                     /w/a\\ b/s.rs:\n\n# env-dep:OUT_DIR=/w/my target/o\n# env-dep:X=/w/a bc\n";
        assert_eq!(
            String::from_utf8(rewrite_dep_info(from, &a, &b).unwrap()).unwrap(),
            "/x/t/d/x.d: src/lib.rs /y/c#d/s.rs /w/a\\ bc/s.rs /x/t/o/g.rs\n\n\
             /y/c#d/s.rs:\n\n# env-dep:OUT_DIR=/x/t/o\n# env-dep:X=/w/a bc\n"
        );
        let e = rewrite_dep_info(b"/w/my target/x.d: a  b\n", &a, &b).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}
