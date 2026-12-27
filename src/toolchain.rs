//! Toolchain identity: which rustc (and clippy-driver) a compile runs, and what it says about
//! its targets.
//!
//! - [`ToolchainCache`] resolves the tools of a request (rustup proxies run as given) to a
//!   [`Toolchain`] whose fingerprint is content-based and free of the install path:
//!   each tool's `-vV`, the driver, the host std, every non-system shared library they load
//!   (Mach-O load commands on macOS; on Linux ELF `DT_NEEDED`, less the C runtime and not
//!   followed past the system's library dirs), and, for a rustc without a commit hash, the
//!   Rust source trees rustc renders std snippets from. The linker pieces under
//!   `rustlib/<host>/bin` have a digest of their own ([`Toolchain::link_tools`]). The answer
//!   is memoized and re-checked against a cheap [`snapshot`] and a stat listing of the
//!   source trees.
//! - [`toolchain_id`] is the cheap identity of a rustc (`-vV` fields), [`origin`] where it was
//!   installed from (Homebrew, rustup).
//! - [`ToolchainCache::target_cfg`] is `rustc --print cfg` for a target, with the names `rustc
//!   --print file-names` gives its links: together they decide output file names.

use crate::Digest;
use crate::envutil::lookup;
use crate::hashcache::{HashCache, Stamp};
use crate::sys::fs::exe_path;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Identity of a rustc (and optional clippy-driver) installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toolchain {
    pub fingerprint: Digest,
    /// The tools apart from their host ([`cross_base_of`]): equal on machines of other hosts
    /// that run the same release and commit of the same tools.
    pub cross_base: Digest,
    /// The linker pieces ([`link_tools_of`]), which only a compile that links runs.
    pub link_tools: Digest,
    pub host: String,
    pub release: String,
    /// `commit-hash:` of the rustc's `-vV` (empty if it prints none).
    pub commit: String,
    pub sysroot: PathBuf,
}

impl Toolchain {
    /// The cheap identity of this toolchain's rustc, from the `-vV` it already ran.
    pub fn id(&self) -> ToolchainId {
        ToolchainId {
            release: self.release.clone(),
            commit: self.commit.clone(),
            host: self.host.clone(),
        }
    }
}

/// The cheap identity of a rustc: three fields of `rustc -vV`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolchainId {
    pub release: String,
    pub commit: String,
    pub host: String,
}

impl ToolchainId {
    /// The identity in `rustc -vV` output `vv`: `release:` and `host:` are required,
    /// `commit-hash:` is empty when absent.
    fn from_vv(vv: &str) -> std::io::Result<ToolchainId> {
        let need = |name: &str| {
            field(vv, name).ok_or_else(|| std::io::Error::other(format!("rustc -vV has no {name}")))
        };
        Ok(ToolchainId {
            release: need("release:")?,
            commit: field(vv, "commit-hash:").unwrap_or_default(),
            host: need("host:")?,
        })
    }
}

/// Identity of a binary on disk for [`toolchain_id`]'s memo: (dev, ino, size, mtime ns).
type BinaryStat = (u64, u64, u64, i128);

/// `rustc -vV` of `rustc`, memoized by the binary's (dev, ino, size, mtime), failures too (a
/// broken candidate runs once, not once per peer connection), but only those of a run that
/// completed ([`completed`]): one that could not start for want of processes or descriptors,
/// or was killed, is tried again next time. The rustc runs with an empty
/// environment in `/`; a symlink is followed for the memo key.
pub fn toolchain_id(rustc: &Path) -> std::io::Result<ToolchainId> {
    use crate::sys::fs::MetadataExt;
    type Memo = HashMap<BinaryStat, Result<ToolchainId, String>>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let m = std::fs::metadata(rustc)?;
    let st = crate::sys::fs::stat_of(rustc, &m)?;
    let key: BinaryStat = (
        st.dev,
        st.ino,
        m.size(),
        i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
    );
    let memo = MEMO.get_or_init(Default::default);
    if let Some(r) = memo.lock().unwrap_or_else(|p| p.into_inner()).get(&key) {
        return r.clone().map_err(std::io::Error::other);
    }
    let out = Command::new(rustc)
        .arg("-vV")
        .current_dir("/")
        .env_clear()
        .output();
    let keep = completed(&out);
    let r = out.map_err(|e| e.to_string()).and_then(|o| {
        if !o.status.success() {
            return Err(format!("{} -vV failed: {}", rustc.display(), o.status));
        }
        let vv = String::from_utf8(o.stdout).map_err(|e| e.to_string())?;
        ToolchainId::from_vv(&vv).map_err(|e| e.to_string())
    });
    if keep {
        memo.lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, r.clone());
    }
    r.map_err(std::io::Error::other)
}

/// The features of this machine's CPU, as `rustc` (run with `env`) resolves
/// `-C target-cpu=native`: its `target_feature` lines, sorted. Memoized per rustc for the
/// process's lifetime.
pub fn host_features(rustc: &Path, env: &[(String, String)]) -> std::io::Result<Arc<String>> {
    type Memo = HashMap<(PathBuf, Option<String>), Arc<String>>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let key = (
        rustc.to_path_buf(),
        lookup(env, "RUSTUP_TOOLCHAIN").map(str::to_string),
    );
    let memo = || (MEMO.get_or_init(Default::default).lock()).unwrap_or_else(|p| p.into_inner());
    if let Some(f) = memo().get(&key) {
        return Ok(f.clone());
    }
    let args = ["--print", "cfg", "-C", "target-cpu=native"];
    let cfg = run(rustc, &args, env, Path::new("/"))?;
    let mut features: Vec<&str> = (cfg.lines())
        .filter(|l| l.starts_with("target_feature="))
        .collect();
    features.sort_unstable();
    let f = Arc::new(features.join("\n"));
    memo().insert(key, f.clone());
    Ok(f)
}

/// Whether a run's result says something lasting about the binary: it ran and exited, or could
/// not be run for a reason of its own (not executable, bad format). Not so when it was killed
/// by a signal, or could not be started for want of processes, descriptors or memory, or
/// while its file was being written: those pass.
fn completed(out: &std::io::Result<std::process::Output>) -> bool {
    match out {
        Ok(o) => o.status.code().is_some(),
        Err(e) => !crate::sys::passing(e),
    }
}

/// Identity of a toolchain as invoked, for memoizing what it says about itself: each tool's
/// canonical path and mtime, `RUSTUP_TOOLCHAIN`, `RUSTUP_HOME`, and (without
/// `RUSTUP_TOOLCHAIN`) the nearest `rust-toolchain(.toml)` and its contents' digest, and that of
/// rustup's settings (its default toolchain and overrides) and linked toolchains; with it, that
/// of the dir the named toolchain is or links to. A memo hit
/// must still be checked against the sysroot [`snapshot`] (an in-place update keeps every one
/// of these).
/// Shared by the daemon's [`ToolchainCache`] and the wrapper's rustc-info memo.
pub type MemoKey = (
    Vec<(PathBuf, Option<SystemTime>)>,
    Option<String>,
    Option<String>,
    Option<(PathBuf, Option<Digest>)>,
    Option<Digest>,
);

/// A toolchain as computed, with the on-disk snapshot it was computed from: shared by every
/// [`MemoKey`] that resolved to it (worktrees of one repo pinning one toolchain, say), so a
/// key costs a pointer, not a copy.
#[derive(Debug)]
struct Resolved {
    tc: Arc<Toolchain>,
    snapshot: Vec<u8>,
    /// The dylibs the toolchain loads, re-checked by the snapshot.
    deps: Vec<PathBuf>,
    /// Each tool's `-vV` and a digest of the toolchain's file list ([`files_digest`]): with the
    /// snapshot and the key's tool identities, what a probe for another key must find to take
    /// this answer ([`ToolchainCache::reusable`]).
    vvs: Vec<String>,
    files: Digest,
    /// The generation of the sysroot's source trees ([`SrcState`]) the fingerprint covers;
    /// `None` when it covers none ([`src_identity`]), and they are never looked at.
    src_gen: Option<u64>,
}

/// A [`MemoKey`]'s answer, and when it was last used (the least recently used go first when
/// the memo is full).
#[derive(Debug)]
struct Memo {
    r: Arc<Resolved>,
    used: Instant,
}

/// What is known of one sysroot's source trees, kept once per sysroot whatever the
/// number of keys resolving to it: their stat listing, its digest (`None`: not computed
/// for this listing yet), a generation that changes with the listing, and when the listing was
/// last found unchanged (`None`: walk on the next use).
#[derive(Debug)]
struct SrcState {
    listing: Vec<u8>,
    digest: Option<Digest>,
    generation: u64,
    checked: Option<Instant>,
}

/// How long a source tree listing found unchanged is trusted before the trees are walked again.
/// A walk of rust-src stats some 3,700 files: tens of milliseconds, too much
/// for every request. An edit to the trees shows in the fingerprint within this time. Per
/// sysroot: one walk per `SRC_RECHECK` however many keys use it.
const SRC_RECHECK: Duration = Duration::from_secs(2);

/// Keys the memo holds before it sheds some: first those unused for [`MEMO_IDLE`] (keys
/// of deleted worktrees), then, if it is still full, the least recently used half. An entry
/// is a key and a pointer to a shared answer, so this many cost little; a key shed while in
/// use costs a probe on its next request.
const MEMO_CAP: usize = 1024;

/// How long a key may go unused before a full memo sheds it ([`MEMO_CAP`]).
const MEMO_IDLE: Duration = Duration::from_secs(600);

/// Memoizing resolver of [`Toolchain`] identities.
#[derive(Debug, Default)]
pub struct ToolchainCache {
    memo: Mutex<HashMap<MemoKey, Memo>>,
    /// The key misses being computed, each with the lock its computation holds: concurrent
    /// misses for one key compute it once, misses for other keys run alongside.
    computing: Mutex<HashMap<MemoKey, Arc<Mutex<()>>>>,
    /// Sysroot → what is known of its source trees: they are walked at most once per
    /// [`SRC_RECHECK`], and read again only when their listing changes.
    src: Mutex<HashMap<PathBuf, SrcState>>,
    /// The last source tree generation handed out ([`SrcState::generation`]).
    src_generations: AtomicU64,
    /// (Toolchain fingerprint, built-in target name) → its [`TargetCfg`] ([`Self::target_cfg`]).
    cfgs: Mutex<HashMap<(Digest, String), Arc<TargetCfg>>>,
    /// Held while asking rustc about a target, so concurrent misses ask once.
    asking_cfg: Mutex<()>,
    /// Source tree digests computed (each reads the trees' files), for tests.
    #[cfg(test)]
    src_digests: AtomicUsize,
    /// [`MEMO_CAP`] for this cache, for tests.
    #[cfg(test)]
    memo_cap: Option<usize>,
}

/// Held while hashing toolchain files, so caches of this process that miss together hash
/// each file once: the first fills [`DIGESTS`], the rest find its digests there.
static HASHING: Mutex<()> = Mutex::new(());

/// Content digests of toolchain files, shared by every cache of this process (re-checked by
/// stat, so a changed file is hashed again).
static DIGESTS: OnceLock<HashCache> = OnceLock::new();

/// The digests of toolchain files this process has: a toolchain found by the daemon left those of
/// its own std here.
pub(crate) fn digests() -> &'static HashCache {
    DIGESTS.get_or_init(HashCache::new)
}

fn run(
    tool: &Path,
    args: &[&str],
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<String> {
    let out = Command::new(tool)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "{} {:?} failed: {}",
            tool.display(),
            args,
            out.status
        )));
    }
    String::from_utf8(out.stdout).map_err(std::io::Error::other)
}

/// The value of `name` (e.g. `"commit-hash:"`) in `rustc -vV` output.
pub fn field(vv: &str, name: &str) -> Option<String> {
    vv.lines()
        .find_map(|l| l.strip_prefix(name))
        .map(|v| v.trim().to_string())
}

/// True for a usable rustc commit hash: non-empty hex (not `unknown`, as local builds print).
pub fn is_commit_hash(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// Whether rustup toolchain name `name` is one rustup installs from its channels: `stable`,
/// `beta`, `nightly` or a release (`1.92`, `1.92.0`), then optionally a date (`-2026-08-25`)
/// and a host triple. A name given by `rustup toolchain link` is none of these.
pub fn official_rustup_name(name: &str) -> bool {
    let mut parts = name.split('-').peekable();
    let channel = parts.next().unwrap_or_default();
    let release = |c: &str| {
        let n: Vec<&str> = c.split('.').collect();
        (2..=3).contains(&n.len())
            && n.iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    if !matches!(channel, "stable" | "beta" | "nightly") && !release(channel) {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    let dated = rest.len() >= 3
        && [4, 2, 2]
            .iter()
            .zip(&rest)
            .all(|(n, p)| p.len() == *n && p.bytes().all(|b| b.is_ascii_digit()));
    let triple = if dated { &rest[3..] } else { &rest[..] };
    triple.is_empty()
        || (triple.len() >= 2
            && triple[0].starts_with(|c: char| c.is_ascii_alphabetic())
            && (triple.iter()).all(|p| {
                !p.is_empty()
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
            }))
}

/// Whether `tc` writes what the same release does on every host: an official rustup build
/// (a channel or release name, [`official_rustup_name`]) with a commit hash. Such toolchains on
/// machines of other hosts have equal [`Toolchain::cross_base`]s exactly when they are the
/// same release.
pub fn host_free(tc: &Toolchain) -> bool {
    is_commit_hash(&tc.commit)
        && matches!(origin(tc), ToolchainOrigin::Rustup { toolchain } if official_rustup_name(&toolchain))
}

/// The commit hash in `rustc -vV` output, if it is a usable one ([`is_commit_hash`]).
pub fn commit_hash(vv: &str) -> Option<String> {
    field(vv, "commit-hash:").filter(|h| is_commit_hash(h))
}

fn feed(h: &mut blake3::Hasher, b: &[u8]) {
    h.update(&(b.len() as u64).to_le_bytes());
    h.update(b);
}

/// Nearest ancestor `rust-toolchain(.toml)` of `cwd`, with its contents' digest (`None`: not
/// readable). Of two in one dir, the one rustup reads: `rust-toolchain`.
fn toolchain_file(cwd: &Path) -> Option<(PathBuf, Option<Digest>)> {
    for d in cwd.ancestors() {
        for name in ["rust-toolchain", "rust-toolchain.toml"] {
            let f = d.join(name);
            if let Ok(m) = std::fs::metadata(&f)
                && m.is_file()
            {
                let digest = std::fs::read(&f).ok().map(|b| *blake3::hash(&b).as_bytes());
                return Some((f, digest));
            }
        }
    }
    None
}

/// Where a toolchain was installed from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolchainOrigin {
    /// A Homebrew keg: the sysroot is `<brew prefix>/Cellar/<formula>/<version>`.
    Homebrew {
        formula: String,
        version: String,
    },
    /// A rustup toolchain: the sysroot is `<RUSTUP_HOME>/toolchains/<toolchain>`, such as
    /// `1.100.1-aarch64-apple-darwin`.
    Rustup {
        toolchain: String,
    },
    Other,
}

impl std::fmt::Display for ToolchainOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolchainOrigin::Homebrew { formula, version } => {
                write!(f, "homebrew {formula} {version}")
            }
            ToolchainOrigin::Rustup { toolchain } => write!(f, "rustup {toolchain}"),
            ToolchainOrigin::Other => f.write_str("other"),
        }
    }
}

/// Whether `dir` is a rustup home: `~/.rustup`, this process's `RUSTUP_HOME`, or a dir holding
/// rustup's `settings.toml`.
fn is_rustup_home(dir: &Path) -> bool {
    dir.file_name().is_some_and(|n| n == ".rustup")
        || std::env::var_os("RUSTUP_HOME").is_some_and(|h| same_dir(Path::new(&h), dir))
        || dir.join("settings.toml").is_file()
}

/// Whether `a`, as a variable names it, is `b`, also through links (a rustc tells its sysroot
/// by its real path).
fn same_dir(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().ok();
    !a.as_os_str().is_empty() && (a == b || real(a).is_some_and(|a| Some(a) == real(b)))
}

/// The origin of a toolchain installed at `root`, if `root` is a keg or a rustup toolchain.
fn origin_of_root(root: &Path) -> Option<ToolchainOrigin> {
    let name = |p: &Path| p.file_name()?.to_str().map(str::to_string);
    let parent = root.parent()?;
    let grand = parent.parent()?;
    if grand.file_name().is_some_and(|n| n == "Cellar") {
        return Some(ToolchainOrigin::Homebrew {
            formula: name(parent)?,
            version: name(root)?,
        });
    }
    if parent.file_name().is_some_and(|n| n == "toolchains") && is_rustup_home(grand) {
        return Some(ToolchainOrigin::Rustup {
            toolchain: name(root)?,
        });
    }
    None
}

/// Where the toolchain at `sysroot` (run as `rustc_path`) was installed from: judged by the
/// sysroot, as given and canonicalized, then by the install root of the canonical
/// `rustc_path` (`<root>/bin/rustc`).
pub fn origin_at(rustc_path: &Path, sysroot: &Path) -> ToolchainOrigin {
    origin_of_root(sysroot)
        .or_else(|| origin_of_root(&std::fs::canonicalize(sysroot).ok()?))
        .or_else(|| {
            let rustc = std::fs::canonicalize(rustc_path).ok()?;
            origin_of_root(rustc.parent()?.parent()?)
        })
        .unwrap_or(ToolchainOrigin::Other)
}

/// Where toolchain `tc` was installed from (see [`origin_at`]), for status and doctor.
pub fn origin(tc: &Toolchain) -> ToolchainOrigin {
    origin_at(&tc.sysroot.join("bin/rustc"), &tc.sysroot)
}

/// A toolchain no other machine can install, because it is not a rustup one: a machine that
/// builds with it compiles its own work (and still serves others).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LocalOnly {
    /// The toolchain in words: `Homebrew rust 1.100.1`, `nix's rust 1.100.1`.
    pub what: String,
    /// Its rustc release.
    pub release: String,
    /// It is a Homebrew keg, which `mmrc setup` switches to rustup's.
    pub homebrew: bool,
}

impl LocalOnly {
    /// `tc` as a [`LocalOnly`]; `None` for a rustup toolchain.
    pub fn of(tc: &Toolchain) -> Option<LocalOnly> {
        Self::from_origin(&origin(tc), &tc.sysroot, &tc.release)
    }

    /// A toolchain of origin `origin`, at `sysroot`, of release `release`, as a [`LocalOnly`];
    /// `None` for a rustup toolchain.
    pub fn from_origin(
        origin: &ToolchainOrigin,
        sysroot: &Path,
        release: &str,
    ) -> Option<LocalOnly> {
        let (what, homebrew) = match origin {
            ToolchainOrigin::Rustup { .. } => return None,
            ToolchainOrigin::Homebrew { formula, .. } => {
                (format!("Homebrew {formula} {release}"), true)
            }
            ToolchainOrigin::Other if sysroot.starts_with("/nix/store") => {
                (format!("nix's rust {release}"), false)
            }
            ToolchainOrigin::Other if sysroot == Path::new("/usr") => {
                (format!("the distribution's rust {release}"), false)
            }
            ToolchainOrigin::Other => (format!("a rust {release} not from rustup"), false),
        };
        Some(LocalOnly {
            what,
            release: release.to_string(),
            homebrew,
        })
    }

    /// What is wrong, naming `machine`: the same words wherever it is read.
    pub fn text(&self, machine: &str) -> String {
        let what = &self.what;
        if self.homebrew {
            format!("{machine} builds with {what}, which other machines cannot install")
        } else {
            format!(
                "{machine} builds with {what}, which other machines cannot install: it compiles \
                 its own work and still serves others"
            )
        }
    }

    /// The one fix, run on `machine`.
    pub fn fix(&self, machine: &str) -> String {
        let r = &self.release;
        if self.homebrew {
            format!("run `mmrc setup` on {machine} to switch it to rustup's {r}")
        } else {
            format!("on {machine}, {}", self.install_rustup())
        }
    }

    /// What to run to build with rustup's release instead: install rustup with it as the
    /// default, then `mmrc setup`.
    pub fn install_rustup(&self) -> String {
        format!(
            "install rustup with {r} as the default (`curl --proto '=https' --tlsv1.2 -sSf \
             https://sh.rustup.rs | sh -s -- -y --default-toolchain {r}`), open a new login \
             shell and run `mmrc setup`",
            r = self.release
        )
    }
}

/// The files whose contents identify a toolchain, by path relative to the sysroot (dylibs the
/// tools load as `deps/<install-name leaf>`), plus those dylibs as the paths the loader
/// resolves (symlinks kept, so a retargeted link is seen).
#[derive(Debug, Default)]
struct Files {
    entries: Vec<(String, PathBuf)>,
    /// The linker pieces: `lib/rustlib/<host>/bin/**` less the [`unread_component_files`],
    /// and the dylibs they load, named as in `entries`.
    link: Vec<(String, PathBuf)>,
    deps: Vec<PathBuf>,
}

fn not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

/// Every file under `dir` (symlinks followed; a dangling one is listed as is), as
/// (`<rel>/<sub path>`, path). A missing `dir` is an error unless `optional`.
fn walk(
    dir: &Path,
    rel: &str,
    optional: bool,
    out: &mut Vec<(String, PathBuf)>,
) -> std::io::Result<()> {
    let mut stats = Vec::new();
    walk_stat(dir, rel, optional, &mut stats)?;
    out.extend(stats.into_iter().map(|(name, path, _)| (name, path)));
    Ok(())
}

/// A file found by [`walk_stat`]: (`<rel>/<sub path>`, path, stamp; `None` for a dangling
/// symlink).
type Stated = (String, PathBuf, Option<Stamp>);

/// [`walk`], keeping each file's stamp (from its dir's listing where the system gives it there,
/// else one stat per file). A directory that contains itself
/// (a symlink to an ancestor) is an error: its content cannot be listed whole, and an identity
/// must not silently leave content out. Finder's `.DS_Store` files are left out:
/// macOS writes them into a dir when it is browsed, rustc never reads them, and an identity
/// that counted them would split identical installs (a peer's synced toolchain "still lacked").
fn walk_stat(dir: &Path, rel: &str, optional: bool, out: &mut Vec<Stated>) -> std::io::Result<()> {
    /// `ancestors`: (dev, ino) of `dir` and the dirs above it in this walk.
    fn go(
        dir: &Path,
        rel: &str,
        ancestors: &mut Vec<(u64, u64)>,
        out: &mut Vec<Stated>,
    ) -> std::io::Result<()> {
        for e in crate::sys::fs::list(dir)? {
            if e.name == ".DS_Store" {
                continue;
            }
            let path = dir.join(&e.name);
            let name = format!("{rel}/{}", e.name.to_string_lossy());
            if e.stamp.is_some() {
                out.push((name, path, e.stamp));
                continue;
            }
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => {
                    let id = dir_id(&path, &m)?;
                    if ancestors.contains(&id) {
                        return Err(std::io::Error::other(format!(
                            "{}: directory loop",
                            path.display()
                        )));
                    }
                    ancestors.push(id);
                    go(&path, &name, ancestors, out)?;
                    ancestors.pop();
                }
                Ok(m) => {
                    let stamp = Stamp::of(&m, &crate::sys::fs::stat_of(&path, &m)?);
                    out.push((name, path, Some(stamp)));
                }
                // Dangling symlink: listed, hashed as missing.
                Err(e) if not_found(&e) && path.symlink_metadata().is_ok() => {
                    out.push((name, path, None))
                }
                Err(e) if not_found(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    /// The identity of dir `d` (metadata `m`): (dev, ino).
    fn dir_id(d: &Path, m: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
        crate::sys::fs::stat_of(d, m).map(|st| st.id())
    }
    let walked = std::fs::metadata(dir)
        .and_then(|m| dir_id(dir, &m))
        .and_then(|id| go(dir, rel, &mut vec![id], out));
    match walked {
        Err(e) if optional && not_found(&e) => Ok(()),
        r => r,
    }
}

/// Components whose files rustc never runs: `llvm-tools`' binaries (`llvm-ar`, `llc`,
/// `opt`, ...) and the libraries beside them, for the user's own use.
const UNREAD_COMPONENTS: &[&str] = &["llvm-tools"];

/// The files rustup installed in `sysroot` for the [`UNREAD_COMPONENTS`], by their path in it
/// (`lib/rustlib/<host>/bin/llvm-ar`), from rustup's record of each component's files
/// (`lib/rustlib/manifest-<component>[-<host>]`). Left out of the toolchain's identity: two
/// installs of one release that differ only by them compile alike. One of them that a tool
/// rustc runs loads (a dylib in [`dylib_closure`]) is counted all the same.
pub(crate) fn unread_component_files(
    sysroot: &Path,
) -> std::io::Result<std::collections::HashSet<String>> {
    let mut out = std::collections::HashSet::new();
    let rd = match std::fs::read_dir(sysroot.join("lib/rustlib")) {
        Ok(rd) => rd,
        Err(e) if not_found(&e) => return Ok(out),
        Err(e) => return Err(e),
    };
    for e in rd {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(component) = name.strip_prefix("manifest-") else {
            continue;
        };
        if !UNREAD_COMPONENTS
            .iter()
            .any(|c| component == *c || component.starts_with(&format!("{c}-")))
        {
            continue;
        }
        let text = match std::fs::read_to_string(e.path()) {
            Ok(t) => t,
            Err(e) if not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        out.extend(
            text.lines()
                .filter_map(|l| l.strip_prefix("file:"))
                .map(|f| f.trim_end_matches('\r').to_string()),
        );
    }
    Ok(out)
}

/// The library `sysroot`'s rustc is (its place in the sysroot, its path):
/// `lib/librustc_driver-*`, and on Windows (`windows`) `bin/rustc_driver-*.dll`.
pub(crate) fn drivers(sysroot: &Path, windows: bool) -> std::io::Result<Vec<(String, PathBuf)>> {
    let (dir, prefix) = if windows {
        ("bin", "rustc_driver-")
    } else {
        ("lib", "librustc_driver-")
    };
    let rd = match std::fs::read_dir(sysroot.join(dir)) {
        Ok(rd) => rd,
        Err(e) if not_found(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for e in rd {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(prefix) && (!windows || name.ends_with(".dll")) {
            out.push((format!("{dir}/{name}"), e.path()));
        }
    }
    Ok(out)
}

/// The toolchain files of `sysroot` for resolved `tools` (`[rustc]` or `[clippy-driver,
/// rustc]`): `bin/rustc`, other tools as `bin/<name>`, the compiler's library ([`drivers`]),
/// `lib/rustlib/<host>/{lib,bin}/**` less the [`unread_component_files`], and the
/// non-system shared libraries all of them load
/// ([`dylib_closure`]): those inside the sysroot under their path there, the others as
/// `deps/<name>`. Tools are taken from `<sysroot>/bin` when there (a rustup proxy is not the
/// toolchain's rustc).
fn toolchain_files(sysroot: &Path, host: &str, tools: &[PathBuf]) -> std::io::Result<Files> {
    let mut entries = Vec::new();
    let n = tools.len();
    for (i, t) in tools.iter().enumerate() {
        let name = if i + 1 == n {
            "rustc".to_string()
        } else {
            t.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| format!("tool{i}"))
        };
        let in_sysroot = exe_path(&sysroot.join("bin").join(&name));
        let src = if in_sysroot.is_file() {
            in_sysroot
        } else {
            t.clone()
        };
        entries.push((format!("bin/{name}"), src));
    }
    entries.extend(drivers(sysroot, cfg!(windows))?);
    let rustlib = sysroot.join("lib/rustlib").join(host);
    let rel = format!("lib/rustlib/{host}");
    let unread = unread_component_files(sysroot)?;
    let first_lib = entries.len();
    let mut walked = Vec::new();
    walk(
        &rustlib.join("lib"),
        &format!("{rel}/lib"),
        false,
        &mut walked,
    )?;
    entries.extend(walked.drain(..).filter(|(n, _)| !unread.contains(n)));
    let mut link = Vec::new();
    walk(
        &rustlib.join("bin"),
        &format!("{rel}/bin"),
        true,
        &mut walked,
    )?;
    link.extend(walked.into_iter().filter(|(n, _)| !unread.contains(n)));

    // Machine code that runs: the tools, the driver and std dylibs; for a link, the linker
    // pieces.
    let runs = |list: &[(String, PathBuf)], all_before: usize| -> Vec<PathBuf> {
        list.iter()
            .enumerate()
            .filter(|(i, (name, _))| {
                *i < all_before || name.ends_with(".dylib") || name.ends_with(".so")
            })
            .map(|(_, (_, p))| p.clone())
            .filter(|p| p.is_file())
            .collect()
    };
    let bins = runs(&entries, first_lib);
    let link_bins = runs(&link, link.len());
    let canon_sysroot = std::fs::canonicalize(sysroot).unwrap_or_else(|_| sysroot.to_path_buf());
    let mut deps = add_deps(&mut entries, dylib_closure(&bins)?, &canon_sysroot);
    deps.extend(add_deps(
        &mut link,
        dylib_closure(&link_bins)?,
        &canon_sysroot,
    ));
    deps.sort();
    deps.dedup();
    entries.sort();
    link.sort();
    Ok(Files {
        entries,
        link,
        deps,
    })
}

/// Adds the dylibs of `closure` to `entries` (those inside `canon_sysroot` under their path
/// there, the others as `deps/<leaf>`; each file once) and returns the paths the loader
/// resolves. A file reached by several install names is named by the smallest leaf, whatever
/// order the closure found them in.
fn add_deps(
    entries: &mut Vec<(String, PathBuf)>,
    mut closure: Vec<Dep>,
    canon_sysroot: &Path,
) -> Vec<PathBuf> {
    closure.sort_by(|a, b| a.leaf.cmp(&b.leaf));
    let mut deps = Vec::new();
    let mut hashed = std::collections::HashSet::new();
    for d in closure {
        if let Ok(rel) = d.canon.strip_prefix(canon_sysroot) {
            // Inside the sysroot (rustup's LLVM in `lib/`, a distro's under `/usr`): named by
            // its place there, unless listed already (the driver, std).
            let name = rel.to_string_lossy().into_owned();
            if entries.iter().any(|(n, _)| *n == name) {
                continue;
            }
            if hashed.insert(d.canon.clone()) {
                entries.push((name, d.canon));
            }
        } else if hashed.insert(d.canon.clone()) {
            entries.push((format!("deps/{}", d.leaf), d.canon));
        }
        if !deps.contains(&d.path) {
            deps.push(d.path);
        }
    }
    deps
}

/// A non-system dylib some binary loads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dep {
    /// Last component of the install name: the dylib's name in the fingerprint, which so does
    /// not depend on where it is installed.
    leaf: String,
    /// The path the loader resolves (symlinks kept).
    path: PathBuf,
    /// `path` canonicalized.
    canon: PathBuf,
}

/// Load commands of a Mach-O file, read with `object`: (dylibs loaded, weak, lazy,
/// upward and re-exported ones included; rpaths). For a universal binary, the slice dyld loads
/// on this machine (else the first). A file that is not Mach-O loads nothing.
#[cfg(target_os = "macos")]
pub(crate) fn load_commands(file: &Path) -> std::io::Result<(Vec<String>, Vec<String>)> {
    use object::macho::{FatArch32, FatArch64, MachHeader32, MachHeader64};
    use object::read::macho::{FatArch, LoadCommandVariant, MachHeader, MachOFatFile};
    use object::{Architecture, Endianness, FileKind, ReadCache};

    fn commands<M: MachHeader>(
        data: &ReadCache<std::fs::File>,
        offset: u64,
    ) -> object::Result<(Vec<String>, Vec<String>)> {
        let header = M::parse(data, offset)?;
        let endian = header.endian()?;
        let mut cmds = header.load_commands(endian, data, offset)?;
        let (mut loads, mut rpaths) = (Vec::new(), Vec::new());
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        while let Some(cmd) = cmds.next()? {
            match cmd.variant()? {
                LoadCommandVariant::Dylib(d) => loads.push(text(cmd.string(endian, d.dylib.name)?)),
                LoadCommandVariant::Rpath(r) => rpaths.push(text(cmd.string(endian, r.path)?)),
                _ => {}
            }
        }
        Ok((loads, rpaths))
    }

    fn slice<F: FatArch>(data: &ReadCache<std::fs::File>) -> object::Result<Option<u64>> {
        let fat = MachOFatFile::<F>::parse(data)?;
        let host = if cfg!(target_arch = "aarch64") {
            Architecture::Aarch64
        } else {
            Architecture::X86_64
        };
        let arches = fat.arches();
        Ok(arches
            .iter()
            .find(|a| a.architecture() == host)
            .or(arches.first())
            .map(|a| a.offset().into()))
    }

    let data = ReadCache::new(std::fs::File::open(file)?);
    let parsed = match FileKind::parse(&data) {
        Ok(FileKind::MachO64) => commands::<MachHeader64<Endianness>>(&data, 0),
        Ok(FileKind::MachO32) => commands::<MachHeader32<Endianness>>(&data, 0),
        Ok(kind @ (FileKind::MachOFat32 | FileKind::MachOFat64)) => {
            let offset = if kind == FileKind::MachOFat32 {
                slice::<FatArch32>(&data)
            } else {
                slice::<FatArch64>(&data)
            };
            match offset {
                Ok(Some(off)) => match FileKind::parse_at(&data, off) {
                    Ok(FileKind::MachO64) => commands::<MachHeader64<Endianness>>(&data, off),
                    Ok(FileKind::MachO32) => commands::<MachHeader32<Endianness>>(&data, off),
                    _ => Ok((Vec::new(), Vec::new())),
                },
                Ok(None) => Ok((Vec::new(), Vec::new())),
                Err(e) => Err(e),
            }
        }
        _ => Ok((Vec::new(), Vec::new())),
    };
    parsed.map_err(|e| std::io::Error::other(format!("{}: {e}", file.display())))
}

#[cfg(target_os = "macos")]
fn is_system(p: &str) -> bool {
    p.starts_with("/usr/lib/") || p.starts_with("/System/")
}

/// The roots of a dylib closure in the order they are followed (3): executables
/// first, so a library they load (the driver) is reached with their run paths, as the loader
/// does, before it is a root of its own; then the libraries none of them reached (std). Each
/// group by path, so which loader reaches a library first does not depend on `read_dir` order.
fn closure_roots(bins: &[PathBuf]) -> Vec<&PathBuf> {
    let is_lib = |p: &Path| {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        name.ends_with(".dylib") || name.ends_with(".so") || name.contains(".so.")
    };
    let mut roots: Vec<&PathBuf> = bins.iter().collect();
    roots.sort_by_key(|p| (is_lib(p), *p));
    roots
}

/// The transitive closure of non-system dylibs `bins` load, found with [`load_commands`]:
/// anything outside `/usr/lib` and `/System`, with `@rpath`, `@loader_path` and
/// `@executable_path` resolved as dyld would (relative to each loader's canonical path). A dylib
/// that does not resolve is skipped. Elsewhere, the ELF version below.
#[cfg(target_os = "macos")]
fn dylib_closure(bins: &[PathBuf]) -> std::io::Result<Vec<Dep>> {
    dylib_closure_with(bins, load_commands)
}

/// [`dylib_closure`] with the load commands read by `load_commands`.
#[cfg(target_os = "macos")]
fn dylib_closure_with(
    bins: &[PathBuf],
    load_commands: impl Fn(&Path) -> std::io::Result<(Vec<String>, Vec<String>)>,
) -> std::io::Result<Vec<Dep>> {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    // (canonical file, executable dir, rpaths inherited from its loaders)
    let mut work: Vec<(PathBuf, PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut roots = closure_roots(bins).into_iter();
    let mut out: Vec<Dep> = Vec::new();
    loop {
        let (file, exe, inherited) = match work.pop() {
            Some(w) => w,
            None => {
                // The next root, unless an earlier one reached it.
                let Some(root) = roots.next() else { break };
                let canon = std::fs::canonicalize(root)?;
                if !seen.insert(canon.clone()) {
                    continue;
                }
                let exe = canon.parent().unwrap_or(Path::new("/")).to_path_buf();
                (canon, exe, Vec::new())
            }
        };
        let (loads, rpaths) = load_commands(&file)?;
        let loader = file.parent().unwrap_or(Path::new("/")).to_path_buf();
        let expand = |s: &str| -> Option<PathBuf> {
            if let Some(r) = s.strip_prefix("@loader_path") {
                Some(PathBuf::from(format!("{}{r}", loader.display())))
            } else if let Some(r) = s.strip_prefix("@executable_path") {
                Some(PathBuf::from(format!("{}{r}", exe.display())))
            } else if s.starts_with('/') {
                Some(PathBuf::from(s))
            } else {
                None
            }
        };
        let mut all_rpaths: Vec<PathBuf> = rpaths.iter().filter_map(|r| expand(r)).collect();
        all_rpaths.extend(inherited.iter().cloned());
        for name in loads {
            if is_system(&name) {
                continue;
            }
            let candidates: Vec<PathBuf> = match name.strip_prefix("@rpath/") {
                Some(rest) => all_rpaths.iter().map(|r| r.join(rest)).collect(),
                None => expand(&name).into_iter().collect(),
            };
            // One that does not resolve (weak, or a tool that cannot run) is not a dep.
            let Some(found) = candidates.into_iter().find(|c| c.is_file()) else {
                continue;
            };
            if is_system(&found.to_string_lossy()) {
                continue;
            }
            let canon = std::fs::canonicalize(&found)?;
            let leaf = Path::new(&name)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dep = Dep {
                leaf,
                path: found,
                canon: canon.clone(),
            };
            if !out.contains(&dep) {
                out.push(dep);
            }
            if seen.insert(canon.clone()) {
                work.push((canon, exe.clone(), all_rpaths.clone()));
            }
        }
    }
    Ok(out)
}

/// The shared libraries `bins` load on Linux (and other ELF systems), from their
/// `DT_NEEDED` entries ([`elf_dynamic`]), found as `ld.so` does: in the loader's `DT_RUNPATH`,
/// else the `DT_RPATH` of it and its loaders, then the system's library dirs ([`lib_dirs`]);
/// `$ORIGIN` is the loader's canonical dir. Left out: the C and C++ runtime
/// ([`is_c_runtime`]), which every program loads, and names that don't resolve. A library
/// found in a system library dir is listed (a distro's `libLLVM`) but not followed: what it
/// loads in turn does not decide codegen, and changes with every distro update.
#[cfg(not(target_os = "macos"))]
fn dylib_closure(bins: &[PathBuf]) -> std::io::Result<Vec<Dep>> {
    elf_closure_with(bins, elf_dynamic, &lib_dirs())
}

/// What [`elf_dynamic`] reads from an ELF file's dynamic section.
#[cfg(any(test, not(target_os = "macos")))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ElfDynamic {
    /// `DT_NEEDED`, in order.
    needed: Vec<String>,
    /// `DT_RPATH` dirs.
    rpath: Vec<String>,
    /// `DT_RUNPATH` dirs.
    runpath: Vec<String>,
}

/// The dynamic section of ELF file `file`, read with `object`. A file that is not ELF (or has
/// no dynamic section) loads nothing.
#[cfg(not(target_os = "macos"))]
fn elf_dynamic(file: &Path) -> std::io::Result<ElfDynamic> {
    use object::elf::{DT_NEEDED, DT_NULL, DT_RPATH, DT_RUNPATH, FileHeader32, FileHeader64};
    use object::read::elf::{Dyn, FileHeader};
    use object::{Endianness, FileKind, ReadCache};

    fn read<H: FileHeader<Endian = Endianness>>(
        data: &ReadCache<std::fs::File>,
    ) -> object::Result<ElfDynamic> {
        let header = H::parse(data)?;
        let endian = header.endian()?;
        let sections = header.sections(endian, data)?;
        let mut out = ElfDynamic::default();
        let Some((dyns, link)) = sections.dynamic(endian, data)? else {
            return Ok(out);
        };
        let strings = sections.strings(endian, data, link)?;
        for d in dyns {
            // A string that can't be read is left out (it names nothing to hash).
            let text = || {
                let at = d.val32(endian)?;
                let b = strings.get(at).ok()?;
                Some(String::from_utf8_lossy(b).into_owned())
            };
            let dirs = |t: String| -> Vec<String> {
                t.split(':')
                    .filter(|d| !d.is_empty())
                    .map(str::to_string)
                    .collect()
            };
            match d.tag32(endian) {
                Some(DT_NULL) => break,
                Some(DT_NEEDED) => out.needed.extend(text()),
                Some(DT_RPATH) => out.rpath.extend(text().map(dirs).unwrap_or_default()),
                Some(DT_RUNPATH) => out.runpath.extend(text().map(dirs).unwrap_or_default()),
                _ => {}
            }
        }
        Ok(out)
    }

    let data = ReadCache::new(std::fs::File::open(file)?);
    let parsed = match FileKind::parse(&data) {
        Ok(FileKind::Elf64) => read::<FileHeader64<Endianness>>(&data),
        Ok(FileKind::Elf32) => read::<FileHeader32<Endianness>>(&data),
        _ => Ok(ElfDynamic::default()),
    };
    parsed.map_err(|e| std::io::Error::other(format!("{}: {e}", file.display())))
}

/// The C and C++ runtime libraries, by `DT_NEEDED` name: on any Linux system libraries, never
/// part of a toolchain's identity (as `/usr/lib` on macOS).
#[cfg(any(test, not(target_os = "macos")))]
fn is_c_runtime(name: &str) -> bool {
    const RUNTIME: [&str; 15] = [
        "libc.so",
        "libm.so",
        "libdl.so",
        "libpthread.so",
        "librt.so",
        "libutil.so",
        "libresolv.so",
        "libmvec.so",
        "libgcc_s.so",
        "libstdc++.so",
        "libatomic.so",
        "ld-linux",
        "ld64.so",
        "ld-musl",
        "libc.musl",
    ];
    RUNTIME.iter().any(|r| name.starts_with(r))
}

/// The system's library dirs, as `ld.so` searches them after a binary's own paths: those
/// `/etc/ld.so.conf.d/*.conf` lists, then the multiarch and default dirs.
#[cfg(not(target_os = "macos"))]
fn lib_dirs() -> Vec<PathBuf> {
    let mut confs: Vec<PathBuf> = std::fs::read_dir("/etc/ld.so.conf.d")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "conf"))
        .collect();
    confs.sort();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for conf in confs {
        let text = std::fs::read_to_string(&conf).unwrap_or_default();
        dirs.extend(
            text.lines()
                .map(|l| l.split('#').next().unwrap_or("").trim())
                .filter(|l| l.starts_with('/'))
                .map(PathBuf::from),
        );
    }
    let multiarch = format!("{}-linux-gnu", std::env::consts::ARCH);
    for d in [
        format!("/lib/{multiarch}"),
        format!("/usr/lib/{multiarch}"),
        "/lib64".to_string(),
        "/usr/lib64".to_string(),
        "/lib".to_string(),
        "/usr/lib".to_string(),
    ] {
        let d = PathBuf::from(d);
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// [`dylib_closure`] on ELF, with dynamic sections read by `read` and `lib_dirs` as the
/// system's library dirs.
#[cfg(any(test, not(target_os = "macos")))]
fn elf_closure_with(
    bins: &[PathBuf],
    read: impl Fn(&Path) -> std::io::Result<ElfDynamic>,
    lib_dirs: &[PathBuf],
) -> std::io::Result<Vec<Dep>> {
    use std::collections::HashSet;
    let in_lib_dirs = |p: &Path| p.parent().is_some_and(|d| lib_dirs.iter().any(|l| l == d));
    let mut seen = HashSet::new();
    // (canonical file, DT_RPATH dirs inherited from its loaders)
    let mut work: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    let mut roots = closure_roots(bins).into_iter();
    let mut out: Vec<Dep> = Vec::new();
    loop {
        let (file, inherited) = match work.pop() {
            Some(w) => w,
            None => {
                // The next root, unless an earlier one reached it.
                let Some(root) = roots.next() else { break };
                let canon = std::fs::canonicalize(root)?;
                if !seen.insert(canon.clone()) {
                    continue;
                }
                (canon, Vec::new())
            }
        };
        let dynamic = read(&file)?;
        let origin = file.parent().unwrap_or(Path::new("/")).to_path_buf();
        let expand = |d: &String| -> Option<PathBuf> {
            let o = origin.to_string_lossy();
            let d = d.replace("${ORIGIN}", &o).replace("$ORIGIN", &o);
            // `$LIB`, `$PLATFORM`: not expanded, not searched.
            (d.starts_with('/') && !d.contains('$')).then(|| PathBuf::from(d))
        };
        let mut rpath: Vec<PathBuf> = dynamic.rpath.iter().filter_map(expand).collect();
        rpath.extend(inherited.iter().cloned());
        let runpath: Vec<PathBuf> = dynamic.runpath.iter().filter_map(expand).collect();
        // ld.so: DT_RPATH (the loader's and its loaders') only without a DT_RUNPATH.
        let own: &[PathBuf] = if runpath.is_empty() { &rpath } else { &runpath };
        for name in &dynamic.needed {
            if is_c_runtime(name) {
                continue;
            }
            let found = if name.contains('/') {
                Some(origin.join(name)).filter(|p| p.is_file())
            } else {
                own.iter()
                    .chain(lib_dirs)
                    .map(|d| d.join(name))
                    .find(|p| p.is_file())
            };
            let Some(found) = found else {
                continue;
            };
            let canon = std::fs::canonicalize(&found)?;
            let dep = Dep {
                leaf: name.rsplit('/').next().unwrap_or(name).to_string(),
                path: found.clone(),
                canon: canon.clone(),
            };
            if !out.contains(&dep) {
                out.push(dep);
            }
            if !in_lib_dirs(&found) && seen.insert(canon.clone()) {
                work.push((canon, rpath.clone()));
            }
        }
    }
    Ok(out)
}

/// The toolchain fingerprint: BLAKE3 over each tool's `-vV`, the sorted (relative path,
/// content digest) list of the files a compile runs or reads (the tools, the driver and the
/// libraries they load, the host's std: [`Files::entries`]) and `src` ([`src_identity`]).
/// Content-based and free of the sysroot path, so equal installs key alike at any path and on
/// any machine. The linker pieces are left out ([`link_tools_of`]). A file that vanished (or a
/// dangling symlink) hashes as missing.
fn fingerprint_of(
    vvs: &[String],
    files: &Files,
    src: &Digest,
    hc: &HashCache,
) -> std::io::Result<Digest> {
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.toolchain.v2");
    feed(&mut h, src);
    feed(&mut h, &(vvs.len() as u64).to_le_bytes());
    for vv in vvs {
        feed(&mut h, vv.as_bytes());
    }
    hash_named(&mut h, &files.entries, hc)?;
    Ok(*h.finalize().as_bytes())
}

/// The digest of a toolchain's linker pieces ([`Files::link`]: `lib/rustlib/<host>/bin`, such
/// as `rust-lld` and the `rust-objcopy` rustc strips with, and the libraries they load), which
/// only a compile that links runs: keyed for those alone, beside the fingerprint.
fn link_tools_of(files: &Files, hc: &HashCache) -> std::io::Result<Digest> {
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.link-tools.v1");
    hash_named(&mut h, &files.link, hc)?;
    Ok(*h.finalize().as_bytes())
}

/// Feeds `h` the count of `files` and each one's name and content digest, sorted by name, then
/// content: two dylibs with one leaf name (`deps/<leaf>`) hash in the same order on every
/// machine, whatever their local paths.
fn hash_named(
    h: &mut blake3::Hasher,
    files: &[(String, PathBuf)],
    hc: &HashCache,
) -> std::io::Result<()> {
    feed(h, &(files.len() as u64).to_le_bytes());
    let mut hashed = Vec::with_capacity(files.len());
    for (name, path) in files {
        match hc.hash_file(path) {
            Ok(d) => hashed.push((name, Some(d))),
            Err(e) if not_found(&e) => hashed.push((name, None)),
            Err(e) => return Err(e),
        }
    }
    hashed.sort();
    for (name, digest) in hashed {
        feed(h, name.as_bytes());
        match digest {
            Some(d) => {
                h.update(&[1]);
                h.update(&d);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    Ok(())
}

/// What a toolchain's source trees add to its identity: nothing ([`SRC_REMAPPED`]) for a rustc
/// with a commit hash, whose trees the wrapper always remaps to `/rustc/<hash>` and
/// `/rustc-dev/<hash>`: then rustc writes the same code, debuginfo and diagnostics with or
/// without them (the crate hash may differ: [`crate::key::Srcs`]). Without a hash nothing remaps them, so their contents
/// ([`src_digest`]) count: `digest` reads them, thousands of files, only then.
fn src_identity(
    commit: &str,
    digest: impl FnOnce() -> std::io::Result<Digest>,
) -> std::io::Result<Digest> {
    if is_commit_hash(commit) {
        Ok(SRC_REMAPPED)
    } else {
        digest()
    }
}

/// [`src_identity`] of a toolchain whose source trees the wrapper remaps.
const SRC_REMAPPED: Digest = [0xa5; 32];

/// The identity of a toolchain's tools apart from the host they run on: BLAKE3 over each tool's
/// `-vV` less its `host:` line (release, commit, LLVM version and the tool's name stay) and
/// `src` ([`src_identity`]). Two rustup installs of one release on machines of other hosts have the
/// same one; their std for a target is compared on its own ([`target_identity`]).
fn cross_base_of(vvs: &[String], src: &Digest) -> Digest {
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.cross-base.v1");
    feed(&mut h, src);
    feed(&mut h, &(vvs.len() as u64).to_le_bytes());
    for vv in vvs {
        let rest: Vec<&str> = vv.lines().filter(|l| !l.starts_with("host:")).collect();
        feed(&mut h, rest.join("\n").as_bytes());
    }
    *h.finalize().as_bytes()
}

/// What a machine of any host must have to compile for `target` as `tc` does here: the same
/// tools ([`Toolchain::cross_base`]) and the same std for `target` (every file under
/// `lib/rustlib/<target>/lib` but the [`unread_component_files`], by content:
/// [`crate::key::std_digest`]). `None` if `tc` has no std for `target`.
pub fn target_identity(
    tc: &Toolchain,
    target: &str,
    hc: &HashCache,
) -> std::io::Result<Option<Digest>> {
    let dir = tc.sysroot.join("lib/rustlib").join(target).join("lib");
    let prefix = format!("lib/rustlib/{target}/lib/");
    let unread: std::collections::HashSet<PathBuf> = unread_component_files(&tc.sysroot)?
        .iter()
        .filter_map(|f| f.strip_prefix(&prefix))
        .map(PathBuf::from)
        .collect();
    let Some(std) = crate::key::std_digest(&dir, &unread, hc)? else {
        return Ok(None);
    };
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.target.v1");
    feed(&mut h, &tc.cross_base);
    feed(&mut h, target.as_bytes());
    feed(&mut h, &std);
    Ok(Some(*h.finalize().as_bytes()))
}

/// The Rust source trees of a sysroot ([`crate::key::SYSROOT_SRCS`]: rust-src and rustc-dev's
/// sources). rustc renders a std (or `rustc_private`) snippet only from a file whose contents
/// match the hash recorded in the compiled library, so an edited, partial or missing tree
/// changes diagnostics.
struct SrcTrees {
    /// Per tree, its files as (path inside the tree, path), sorted; `None` if it is absent.
    trees: Vec<Option<Vec<(String, PathBuf)>>>,
    /// (path, size, mtime) of every file: when it is unchanged, so is [`src_digest`].
    listing: Vec<u8>,
}

// Source tree walks made on this thread (`SrcTrees::of`), for tests.
#[cfg(test)]
thread_local! {
    static SRC_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SrcTrees {
    fn of(sysroot: &Path) -> std::io::Result<SrcTrees> {
        #[cfg(test)]
        SRC_WALKS.with(|w| w.set(w.get() + 1));
        let mut trees = Vec::new();
        let mut listing = Vec::new();
        for src in &crate::key::SYSROOT_SRCS {
            let dir = sysroot.join(src.dir);
            if !dir.is_dir() {
                listing.push(0);
                trees.push(None);
                continue;
            }
            let mut files = Vec::new();
            walk_stat(&dir, "", true, &mut files)?;
            files.sort_by(|a, b| a.0.cmp(&b.0));
            listing.push(1);
            listing.extend_from_slice(&(files.len() as u64).to_le_bytes());
            for (name, _, stamp) in &files {
                push_stat(&mut listing, name.as_bytes(), *stamp);
            }
            trees.push(Some(
                files
                    .into_iter()
                    .map(|(name, path, _)| (name, path))
                    .collect(),
            ));
        }
        Ok(SrcTrees { trees, listing })
    }
}

/// BLAKE3 over each source tree's sorted (path inside the tree, content digest) list; an absent
/// tree digests as a fixed "absent" value. Free of the sysroot path and of file times, so
/// pristine identical installs digest alike on any machine.
fn src_digest(trees: &SrcTrees, hc: &HashCache) -> std::io::Result<Digest> {
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.src-trees.v1");
    for (src, tree) in crate::key::SYSROOT_SRCS.iter().zip(&trees.trees) {
        feed(&mut h, src.dir.as_bytes());
        let Some(files) = tree else {
            feed(&mut h, b"absent");
            continue;
        };
        feed(&mut h, b"present");
        feed(&mut h, &(files.len() as u64).to_le_bytes());
        for (name, path) in files {
            feed(&mut h, name.as_bytes());
            match hc.hash_file(path) {
                Ok(d) => {
                    h.update(&[1]);
                    h.update(&d);
                }
                Err(e) if not_found(&e) => {
                    h.update(&[0]);
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(*h.finalize().as_bytes())
}

/// `name`, and the size, mtime, ctime and file number of the file `stamp` is of: a file
/// rewritten with its size and mtime put back still has a newer ctime.
fn push_stat(out: &mut Vec<u8>, name: &[u8], stamp: Option<Stamp>) {
    out.extend_from_slice(&(name.len() as u64).to_le_bytes());
    out.extend_from_slice(name);
    match stamp {
        Some(s) => {
            out.push(1);
            out.extend_from_slice(&s.size.to_le_bytes());
            out.extend_from_slice(&s.mtime_ns.to_le_bytes());
            out.extend_from_slice(&s.ctime_ns.to_le_bytes());
            out.extend_from_slice(&s.ino.to_le_bytes());
        }
        None => out.push(0),
    }
}

/// The start of [`snapshot`]: `<sysroot>/bin/rustc` ([`push_stat`]), if it is there.
fn rustc_stamp(sysroot: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    let rustc = exe_path(&sysroot.join("bin/rustc"));
    push_stat(&mut out, b"rustc", Stamp::of_path(&rustc).ok());
    out
}

/// Bytes describing a toolchain on disk, cheap to recompute: [`push_stat`] of
/// `<sysroot>/bin/rustc`, every file of the std lib dir, each of [`drivers`],
/// every file under `lib/rustlib/<host>/bin/**`, and each of `deps` (by its path and the file it
/// leads to, so a retargeted symlink is seen). Equal snapshots mean a memoized answer about the toolchain still holds (the daemon's [`ToolchainCache`] and the
/// wrapper's rustc-info memo both check it).
pub fn snapshot(sysroot: &Path, host: &str, deps: &[PathBuf]) -> std::io::Result<Vec<u8>> {
    let mut out = rustc_stamp(sysroot);
    let mut std = Vec::new();
    let lib = sysroot.join("lib/rustlib").join(host).join("lib");
    walk_stat(&lib, "", false, &mut std)?;
    std.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, _, stamp) in &std {
        push_stat(&mut out, name.as_bytes(), *stamp);
    }

    let mut more: Vec<Stated> = drivers(sysroot, cfg!(windows))?
        .into_iter()
        .map(|(name, path)| {
            let stamp = Stamp::of_path(&path).ok();
            (name, path, stamp)
        })
        .collect();
    walk_stat(
        &sysroot.join("lib/rustlib").join(host).join("bin"),
        "bin",
        true,
        &mut more,
    )?;
    more.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    out.push(b'|');
    for (name, _, stamp) in &more {
        push_stat(&mut out, name.as_bytes(), *stamp);
    }
    out.push(b'|');
    for d in deps {
        let found = std::fs::metadata(d)
            .and_then(|m| crate::sys::fs::stat_of(d, &m).map(|st| (Stamp::of(&m, &st), st.dev)))
            .ok();
        push_stat(
            &mut out,
            d.as_os_str().as_encoded_bytes(),
            found.map(|f| f.0),
        );
        // With the file number, the file itself.
        out.extend_from_slice(&found.map_or(0, |f| f.1).to_le_bytes());
    }
    Ok(out)
}

/// The [`MemoKey`] of `tools` (`[rustc]` or `[clippy-driver, rustc]`) run in `cwd` with `env`.
/// Canonical paths are only the identity: tools are run as given ([`probe_rustc`]), since a
/// rustup proxy dispatches on the name it was invoked by.
pub fn memo_key(tools: &[PathBuf], env: &[(String, String)], cwd: &Path) -> MemoKey {
    let mut ident = Vec::new();
    for t in tools {
        // Resolve bare names via the request PATH.
        let resolved = resolve(t, env, cwd);
        let canon = std::fs::canonicalize(&resolved).unwrap_or(resolved);
        let mtime = std::fs::metadata(&canon).and_then(|m| m.modified()).ok();
        ident.push((canon, mtime));
    }
    let rt = lookup(env, "RUSTUP_TOOLCHAIN").map(str::to_string);
    let (tfile, settings) = if rt.as_deref().is_none_or(str::is_empty) {
        (toolchain_file(cwd), rustup_settings(env))
    } else {
        (None, rustup_named(env, rt.as_deref().unwrap_or_default()))
    };
    (
        ident,
        rt,
        lookup(env, "RUSTUP_HOME").map(str::to_string),
        tfile,
        settings,
    )
}

/// The `RUSTUP_HOME` rustup uses with `env`.
fn rustup_home(env: &[(String, String)]) -> Option<PathBuf> {
    let set = |k: &str| lookup(env, k).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("RUSTUP_HOME").or_else(|| {
        let user = set("HOME").or_else(|| set("USERPROFILE"))?;
        Some(user.join(".rustup"))
    })
}

/// The digest of rustup's `settings.toml` for `env`, if there is one (`rustup default` and
/// `rustup override` write it), and of where each linked toolchain leads (`rustup toolchain
/// link`), as any of them may be the one chosen.
fn rustup_settings(env: &[(String, String)]) -> Option<Digest> {
    let home = rustup_home(env)?;
    let b = std::fs::read(home.join("settings.toml")).ok()?;
    let mut links: Vec<(std::ffi::OsString, PathBuf)> = std::fs::read_dir(home.join("toolchains"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name(), std::fs::read_link(e.path()).ok()?)))
        .collect();
    links.sort();
    let mut h = blake3::Hasher::new();
    feed(&mut h, &b);
    for (name, to) in &links {
        feed(&mut h, name.as_encoded_bytes());
        feed(&mut h, to.as_os_str().as_encoded_bytes());
    }
    Some(*h.finalize().as_bytes())
}

/// The digest of the dir rustup's toolchain `name` is or links to, if it has one of that name:
/// `rustup toolchain link` may give the name to another toolchain.
fn rustup_named(env: &[(String, String)], name: &str) -> Option<Digest> {
    let dir = rustup_home(env)?.join("toolchains").join(name);
    let dir = std::fs::canonicalize(dir).ok()?;
    Some(*blake3::hash(dir.as_os_str().as_encoded_bytes()).as_bytes())
}

/// A stable digest of a [`MemoKey`] (for memo files on disk).
pub fn memo_digest(key: &MemoKey) -> Digest {
    let ns = |t: &Option<SystemTime>| {
        t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(u128::MAX, |d| d.as_nanos())
    };
    let opt = |h: &mut blake3::Hasher, s: &Option<String>| match s {
        Some(s) => {
            feed(h, b"1");
            feed(h, s.as_bytes());
        }
        None => feed(h, b"0"),
    };
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.toolchain-memo.v1");
    let (ident, rt, home, tfile, settings) = key;
    feed(&mut h, &(ident.len() as u64).to_le_bytes());
    for (p, t) in ident {
        feed(&mut h, p.as_os_str().as_encoded_bytes());
        feed(&mut h, &ns(t).to_le_bytes());
    }
    opt(&mut h, rt);
    opt(&mut h, home);
    match tfile {
        Some((p, d)) => {
            feed(&mut h, p.as_os_str().as_encoded_bytes());
            feed(&mut h, d.as_ref().map_or(&[][..], |d| &d[..]));
        }
        None => feed(&mut h, b""),
    }
    feed(&mut h, settings.as_ref().map_or(&[][..], |d| &d[..]));
    *h.finalize().as_bytes()
}

/// What a rustc says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustcProbe {
    /// `rustc -vV` output.
    pub vv: String,
    /// `rustc --print sysroot`.
    pub sysroot: PathBuf,
}

/// Run `rustc -vV` and `rustc --print sysroot` (bare names resolved on `env`'s PATH, otherwise
/// as given: never canonicalized) in `cwd` with exactly `env`.
pub fn probe_rustc(
    rustc: &Path,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<RustcProbe> {
    Ok(RustcProbe {
        vv: rustc_vv(rustc, env, cwd)?,
        sysroot: rustc_sysroot(rustc, env, cwd)?,
    })
}

/// `rustc -vV`, run as [`probe_rustc`] does.
pub fn rustc_vv(rustc: &Path, env: &[(String, String)], cwd: &Path) -> std::io::Result<String> {
    run(&resolve(rustc, env, cwd), &["-vV"], env, cwd)
}

/// `rustc --print sysroot`, run as [`probe_rustc`] does.
pub fn rustc_sysroot(
    rustc: &Path,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<PathBuf> {
    let out = run(&resolve(rustc, env, cwd), &["--print", "sysroot"], env, cwd)?;
    Ok(PathBuf::from(out.trim()))
}

/// What `rustc --print cfg` says about a target: the parts that decide output file names and
/// linker arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TargetCfg {
    /// `target_os` (`macos`, `linux`, `none`, ...).
    pub os: String,
    /// The first `target_family` (`unix`, `windows`, `wasm`), empty if none.
    pub family: String,
    /// `target_env` (`gnu`, `musl`, `msvc`, empty).
    pub env: String,
    /// The names rustc gives the target's links ([`target_cfg`] asks; `None` when not asked or
    /// not understood): what `target_os` doesn't tell, such as an AVR bin's `.elf`.
    #[serde(default)]
    pub names: Option<OutputNames>,
}

/// How a target names what a link writes, as `rustc --print file-names` shows it per crate
/// type: its `exe_suffix` after a bin's name, its `dll_prefix`/`dll_suffix` around a dylib's,
/// cdylib's or proc macro's, its `staticlib_prefix`/`staticlib_suffix` around a static
/// library's. `None`: rustc named nothing for that crate type (the target drops it, which can
/// also depend on flags such as `crt-static`), so the OS's default applies.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputNames {
    pub exe: Option<String>,
    pub dll: Option<(String, String)>,
    pub staticlib: Option<(String, String)>,
}

/// The crate name [`print_names`] asks about.
const PROBE_CRATE: &str = "mmrc_probe";

/// The (prefix, suffix) around [`PROBE_CRATE`] in `rustc --print file-names` output for one
/// crate type: `None` for no line (the crate type is dropped), an error for anything else.
fn names_from(out: &str) -> Result<Option<(&str, &str)>, ()> {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(line) = lines.next() else {
        return Ok(None);
    };
    if lines.next().is_some() {
        return Err(());
    }
    line.split_once(PROBE_CRATE).map(Some).ok_or(())
}

/// [`OutputNames`] of `target` (a name, or an absolute `.json` spec path) from `rustc`, run
/// as [`ask_target`] runs it, once per crate type (`bin`, `cdylib`, `staticlib`; the crate is
/// read from an empty stdin and never compiled). `None` if rustc fails or says something not
/// understood.
fn print_names(
    rustc: &Path,
    target: &str,
    unstable: bool,
    env: &[(String, String)],
    cwd: &Path,
) -> Option<OutputNames> {
    let probe = |ty: &str| -> Option<Option<(String, String)>> {
        let mut args = vec![
            "--print",
            "file-names",
            "--crate-name",
            PROBE_CRATE,
            "--crate-type",
            ty,
        ];
        if unstable {
            args.push("-Zunstable-options");
        }
        args.extend(["--target", target, "-"]);
        let out = Command::new(rustc)
            .args(&args)
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8(out.stdout).ok()?;
        let names = names_from(&text).ok()?;
        Some(names.map(|(pre, suf)| (pre.to_string(), suf.to_string())))
    };
    let exe = match probe("bin")? {
        Some((pre, suf)) if pre.is_empty() => Some(suf),
        Some(_) => return None,
        None => None,
    };
    Some(OutputNames {
        exe,
        dll: probe("cdylib")?,
        staticlib: probe("staticlib")?,
    })
}

impl TargetCfg {
    /// From `rustc --print cfg` output; `None` without a `target_os`.
    pub fn parse(text: &str) -> Option<TargetCfg> {
        let mut os = None;
        let mut cfg = TargetCfg::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let v = v.trim().trim_matches('"').to_string();
            match k.trim() {
                "target_os" => os = Some(v),
                "target_family" if cfg.family.is_empty() => cfg.family = v,
                "target_env" => cfg.env = v,
                _ => {}
            }
        }
        cfg.os = os?;
        Some(cfg)
    }

    /// An Apple OS: dylibs are `.dylib` and carry an install name.
    pub fn is_apple(&self) -> bool {
        matches!(
            self.os.as_str(),
            "macos" | "ios" | "tvos" | "watchos" | "visionos"
        )
    }
}

/// `rustc --print cfg` for `target` (`None`: the host), run as [`probe_rustc`] runs rustc. A
/// target spec file (`.json`) needs `-Zunstable-options`, as the compile itself does.
pub fn print_cfg(
    rustc: &Path,
    target: Option<&str>,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<TargetCfg> {
    let unstable = target.is_some_and(|t| t.ends_with(".json"));
    print_cfg_as(rustc, target, unstable, env, cwd)
}

/// [`print_cfg`], with `-Zunstable-options` when `unstable`.
fn print_cfg_as(
    rustc: &Path,
    target: Option<&str>,
    unstable: bool,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<TargetCfg> {
    let mut args = vec!["--print", "cfg"];
    if unstable {
        args.push("-Zunstable-options");
    }
    if let Some(t) = target {
        args.extend(["--target", t]);
    }
    let out = run(&resolve(rustc, env, cwd), &args, env, cwd)?;
    TargetCfg::parse(&out)
        .ok_or_else(|| std::io::Error::other(format!("rustc --print cfg has no target_os: {out}")))
}

/// The target spec files rustc reads for the target name `t` from `RUST_TARGET_PATH` in `env`:
/// `<dir>/<t>.json` for each of its dirs, a relative one against `cwd`; unset (or empty) it
/// searches `cwd` itself, as rustc's `Target::search` does. Only existing files. A built-in
/// target name never reads them (rustc looks for a file only for a name it does not know).
pub fn target_path_specs(t: &str, env: &[(String, String)], cwd: &Path) -> Vec<PathBuf> {
    std::env::split_paths(lookup(env, "RUST_TARGET_PATH").unwrap_or(""))
        .map(|d| cwd.join(d).join(format!("{t}.json")))
        .filter(|p| p.is_file())
        .collect()
}

/// [`TargetCfg`] of `target` from `rustc`, with the link names [`print_names`] gets. With
/// `unstable`, `-Zunstable-options`, which rustc requires to read a target spec file, and
/// `RUSTC_BOOTSTRAP=1`, without which a stable rustc refuses that flag: these probes only read
/// the spec, and the compile itself still runs with its own flags and env.
fn ask_target(
    rustc: &Path,
    target: &str,
    unstable: bool,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<TargetCfg> {
    let mut env = env.to_vec();
    if unstable {
        env.push(("RUSTC_BOOTSTRAP".into(), "1".into()));
    }
    let mut cfg = print_cfg_as(rustc, Some(target), unstable, &env, cwd)?;
    cfg.names = print_names(rustc, target, unstable, &env, cwd);
    Ok(cfg)
}

impl ToolchainCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// [`TargetCfg`] of `target` for toolchain `tc`, as a compile with `env` in `cwd` sees it:
    /// its own `bin/rustc --print cfg --target <target>`, with the link names [`print_names`]
    /// gets from it.
    ///
    /// - A target spec file (`.json`, an absolute path) is asked about every time (its contents
    ///   may change), and so is a name a spec file may stand for: one on `RUST_TARGET_PATH`, or
    ///   in `cwd` without it ([`target_path_specs`]), or in the sysroot. Such a name is asked
    ///   as a built-in first (rustc's order), then as a spec.
    /// - Any other name is built in: asked once per toolchain fingerprint and name (concurrent
    ///   misses wait for one answer), with no env, in `/`, and memoized in this cache.
    pub fn target_cfg(
        &self,
        tc: &Toolchain,
        target: &str,
        env: &[(String, String)],
        cwd: &Path,
    ) -> std::io::Result<Arc<TargetCfg>> {
        /// Toolchains times targets in use stay far below this; past it the memo starts over.
        const CAP: usize = 256;
        let rustc = tc.sysroot.join("bin/rustc");
        let rtp: Vec<(String, String)> = lookup(env, "RUST_TARGET_PATH")
            .map(|v| vec![("RUST_TARGET_PATH".to_string(), v.to_string())])
            .unwrap_or_default();
        if target.ends_with(".json") {
            return ask_target(&rustc, target, true, &rtp, cwd).map(Arc::new);
        }
        let spec_file = !target_path_specs(target, env, cwd).is_empty()
            || (tc.sysroot.join("lib/rustlib").join(target))
                .join("target.json")
                .is_file();
        if spec_file {
            return ask_target(&rustc, target, false, &rtp, cwd)
                .or_else(|_| ask_target(&rustc, target, true, &rtp, cwd))
                .map(Arc::new);
        }
        let key = (tc.fingerprint, target.to_string());
        let memoized = || {
            (self.cfgs.lock().unwrap_or_else(|p| p.into_inner()))
                .get(&key)
                .cloned()
        };
        if let Some(c) = memoized() {
            return Ok(c);
        }
        let _asking = self.asking_cfg.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(c) = memoized() {
            return Ok(c);
        }
        let cfg = Arc::new(ask_target(&rustc, target, false, &[], Path::new("/"))?);
        let mut m = self.cfgs.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= CAP {
            m.clear();
        }
        m.insert(key, cfg.clone());
        Ok(cfg)
    }

    /// The memoized toolchain for `key`, if it is still current ([`Self::still_current`]).
    fn current(&self, key: &MemoKey) -> Option<Arc<Toolchain>> {
        let r = {
            let mut memo = self.memo.lock().unwrap_or_else(|p| p.into_inner());
            let m = memo.get_mut(key)?;
            m.used = Instant::now();
            m.r.clone()
        };
        self.still_current(&r).then(|| r.tc.clone())
    }

    /// Whether `r` still describes its toolchain on disk: an equal snapshot (no file is read)
    /// and the generation of the source trees it covers ([`Self::src_generation`]).
    fn still_current(&self, r: &Resolved) -> bool {
        snapshot(&r.tc.sysroot, &r.tc.host, &r.deps).is_ok_and(|now| now == r.snapshot)
            && self.sources_current(r)
    }

    /// Whether the source trees `r`'s fingerprint covers, if any, are as they were.
    fn sources_current(&self, r: &Resolved) -> bool {
        r.src_gen
            .is_none_or(|g| self.src_generation(&r.tc.sysroot) == Some(g))
    }

    /// The current generation of `sysroot`'s source trees, `None` if they are not known (never
    /// computed, or the last walk failed). The trees are walked again at most every
    /// [`SRC_RECHECK`] per sysroot: the first use after that claims the walk, others meanwhile
    /// trust the last generation; a changed listing gives a new generation (so every memo
    /// computed with the old one is stale) and drops the digest.
    fn src_generation(&self, sysroot: &Path) -> Option<u64> {
        {
            let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
            let s = src.get_mut(sysroot)?;
            if s.checked.is_some_and(|t| t.elapsed() < SRC_RECHECK) {
                return Some(s.generation);
            }
            s.checked = Some(Instant::now());
        }
        let walked = SrcTrees::of(sysroot);
        let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
        match walked {
            Ok(now) => {
                let s = src.get_mut(sysroot)?;
                if now.listing != s.listing {
                    s.listing = now.listing;
                    s.digest = None;
                    s.generation = self.next_generation();
                }
                Some(s.generation)
            }
            Err(_) => {
                src.remove(sysroot);
                None
            }
        }
    }

    fn next_generation(&self) -> u64 {
        self.src_generations.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Have the next use of every sysroot walk its source trees again (tests: no waiting out
    /// [`SRC_RECHECK`]).
    #[cfg(test)]
    fn recheck_sources(&self) {
        let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
        for s in src.values_mut() {
            s.checked = None;
        }
    }

    /// Have no use of a sysroot walk its source trees again for an hour (tests: an assertion
    /// that the memo stands does not depend on how fast the machine is).
    #[cfg(test)]
    fn hold_sources(&self) {
        let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
        for s in src.values_mut() {
            s.checked = Some(Instant::now() + Duration::from_secs(3600));
        }
    }

    /// The digest of the source trees of `sysroot`, as `trees` lists them, and the generation
    /// it belongs to: memoized on their listing, so the files are read again only when it
    /// changes (and then only those whose stat changed, through [`DIGESTS`]). The listing is
    /// recorded as just checked.
    fn src_digest(&self, sysroot: &Path, trees: &SrcTrees) -> std::io::Result<(Digest, u64)> {
        let generation = {
            let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
            let s = src
                .entry(sysroot.to_path_buf())
                .or_insert_with(|| SrcState {
                    listing: Vec::new(),
                    digest: None,
                    generation: 0,
                    checked: None,
                });
            if s.generation == 0 || s.listing != trees.listing {
                s.listing = trees.listing.clone();
                s.digest = None;
                s.generation = self.next_generation();
            }
            s.checked = Some(Instant::now());
            if let Some(d) = s.digest {
                return Ok((d, s.generation));
            }
            s.generation
        };
        #[cfg(test)]
        self.src_digests.fetch_add(1, Ordering::SeqCst);
        let d = src_digest(trees, digests())?;
        let mut src = self.src.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = src.get_mut(sysroot)
            && s.generation == generation
        {
            s.digest = Some(d);
        }
        Ok((d, generation))
    }

    /// A toolchain already memoized under another key that a fresh probe for `key` found
    /// unchanged: the same tool identities (`key`'s canonical paths and mtimes), sysroot, `-vV`
    /// outputs and file list, a snapshot equal to `snap` (taken now) and current source
    /// trees. Exactly what a memo hit trusts, so the answer is as exact as a hit.
    fn reusable(
        &self,
        key: &MemoKey,
        sysroot: &Path,
        vvs: &[String],
        files: &Digest,
        snap: &[u8],
    ) -> Option<Arc<Resolved>> {
        let found = {
            let memo = self.memo.lock().unwrap_or_else(|p| p.into_inner());
            memo.iter()
                .find(|(k, m)| {
                    k.0 == key.0
                        && m.r.tc.sysroot == sysroot
                        && m.r.vvs == vvs
                        && m.r.files == *files
                        && m.r.snapshot == snap
                })
                .map(|(_, m)| m.r.clone())
        }?;
        self.sources_current(&found).then_some(found)
    }

    /// Memoize `r` as `key`'s answer; a full memo first sheds keys unused for [`MEMO_IDLE`],
    /// then, if still full, its least recently used half ([`MEMO_CAP`]).
    fn remember(&self, key: MemoKey, r: Arc<Resolved>) {
        #[cfg(test)]
        let cap = self.memo_cap.unwrap_or(MEMO_CAP);
        #[cfg(not(test))]
        let cap = MEMO_CAP;
        let mut memo = self.memo.lock().unwrap_or_else(|p| p.into_inner());
        if memo.len() >= cap && !memo.contains_key(&key) {
            memo.retain(|_, m| m.used.elapsed() < MEMO_IDLE);
        }
        if memo.len() >= cap && !memo.contains_key(&key) {
            let mut used: Vec<Instant> = memo.values().map(|m| m.used).collect();
            let mid = used.len() / 2;
            let (_, &mut median, _) = used.select_nth_unstable(mid);
            memo.retain(|_, m| m.used > median);
        }
        memo.insert(
            key,
            Memo {
                r,
                used: Instant::now(),
            },
        );
    }

    /// `tools` is `[rustc]` or `[clippy-driver, rustc]`; the last entry is the rustc.
    pub fn get(
        &self,
        tools: &[PathBuf],
        env: &[(String, String)],
        cwd: &Path,
    ) -> std::io::Result<Arc<Toolchain>> {
        if tools.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no tools",
            ));
        }
        let key = memo_key(tools, env, cwd);
        if let Some(tc) = self.current(&key) {
            return Ok(tc);
        }
        // One computation per key at a time; misses for other keys (another worktree) run
        // alongside rather than queueing behind each other's probes.
        let flight = {
            let mut c = self.computing.lock().unwrap_or_else(|p| p.into_inner());
            c.entry(key.clone()).or_default().clone()
        };
        let got = {
            let _computing = flight.lock().unwrap_or_else(|p| p.into_inner());
            match self.current(&key) {
                Some(tc) => Ok(tc),
                None => self.compute(&key, tools, env, cwd),
            }
        };
        let mut c = self.computing.lock().unwrap_or_else(|p| p.into_inner());
        // The last of the misses waiting on this flight takes it down (clones are made under
        // this lock, so none is being made now).
        if c.get(&key)
            .is_some_and(|f| Arc::ptr_eq(f, &flight) && Arc::strong_count(f) == 2)
        {
            c.remove(&key);
        }
        got
    }

    /// Identify `tools` for `key` (a memo miss) and memoize the answer.
    fn compute(
        &self,
        key: &MemoKey,
        tools: &[PathBuf],
        env: &[(String, String)],
        cwd: &Path,
    ) -> std::io::Result<Arc<Toolchain>> {
        let rustc = tools.last().expect("tools is not empty");
        // Run as given, never canonicalized (a rustup proxy dispatches on its name).
        let resolved: Vec<PathBuf> = tools.iter().map(|t| resolve(t, env, cwd)).collect();
        // A toolchain updated in place while it is identified (`rustup update` under the same
        // proxy) would pair the old `-vV` and file names with the new files' snapshot, and that
        // memo would hold until the next change. So the rustc is stat'ed before
        // its `-vV`, the rest snapshotted before it is listed, and on a change in between the
        // toolchain is identified again (an answer from a toolchain that keeps changing is
        // returned but not memoized).
        let mut attempts = 0;
        let (vvs, id, sysroot, files, snap, steady) = loop {
            attempts += 1;
            let sysroot = rustc_sysroot(rustc, env, cwd)?;
            let before = rustc_stamp(&sysroot);
            let mut vvs = Vec::new();
            for t in &resolved[..resolved.len() - 1] {
                vvs.push(run(t, &["-vV"], env, cwd)?);
            }
            vvs.push(rustc_vv(rustc, env, cwd)?);
            // The same parse as `toolchain_id`, so `Toolchain::id()` cannot drift from it.
            let id = ToolchainId::from_vv(vvs.last().expect("tools is not empty"))?;
            let listed = snapshot(&sysroot, &id.host, &[])?;
            let files = toolchain_files(&sysroot, &id.host, &resolved)?;
            // Taken before hashing: a change while hashing shows on the next `get`.
            let snap = snapshot(&sysroot, &id.host, &files.deps)?;
            let steady = listed.starts_with(&before) && snap.starts_with(&listed);
            if steady || attempts == 3 {
                break (vvs, id, sysroot, files, snap, steady);
            }
        };
        let files_id = files_digest(&files);
        // Another key (another worktree pinning the same toolchain) may have it already: then
        // no source walk and no hashing. Asked again once the hashing lock is held, for a miss
        // that finished meanwhile.
        let reuse = || {
            steady
                .then(|| self.reusable(key, &sysroot, &vvs, &files_id, &snap))
                .flatten()
        };
        if let Some(r) = reuse() {
            let tc = r.tc.clone();
            self.remember(key.clone(), r);
            return Ok(tc);
        }
        let _hashing = HASHING.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(r) = reuse() {
            let tc = r.tc.clone();
            self.remember(key.clone(), r);
            return Ok(tc);
        }
        let mut src_gen = None;
        let src = src_identity(&id.commit, || {
            let trees = SrcTrees::of(&sysroot)?;
            let (src, generation) = self.src_digest(&sysroot, &trees)?;
            src_gen = Some(generation);
            Ok(src)
        })?;
        let hc = digests();
        let fingerprint = fingerprint_of(&vvs, &files, &src, hc)?;
        let link_tools = link_tools_of(&files, hc)?;
        drop(_hashing);
        let cross_base = cross_base_of(&vvs, &src);

        let ToolchainId {
            release,
            commit,
            host,
        } = id;
        let tc = Arc::new(Toolchain {
            fingerprint,
            cross_base,
            link_tools,
            host,
            release,
            commit,
            sysroot,
        });
        if steady {
            self.remember(
                key.clone(),
                Arc::new(Resolved {
                    tc: tc.clone(),
                    snapshot: snap,
                    deps: files.deps,
                    vvs,
                    files: files_id,
                    src_gen,
                }),
            );
        }
        Ok(tc)
    }
}

/// A digest of a toolchain's file list (names and the paths they are read from), for
/// [`ToolchainCache::reusable`].
fn files_digest(files: &Files) -> Digest {
    let mut h = blake3::Hasher::new();
    feed(&mut h, b"mmrc.toolchain-files.v1");
    feed(
        &mut h,
        &((files.entries.len() + files.link.len()) as u64).to_le_bytes(),
    );
    for (name, path) in files.entries.iter().chain(&files.link) {
        feed(&mut h, name.as_bytes());
        feed(&mut h, path.as_os_str().as_encoded_bytes());
    }
    feed(&mut h, &(files.deps.len() as u64).to_le_bytes());
    for d in &files.deps {
        feed(&mut h, d.as_os_str().as_encoded_bytes());
    }
    *h.finalize().as_bytes()
}

/// Resolve a bare program name against the request env's PATH, as a program started in `cwd`
/// finds it (a relative entry is under `cwd`, an empty one is `cwd`; the daemon's own is `/`);
/// paths are returned as-is.
pub fn resolve(tool: &Path, env: &[(String, String)], cwd: &Path) -> PathBuf {
    resolve_in(tool, path_entries(env, cwd))
}

/// The entries of the request env's PATH, for a program started in `cwd`; none without one.
fn path_entries(env: &[(String, String)], cwd: &Path) -> impl Iterator<Item = PathBuf> {
    lookup(env, "PATH")
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|d| cwd.join(d))
}

/// [`resolve`], in the directories `dirs`.
pub(crate) fn resolve_in(tool: &Path, dirs: impl IntoIterator<Item = PathBuf>) -> PathBuf {
    if tool.components().count() > 1 {
        return tool.to_path_buf();
    }
    dirs.into_iter()
        .map(|d| crate::sys::fs::exe_path(&d.join(tool)))
        .find(|c| c.is_file())
        .unwrap_or_else(|| tool.to_path_buf())
}

/// The directories of the request env's PATH that [`resolve_in`] can find a program in, for a
/// search of many: each once, and none that isn't there. A program that is nowhere costs a stat
/// in every one of them.
pub(crate) fn path_dirs(env: &[(String, String)], cwd: &Path) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    path_entries(env, cwd)
        .filter(|d| seen.insert(d.clone()))
        .filter(|d| d.is_dir())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search in [`path_dirs`] finds what [`resolve`] finds.
    #[test]
    fn path_dirs_find_what_the_path_does() {
        let td = tempfile::tempdir().unwrap();
        let dir = |n: &str| td.path().join(n);
        for (d, t) in [("a", "one"), ("b", "one"), ("b", "two")] {
            std::fs::create_dir_all(dir(d)).unwrap();
            let f = crate::sys::fs::exe_path(&dir(d).join(t));
            std::fs::write(f, "").unwrap();
        }
        std::fs::write(dir("file"), "").unwrap();
        let listed = ["gone", "b", "file", "a", "b", "gone"].map(dir);
        let path = std::env::join_paths(listed).unwrap();
        let env = vec![("PATH".to_string(), path.into_string().unwrap())];
        let cwd = td.path();
        let dirs = path_dirs(&env, cwd);
        assert_eq!(dirs, [dir("b"), dir("a")]);
        for t in ["one", "two", "three", "a/one"].map(Path::new) {
            assert_eq!(resolve_in(t, dirs.clone()), resolve(t, &env, cwd));
        }
        let first = crate::sys::fs::exe_path(&dir("b").join("one"));
        assert_eq!(resolve(Path::new("one"), &env, cwd), first);
        assert!(path_dirs(&[], cwd).is_empty());
    }

    /// A relative `PATH` entry, or an empty one, is looked for where the compile or script
    /// runs, not in this process's own dir: so is the toolchain it is keyed with.
    #[test]
    fn relative_path_entries_are_under_the_cwd() {
        let td = tempfile::tempdir().unwrap();
        let rustc = |d: &str| crate::sys::fs::exe_path(&td.path().join(d).join("rustc"));
        for d in ["a/bin", "b/bin", "installed"] {
            std::fs::create_dir_all(td.path().join(d)).unwrap();
            std::fs::write(rustc(d), "").unwrap();
        }
        let installed = td.path().join("installed");
        let env = |first: &str| {
            let path = std::env::join_paths([Path::new(first), &installed]).unwrap();
            vec![("PATH".to_string(), path.into_string().unwrap())]
        };
        let name = Path::new("rustc");
        for (first, cwd) in [("bin", "a"), ("bin", "b"), ("", "a/bin")] {
            let (env, at) = (env(first), td.path().join(cwd));
            let want = rustc(
                at.join(first)
                    .strip_prefix(td.path())
                    .unwrap()
                    .to_str()
                    .unwrap(),
            );
            assert_eq!(resolve(name, &env, &at), want, "{first:?} in {cwd}");
            assert_eq!(resolve_in(name, path_dirs(&env, &at)), want);
            let key = memo_key(&[name.to_path_buf()], &env, &at);
            assert_eq!(key.0[0].0, want.canonicalize().unwrap());
        }
        let elsewhere = resolve(name, &env("bin"), td.path());
        assert_eq!(elsewhere, rustc("installed"));
    }

    #[test]
    fn official_rustup_names() {
        for n in [
            "stable",
            "beta",
            "nightly",
            "1.92",
            "1.100.1",
            "stable-aarch64-apple-darwin",
            "1.100.1-x86_64-unknown-linux-gnu",
            "nightly-2026-08-25",
            "nightly-2026-08-25-x86_64-pc-windows-msvc",
            "beta-2026-08-25-thumbv8m.main-none-eabihf",
        ] {
            assert!(official_rustup_name(n), "{n}");
        }
        for n in [
            "mine",
            "stage1",
            "1",
            "1.92.0.1",
            "stable-mine",
            "nightly-2026-8-25",
            "custom-x86_64-unknown-linux-gnu",
            "",
        ] {
            assert!(!official_rustup_name(n), "{n}");
        }
    }

    /// A `rust-toolchain.toml` rewritten to name another toolchain changes the memo key, even
    /// with its size and mtime as they were.
    #[cfg(unix)]
    #[test]
    fn memo_key_follows_the_toolchain_files_contents() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("rust-toolchain.toml");
        std::fs::write(&f, "[toolchain]\nchannel = \"1.80.0\"\n").unwrap();
        let mtime = std::fs::metadata(&f).unwrap().modified().unwrap();
        let key = || memo_key(&[PathBuf::from("/nonexistent/rustc")], &[], d.path());
        let before = key();
        std::fs::write(&f, "[toolchain]\nchannel = \"1.81.0\"\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().modified().unwrap(), mtime);
        let after = key();
        assert_ne!(before, after);
        assert_ne!(memo_digest(&before), memo_digest(&after));
    }

    /// With both `rust-toolchain` and `rust-toolchain.toml` in a dir, rustup reads the first
    /// (measured with 1.29.4), so the memo key follows that one.
    #[test]
    fn memo_key_follows_the_toolchain_file_rustup_reads() {
        let d = tempfile::tempdir().unwrap();
        let key = || memo_key(&[PathBuf::from("/nonexistent/rustc")], &[], d.path());
        std::fs::write(d.path().join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
        std::fs::write(d.path().join("rust-toolchain"), "1.80.0\n").unwrap();
        let before = key();
        std::fs::write(d.path().join("rust-toolchain"), "1.81.0\n").unwrap();
        assert_ne!(before, key());
    }

    /// `rustup default` (or `override`) changes the memo key of a rustc run without
    /// `RUSTUP_TOOLCHAIN`, as a cargo that isn't rustup's runs it, and of no other.
    #[cfg(unix)]
    #[test]
    fn memo_key_follows_rustups_default() {
        let d = tempfile::tempdir().unwrap();
        let settings = d.path().join(".rustup/settings.toml");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let env = |more: &[(&str, &str)]| -> Vec<(String, String)> {
            let home = d.path().to_string_lossy().into_owned();
            let more = more.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            std::iter::once(("HOME".to_string(), home))
                .chain(more)
                .collect()
        };
        let key = |env: &[(String, String)]| {
            memo_key(&[PathBuf::from("/nonexistent/rustc")], env, d.path())
        };
        let keys = || (key(&env(&[])), key(&env(&[("RUSTUP_TOOLCHAIN", "stable")])));
        std::fs::write(&settings, "default_toolchain = \"stable\"\n").unwrap();
        let before = keys();
        std::fs::write(&settings, "default_toolchain = \"nightly\"\n").unwrap();
        let after = keys();
        assert_ne!(before.0, after.0);
        assert_ne!(memo_digest(&before.0), memo_digest(&after.0));
        assert_eq!(before.1, after.1);
    }

    /// `rustup toolchain link` giving a name to another dir changes the memo key, whether
    /// `RUSTUP_TOOLCHAIN` names it or rustup's settings may.
    #[cfg(unix)]
    #[test]
    fn memo_key_follows_a_relinked_toolchain() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("rustup");
        let link = home.join("toolchains/mine");
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::fs::write(home.join("settings.toml"), "default_toolchain = \"mine\"\n").unwrap();
        let relink = |to: &str| {
            std::fs::create_dir_all(d.path().join(to)).unwrap();
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(d.path().join(to), &link).unwrap();
        };
        let keys = || {
            let home = ("RUSTUP_HOME".to_string(), home.display().to_string());
            let named = ("RUSTUP_TOOLCHAIN".to_string(), "mine".to_string());
            [vec![home.clone()], vec![home, named]].map(|env| {
                memo_digest(&memo_key(
                    &[PathBuf::from("/nonexistent/rustc")],
                    &env,
                    d.path(),
                ))
            })
        };
        relink("stage1");
        let before = keys();
        assert_eq!(before, keys());
        relink("stage2");
        let after = keys();
        assert_ne!(before[0], after[0], "by default");
        assert_ne!(before[1], after[1], "by name");
    }

    /// The tools apart from their host: the `host:` line is all that may differ; the release,
    /// commit, LLVM, the tool set and the source trees all count.
    #[test]
    fn cross_base_leaves_out_only_the_host() {
        let vv = |host: &str, llvm: &str| {
            format!(
                "rustc 1.0.0 (abc 2020-01-01)\nbinary: rustc\ncommit-hash: abc\n\
                 host: {host}\nrelease: 1.0.0\nLLVM version: {llvm}\n"
            )
        };
        let base = |vvs: &[String], src: u8| cross_base_of(vvs, &[src; 32]);
        let a = base(&[vv("aarch64-apple-darwin", "21.1")], 0);
        assert_eq!(a, base(&[vv("x86_64-unknown-linux-gnu", "21.1")], 0));
        assert_ne!(a, base(&[vv("aarch64-apple-darwin", "21.2")], 0));
        assert_ne!(a, base(&[vv("aarch64-apple-darwin", "21.1")], 1));
        let clippy = "clippy 0.1.0 (abc 2020-01-01)".to_string();
        assert_ne!(a, base(&[clippy, vv("aarch64-apple-darwin", "21.1")], 0));
    }

    /// The target identity: the tools and the std for that target by content, wherever the
    /// sysroot is; none without that std.
    #[test]
    fn target_identity_is_the_std_by_content() {
        let td = tempfile::tempdir().unwrap();
        let sysroot = |name: &str, std: &[u8]| {
            let s = td.path().join(name);
            let lib = s.join("lib/rustlib/t-a/lib");
            std::fs::create_dir_all(&lib).unwrap();
            std::fs::write(lib.join("libstd.rlib"), std).unwrap();
            Toolchain {
                fingerprint: [1; 32],
                cross_base: [2; 32],
                link_tools: [0; 32],
                host: "h".into(),
                release: "1.0.0".into(),
                commit: "abc".into(),
                sysroot: s,
            }
        };
        let hc = HashCache::new();
        let id = |tc: &Toolchain, t: &str| target_identity(tc, t, &hc).unwrap();
        let a = sysroot("a", b"std1");
        let here = id(&a, "t-a").expect("a std");
        assert_eq!(id(&sysroot("b", b"std1"), "t-a"), Some(here));
        assert_ne!(id(&sysroot("c", b"std2"), "t-a"), Some(here));
        let other_tools = Toolchain {
            cross_base: [3; 32],
            link_tools: [0; 32],
            ..a.clone()
        };
        assert_ne!(id(&other_tools, "t-a"), Some(here));
        assert_eq!(id(&a, "t-b"), None);
    }

    /// A `-vV` that did not complete (killed, or could not be started for want of
    /// processes or descriptors) is asked again next time; one that completed and failed is
    /// remembered.
    #[cfg(unix)]
    #[test]
    fn toolchain_id_forgets_runs_that_did_not_complete() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let rustc = d.path().join("rustc");
        // Killed on its first run, then a working rustc. Builtins only: no PATH.
        let script = "#!/bin/sh\nd=${0%/*}\n\
                      if [ ! -e \"$d/ran\" ]; then : > \"$d/ran\"; kill -9 $$; fi\n\
                      printf 'rustc 1.0.0\\nbinary: rustc\\ncommit-hash: abc\\nhost: h\\nrelease: 1.0.0\\n'\n";
        std::fs::write(&rustc, script).unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(toolchain_id(&rustc).is_err(), "killed");
        let id = toolchain_id(&rustc).expect("asked again");
        assert_eq!((id.release.as_str(), id.host.as_str()), ("1.0.0", "h"));
        // A rustc that exits non-zero is remembered: not run again.
        let bad = d.path().join("bad/rustc");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, "#!/bin/sh\necho x >> \"${0%/*}/runs\"\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(toolchain_id(&bad).is_err());
        assert!(toolchain_id(&bad).is_err());
        let runs = std::fs::read_to_string(bad.with_file_name("runs")).unwrap();
        assert_eq!(runs, "x\n", "run once");
        let e = std::io::Error::from_raw_os_error;
        assert!(!completed(&Err(e(libc::EAGAIN))));
        assert!(!completed(&Err(e(libc::EMFILE))));
        assert!(completed(&Err(e(libc::ENOEXEC))));
    }

    #[test]
    fn commit_hash_must_be_hex() {
        assert!(is_commit_hash("0123abcdef"));
        assert!(!is_commit_hash(""));
        assert!(!is_commit_hash("unknown"));
        assert!(!is_commit_hash("0123 abcd"));
        let vv = "rustc 1.0.0\ncommit-hash: 0123abcd\nhost: x\n";
        assert_eq!(commit_hash(vv).as_deref(), Some("0123abcd"));
        assert_eq!(commit_hash("commit-hash: unknown\n"), None);
        assert_eq!(commit_hash("host: x\n"), None);
    }

    #[test]
    fn toolchain_fingerprint_stable_and_has_host() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let rustc = PathBuf::from(std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into()));
        let c = ToolchainCache::new();
        let a = c
            .get(std::slice::from_ref(&rustc), &env, Path::new("."))
            .unwrap();
        assert!(!a.host.is_empty() && a.host.contains('-'));
        assert!(!a.release.is_empty());
        assert!(a.sysroot.is_dir());
        let b = ToolchainCache::new()
            .get(&[rustc], &env, Path::new("."))
            .unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(a.host, b.host);
        fn assert_ss<T: Send + Sync>() {}
        assert_ss::<ToolchainCache>();
    }

    /// Fake toolchain: a rustc shell script at `<dir>/sysroot/bin/rustc` whose bytes do not
    /// depend on where it lives, logging each invocation to `<dir>/log`, a driver dylib, a std
    /// rlib and a `rustlib/<host>/bin` tool. Returns (script, sysroot, log, env).
    #[cfg(unix)]
    fn fake(dir: &Path) -> (PathBuf, PathBuf, PathBuf, Vec<(String, String)>) {
        let sysroot = dir.join("sysroot");
        let (script, log, env) = fake_at(&sysroot, None);
        (script, sysroot, log, env)
    }

    /// [`fake`]'s toolchain at `sysroot`, logging to `log` beside it, its `-vV` with
    /// `commit-hash: <commit>` if given. Returns (script, log, env).
    #[cfg(unix)]
    fn fake_at(sysroot: &Path, commit: Option<&str>) -> (PathBuf, PathBuf, Vec<(String, String)>) {
        use crate::sys::fs::PermissionsExt;
        std::fs::create_dir_all(sysroot.join("lib/rustlib/fake-host/lib")).unwrap();
        std::fs::create_dir_all(sysroot.join("lib/rustlib/fake-host/bin")).unwrap();
        std::fs::create_dir_all(sysroot.join("bin")).unwrap();
        std::fs::write(
            sysroot.join("lib/rustlib/fake-host/lib/libstd.rlib"),
            b"std1",
        )
        .unwrap();
        std::fs::write(sysroot.join("lib/librustc_driver-fake.dylib"), b"drv1").unwrap();
        std::fs::write(
            sysroot.join("lib/rustlib/fake-host/bin/rust-objcopy"),
            b"objcopy1",
        )
        .unwrap();
        let log = sysroot.parent().unwrap().join("log");
        let script = sysroot.join("bin/rustc");
        let commit = commit.map_or_else(String::new, |c| format!("echo 'commit-hash: {c}'\n"));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nd=$(cd \"$(dirname \"$0\")/..\" && pwd)\necho x >> \"$d/../log\"\nif [ \"$1\" = \"-vV\" ]; then\necho 'rustc 1.0.0 (abc 2020-01-01)'\necho 'binary: rustc'\n{commit}echo 'host: fake-host'\necho 'release: 1.0.0'\nelse\necho \"$d\"\nfi\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        (script, log, env)
    }

    /// Overwrite `p` with `bytes`, keeping its mtime (so only its contents change).
    fn rewrite_keeping_mtime(p: &Path, bytes: &[u8]) {
        let m = std::fs::metadata(p).unwrap().modified().unwrap();
        std::fs::write(p, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(m)
            .unwrap();
    }

    /// Set the mtime of `p` to one second past its current one.
    fn touch(p: &Path) {
        let m = std::fs::metadata(p).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_modified(m + std::time::Duration::from_secs(1))
            .unwrap();
    }

    fn invocations(log: &Path) -> usize {
        std::fs::read_to_string(log)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// The CPU's features without its model: machines whose CPUs differ in name only are alike.
    #[cfg(unix)]
    #[test]
    fn host_features_leave_out_the_cpu_model() {
        use crate::sys::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let features = |name: &str, cfg: &str| {
            let rustc = dir.path().join(name);
            std::fs::write(&rustc, format!("#!/bin/sh\nprintf '{cfg}'\n")).unwrap();
            std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            host_features(&rustc, &[])
        };
        let a = features(
            "a",
            "target_feature=\"b\"\\ntarget_feature=\"a\"\\nmodel=\"1\"\\n",
        );
        let b = features(
            "b",
            "model=\"2\"\\ntarget_feature=\"a\"\\ntarget_feature=\"b\"\\n",
        );
        let c = features("c", "target_feature=\"a\"\\n");
        assert_eq!(a.as_ref().unwrap(), &b.unwrap());
        assert_ne!(a.unwrap(), c.unwrap());
        assert!(host_features(&dir.path().join("none"), &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn memo_hit_returns_same_arc() {
        let dir = tempfile::tempdir().unwrap();
        let (script, _sysroot, log, env) = fake(dir.path());
        let c = ToolchainCache::new();
        let tools = [script];
        let a = c.get(&tools, &env, dir.path()).unwrap();
        let n = invocations(&log);
        assert_eq!(n, 2);
        let b = c.get(&tools, &env, dir.path()).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_eq!(invocations(&log), n);
    }

    #[cfg(unix)]
    #[test]
    fn memo_revalidates_when_sysroot_lib_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, log, env) = fake(dir.path());
        let c = ToolchainCache::new();
        let tools = [script];
        let a = c.get(&tools, &env, dir.path()).unwrap();
        std::fs::write(
            sysroot.join("lib/rustlib/fake-host/lib/libstd.rlib"),
            b"std22",
        )
        .unwrap();
        let n = invocations(&log);
        let b = c.get(&tools, &env, dir.path()).unwrap();
        assert_ne!(a.fingerprint, b.fingerprint);
        assert!(invocations(&log) > n);
    }

    /// The compiler's library, in each platform's place and by its name there.
    #[cfg(unix)]
    #[test]
    fn drivers_found_in_each_layout() {
        let dir = tempfile::tempdir().unwrap();
        let unix = dir.path().join("unix");
        fake_at(&unix, None);
        let names = |root: &Path, windows| -> Vec<String> {
            let found = drivers(root, windows).unwrap();
            assert!(found.iter().all(|(n, p)| *p == root.join(n)));
            found.into_iter().map(|(n, _)| n).collect()
        };
        assert_eq!(names(&unix, false), ["lib/librustc_driver-fake.dylib"]);
        assert!(names(&unix, true).is_empty());
        let windows = dir.path().join("windows");
        std::fs::create_dir_all(windows.join("bin")).unwrap();
        for f in ["rustc.exe", "rustc_driver-1.dll", "rustc_driver-1.pdb"] {
            std::fs::write(windows.join("bin").join(f), b"x").unwrap();
        }
        assert_eq!(names(&windows, true), ["bin/rustc_driver-1.dll"]);
        assert!(names(&windows, false).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn missing_lib_dir_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        std::fs::remove_dir_all(sysroot.join("lib")).unwrap();
        assert!(
            ToolchainCache::new()
                .get(&[script], &env, dir.path())
                .is_err()
        );
    }
    /// The fingerprint hashes file contents: same size and mtime but other bytes in a std file
    /// (which the M1 (name, size, mtime) listing could not see) give another fingerprint.
    #[cfg(unix)]
    #[test]
    fn fingerprint_of_is_content_based() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let tools = [script];
        let a = ToolchainCache::new().get(&tools, &env, dir.path()).unwrap();
        rewrite_keeping_mtime(
            &sysroot.join("lib/rustlib/fake-host/lib/libstd.rlib"),
            b"std2",
        );
        let b = ToolchainCache::new().get(&tools, &env, dir.path()).unwrap();
        assert_ne!(a.fingerprint, b.fingerprint);
    }

    /// The fingerprint covers the driver, `rustlib/<host>/bin` and the loaded dylibs.
    #[cfg(unix)]
    #[test]
    fn fingerprint_of_follows_toolchain_content() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let tools = [script];
        let get = || ToolchainCache::new().get(&tools, &env, dir.path()).unwrap();
        let append = |f: &str| {
            let p = sysroot.join(f);
            let mut bytes = std::fs::read(&p).unwrap();
            bytes.extend_from_slice(b"\n");
            std::fs::write(&p, bytes).unwrap();
        };
        let mut seen = vec![get().fingerprint];
        for f in ["lib/librustc_driver-fake.dylib", "bin/rustc"] {
            append(f);
            let now = get().fingerprint;
            assert!(!seen.contains(&now), "{f} not covered");
            seen.push(now);
        }
        // A linker piece is keyed by compiles that link only.
        let before = get();
        append("lib/rustlib/fake-host/bin/rust-objcopy");
        let after = get();
        assert_eq!(after.fingerprint, before.fingerprint);
        assert_ne!(after.link_tools, before.link_tools);

        // A dylib the tools load is hashed by content under `deps/<leaf>`.
        let dep = dir.path().join("libdep.1.dylib");
        std::fs::write(&dep, b"dep1").unwrap();
        let hc = HashCache::new();
        let files = |d: &Path| Files {
            entries: vec![("deps/libdep.1.dylib".into(), d.to_path_buf())],
            link: Vec::new(),
            deps: vec![d.to_path_buf()],
        };
        let vv = ["rustc 1.0.0".to_string()];
        const NO_SRC: Digest = [0; 32];
        let a = fingerprint_of(&vv, &files(&dep), &NO_SRC, &hc).unwrap();
        assert_eq!(a, fingerprint_of(&vv, &files(&dep), &NO_SRC, &hc).unwrap());
        std::fs::write(&dep, b"dep2").unwrap();
        assert_ne!(a, fingerprint_of(&vv, &files(&dep), &NO_SRC, &hc).unwrap());
        assert_ne!(
            a,
            fingerprint_of(&["rustc 1.0.1".into()], &files(&dep), &NO_SRC, &hc).unwrap()
        );
    }

    /// The sysroot path is not hashed: the same toolchain at another path keys alike.
    #[cfg(unix)]
    #[test]
    fn fingerprint_of_ignores_sysroot_path() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let a = ToolchainCache::new()
            .get(&[script], &env, dir.path())
            .unwrap();
        let other = dir.path().join("elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let status = Command::new("cp")
            .arg("-R")
            .arg(&sysroot)
            .arg(other.join("sysroot"))
            .status()
            .unwrap();
        assert!(status.success());
        let b = ToolchainCache::new()
            .get(&[other.join("sysroot/bin/rustc")], &env, dir.path())
            .unwrap();
        assert_eq!(b.sysroot, other.join("sysroot"));
        assert_eq!(a.fingerprint, b.fingerprint);
    }

    /// A `cp -c` copy of the real toolchain's files at another path gets the real toolchain's
    /// fingerprint, as an identical install on another Mac would. The copy is fingerprinted
    /// only, never run.
    #[cfg(target_os = "macos")]
    #[test]
    fn fingerprint_of_ignores_sysroot_path_real_toolchain() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let real = ToolchainCache::new()
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let vv = run(
            &resolve(Path::new("rustc"), &env, Path::new(".")),
            &["-vV"],
            &env,
            Path::new("."),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let copy = clone_sysroot(&real.sysroot, &real.host, &dir.path().join("tc"));
        let hc = HashCache::new();
        let fp = || {
            let files = toolchain_files(&copy, &real.host, &[copy.join("bin/rustc")]).unwrap();
            assert!(
                files
                    .entries
                    .iter()
                    .all(|(_, p)| !p.starts_with(&real.sysroot))
            );
            let src = || src_digest(&SrcTrees::of(&copy)?, &hc);
            let src = src_identity(&real.commit, src).unwrap();
            fingerprint_of(std::slice::from_ref(&vv), &files, &src, &hc).unwrap()
        };
        assert_eq!(fp(), real.fingerprint);
        // Changing one std file's bytes in the copy changes it.
        let std = std::fs::read_dir(copy.join("lib/rustlib").join(&real.host).join("lib"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "rmeta"))
            .unwrap();
        let mut bytes = std::fs::read(&std).unwrap();
        bytes.push(0);
        std::fs::remove_file(&std).unwrap();
        std::fs::write(&std, bytes).unwrap();
        assert_ne!(fp(), real.fingerprint);
    }

    /// The real toolchain with llvm-tools: a copy without any of llvm-tools' files has its
    /// fingerprint, as rustc never runs or loads them. The linker pieces' digest changes where
    /// one of them loads llvm-tools' library (macOS's `rust-objcopy`, which rustc strips with),
    /// and only there.
    #[cfg(target_os = "macos")]
    #[test]
    fn llvm_tools_leave_the_real_fingerprint_alone() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let real = ToolchainCache::new()
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let unread = unread_component_files(&real.sysroot).unwrap();
        if unread.is_empty() {
            eprintln!("the rustc on PATH has no llvm-tools: not checked");
            return;
        }
        let vv = run(
            &resolve(Path::new("rustc"), &env, Path::new(".")),
            &["-vV"],
            &env,
            Path::new("."),
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let copy = clone_sysroot(&real.sysroot, &real.host, &dir.path().join("tc"));
        let hc = HashCache::new();
        let ids = || {
            let files = toolchain_files(&copy, &real.host, &[copy.join("bin/rustc")]).unwrap();
            let src = || src_digest(&SrcTrees::of(&copy)?, &hc);
            let src = src_identity(&real.commit, src).unwrap();
            (
                fingerprint_of(std::slice::from_ref(&vv), &files, &src, &hc).unwrap(),
                link_tools_of(&files, &hc).unwrap(),
            )
        };
        assert_eq!(ids(), (real.fingerprint, real.link_tools));
        let loaded = toolchain_files(&real.sysroot, &real.host, &[real.sysroot.join("bin/rustc")])
            .unwrap()
            .link
            .iter()
            .any(|(n, _)| unread.contains(n));
        for f in &unread {
            let p = copy.join(f);
            if p.exists() {
                std::fs::remove_file(p).unwrap();
            }
        }
        let (fingerprint, link_tools) = ids();
        assert_eq!(fingerprint, real.fingerprint, "without llvm-tools");
        assert_eq!(link_tools != real.link_tools, loaded, "its linker pieces");
    }

    /// Clone (`cp -c`, following symlinks) what identifies the toolchain at `sysroot` into `dst`,
    /// its source trees and rustup's records included.
    #[cfg(target_os = "macos")]
    fn clone_sysroot(sysroot: &Path, host: &str, dst: &Path) -> PathBuf {
        let rustlib = dst.join("lib/rustlib");
        std::fs::create_dir_all(dst.join("bin")).unwrap();
        std::fs::create_dir_all(&rustlib).unwrap();
        let cp = |from: &Path, to: &Path| {
            let ok = Command::new("cp")
                .arg("-cRL")
                .arg(from)
                .arg(to)
                .status()
                .unwrap()
                .success();
            assert!(ok, "cp {} {}", from.display(), to.display());
        };
        cp(&sysroot.join("bin/rustc"), &dst.join("bin/rustc"));
        // The driver and the libraries beside it (rustup's LLVM).
        for e in std::fs::read_dir(sysroot.join("lib")).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() {
                cp(&p, &dst.join("lib").join(p.file_name().unwrap()));
            }
        }
        cp(&sysroot.join("lib/rustlib").join(host), &rustlib.join(host));
        // Rustup's records of each component's files.
        for e in std::fs::read_dir(sysroot.join("lib/rustlib")).unwrap() {
            let p = e.unwrap().path();
            if p.is_file() {
                cp(&p, &rustlib.join(p.file_name().unwrap()));
            }
        }
        for src in &crate::key::SYSROOT_SRCS {
            let from = sysroot.join(src.dir);
            if from.is_dir() {
                let to = dst.join(src.dir);
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                cp(&from, &to);
            }
        }
        dst.to_path_buf()
    }

    /// The toolchain files of the rustc on PATH (any install: rustup, Homebrew, a distro's)
    /// cover the driver, std and every shared library they load, each once; Homebrew's
    /// closure (LLVM, zstd outside the sysroot) as `deps/`.
    #[cfg(unix)]
    #[test]
    fn real_toolchain_files_cover_driver_std_and_dylib_closure() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let tc = ToolchainCache::new()
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let files =
            toolchain_files(&tc.sysroot, &tc.host, &[tc.sysroot.join("bin/rustc")]).unwrap();
        let names: Vec<&str> = (files.entries.iter().chain(&files.link))
            .map(|(n, _)| n.as_str())
            .collect();
        let has = |pre: &str| names.iter().filter(|n| n.starts_with(pre)).count();
        assert_eq!(has("bin/rustc"), 1, "{names:?}");
        assert_eq!(has("lib/librustc_driver-"), 1, "{names:?}");
        let std = format!("lib/rustlib/{}/lib/libstd-", tc.host);
        assert!(has(&std) >= 1, "{names:?}");
        // No system libraries, and nothing inside the sysroot twice.
        for system in [
            "deps/libSystem",
            "deps/libc.so",
            "deps/libc++",
            "deps/libstdc++",
        ] {
            assert_eq!(has(system), 0, "{names:?}");
        }
        assert_eq!(has("deps/librustc_driver"), 0, "{names:?}");
        // `deps` are the paths the loader resolves; each exists, and is hashed.
        for d in &files.deps {
            assert!(d.is_file(), "{}", d.display());
            let canon = std::fs::canonicalize(d).unwrap();
            assert!(
                (files.entries.iter().chain(&files.link)).any(|(_, p)| *p == canon),
                "{} not hashed: {names:?}",
                d.display()
            );
        }
        // LLVM, when a shared library of its own, is covered.
        if files
            .deps
            .iter()
            .any(|d| d.to_string_lossy().contains("libLLVM"))
        {
            assert!(names.iter().any(|n| n.contains("libLLVM")), "{names:?}");
        }
        if !tc.sysroot.to_string_lossy().contains("/Cellar/") {
            eprintln!("rustc on PATH is not Homebrew's: its own closure not checked");
            return;
        }
        for lib in ["deps/libLLVM", "deps/libz3", "deps/libzstd"] {
            assert!(has(lib) >= 1, "{lib} missing from {names:?}");
        }
    }

    /// The ELF closure follows `DT_NEEDED` through `$ORIGIN` run paths, leaves out the C
    /// runtime, lists a library found in a system dir without following it, and skips names
    /// that don't resolve.
    #[cfg(unix)]
    #[test]
    fn elf_closure_follows_needed_and_stops_at_system_dirs() {
        let td = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(td.path()).unwrap();
        let (sysroot, system) = (root.join("tc"), root.join("usr-lib"));
        for f in [
            sysroot.join("bin/rustc"),
            sysroot.join("lib/librustc_driver-1.so"),
            sysroot.join("lib/libLLVM-17.so"),
            system.join("libz.so.1"),
            system.join("libxml2.so.2"),
            system.join("libc.so.6"),
        ] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, b"").unwrap();
        }
        let read = |p: &Path| -> std::io::Result<ElfDynamic> {
            let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            Ok(match name.as_str() {
                "rustc" => ElfDynamic {
                    needed: n(&["librustc_driver-1.so", "libc.so.6"]),
                    runpath: n(&["$ORIGIN/../lib"]),
                    ..ElfDynamic::default()
                },
                "librustc_driver-1.so" => ElfDynamic {
                    needed: n(&["libLLVM-17.so", "libstdc++.so.6", "libgone.so"]),
                    runpath: n(&["${ORIGIN}"]),
                    ..ElfDynamic::default()
                },
                "libLLVM-17.so" => ElfDynamic {
                    needed: n(&["libz.so.1"]),
                    ..ElfDynamic::default()
                },
                "libz.so.1" => ElfDynamic {
                    needed: n(&["libxml2.so.2"]),
                    ..ElfDynamic::default()
                },
                _ => ElfDynamic::default(),
            })
        };
        let deps = elf_closure_with(
            &[sysroot.join("bin/rustc")],
            read,
            std::slice::from_ref(&system),
        )
        .unwrap();
        let mut leaves: Vec<&str> = deps.iter().map(|d| d.leaf.as_str()).collect();
        leaves.sort();
        assert_eq!(
            leaves,
            ["libLLVM-17.so", "librustc_driver-1.so", "libz.so.1"]
        );
        let llvm = deps.iter().find(|d| d.leaf == "libLLVM-17.so").unwrap();
        assert_eq!(llvm.canon, sysroot.join("lib/libLLVM-17.so"));
        assert!(is_c_runtime("libc.so.6") && is_c_runtime("ld-linux-x86-64.so.2"));
        assert!(!is_c_runtime("libLLVM.so.17.1") && !is_c_runtime("libcurl.so.4"));
    }

    /// A library the tools load is reached through them, with their run paths,
    /// even when it is also a root of its own (the driver is listed in `lib/`): a dependency it
    /// resolves only through rustc's `DT_RPATH` is in the closure, whatever the roots' order.
    #[cfg(unix)]
    #[test]
    fn elf_closure_reaches_listed_libraries_through_their_loaders() {
        let td = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(td.path()).unwrap();
        let sysroot = root.join("tc");
        for f in [
            sysroot.join("bin/rustc"),
            sysroot.join("lib/librustc_driver-1.so"),
            sysroot.join("deps/libLLVM-17.so"),
        ] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, b"").unwrap();
        }
        let read = |p: &Path| -> std::io::Result<ElfDynamic> {
            let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            Ok(match p.file_name().unwrap().to_str().unwrap() {
                // DT_RPATH: inherited by what rustc loads.
                "rustc" => ElfDynamic {
                    needed: n(&["librustc_driver-1.so"]),
                    rpath: n(&["$ORIGIN/../lib", "$ORIGIN/../deps"]),
                    ..ElfDynamic::default()
                },
                "librustc_driver-1.so" => ElfDynamic {
                    needed: n(&["libLLVM-17.so"]),
                    ..ElfDynamic::default()
                },
                _ => ElfDynamic::default(),
            })
        };
        let driver = sysroot.join("lib/librustc_driver-1.so");
        let rustc = sysroot.join("bin/rustc");
        for bins in [
            [driver.clone(), rustc.clone()],
            [rustc.clone(), driver.clone()],
        ] {
            let deps = elf_closure_with(&bins, read, &[]).unwrap();
            assert!(
                deps.iter().any(|d| d.leaf == "libLLVM-17.so"),
                "{bins:?}: {deps:?}"
            );
        }
    }

    /// Mach-O: as above, through rustc's `LC_RPATH`.
    #[cfg(target_os = "macos")]
    #[test]
    fn dylib_closure_reaches_listed_libraries_through_their_loaders() {
        let td = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(td.path()).unwrap();
        let sysroot = root.join("tc");
        for f in [
            sysroot.join("bin/rustc"),
            sysroot.join("lib/librustc_driver-1.dylib"),
            sysroot.join("deps/libLLVM.dylib"),
        ] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, b"").unwrap();
        }
        let read = |p: &Path| -> std::io::Result<(Vec<String>, Vec<String>)> {
            let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            Ok(match p.file_name().unwrap().to_str().unwrap() {
                "rustc" => (
                    n(&["@rpath/librustc_driver-1.dylib"]),
                    n(&["@loader_path/../lib", "@loader_path/../deps"]),
                ),
                "librustc_driver-1.dylib" => (n(&["@rpath/libLLVM.dylib"]), vec![]),
                _ => (vec![], vec![]),
            })
        };
        let driver = sysroot.join("lib/librustc_driver-1.dylib");
        let rustc = sysroot.join("bin/rustc");
        for bins in [
            [driver.clone(), rustc.clone()],
            [rustc.clone(), driver.clone()],
        ] {
            let deps = dylib_closure_with(&bins, read).unwrap();
            assert!(
                deps.iter().any(|d| d.leaf == "libLLVM.dylib"),
                "{bins:?}: {deps:?}"
            );
        }
    }

    /// The names a dylib gets in the fingerprint do not depend on the order the
    /// closure found them in. One dylib reached by two install names is named by the smaller.
    #[test]
    fn dep_names_do_not_depend_on_closure_order() {
        let td = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(td.path()).unwrap();
        let sysroot = root.join("tc");
        let lib = root.join("opt/libfoo.1.dylib");
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&sysroot).unwrap();
        std::fs::write(&lib, b"foo").unwrap();
        let dep = |leaf: &str| Dep {
            leaf: leaf.into(),
            path: lib.clone(),
            canon: lib.clone(),
        };
        let names = |closure: Vec<Dep>| {
            let mut entries = Vec::new();
            add_deps(&mut entries, closure, &sysroot);
            entries
        };
        let a = names(vec![dep("libfoo.dylib"), dep("libfoo.1.dylib")]);
        let b = names(vec![dep("libfoo.1.dylib"), dep("libfoo.dylib")]);
        assert_eq!(a, b);
        assert_eq!(a, [("deps/libfoo.1.dylib".to_string(), lib.clone())]);
    }

    /// Two different dylibs with the same leaf name hash in content order, not in
    /// the order of their local paths, so two machines that put them at other paths agree.
    #[test]
    fn fingerprint_of_same_named_deps_ignores_their_paths() {
        let td = tempfile::tempdir().unwrap();
        let a = td.path().join("a/libfoo.dylib");
        let b = td.path().join("b/libfoo.dylib");
        for (p, bytes) in [(&a, b"one".as_slice()), (&b, b"two".as_slice())] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        let hc = HashCache::new();
        let fp = |first: &Path, second: &Path| {
            let files = Files {
                entries: vec![
                    ("deps/libfoo.dylib".into(), first.to_path_buf()),
                    ("deps/libfoo.dylib".into(), second.to_path_buf()),
                ],
                link: Vec::new(),
                deps: Vec::new(),
            };
            fingerprint_of(&["rustc 1.0.0".to_string()], &files, &[0; 32], &hc).unwrap()
        };
        assert_eq!(fp(&a, &b), fp(&b, &a));
    }

    /// A directory loop in a toolchain is an error, never content silently left
    /// out of its identity; a deep tree is walked whole.
    #[cfg(unix)]
    #[test]
    fn walk_errors_on_a_loop_and_walks_deep_trees() {
        let td = tempfile::tempdir().unwrap();
        let mut deep = td.path().join("deep");
        for i in 0..20 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("f"), b"").unwrap();
        let mut out = Vec::new();
        walk(&td.path().join("deep"), "deep", false, &mut out).unwrap();
        assert_eq!(out.len(), 1, "{out:?}");
        let looped = td.path().join("loop");
        std::fs::create_dir_all(looped.join("a")).unwrap();
        crate::sys::fs::symlink("..", looped.join("a/up")).unwrap();
        let e = walk(&looped, "loop", false, &mut Vec::new()).unwrap_err();
        assert!(e.to_string().contains("loop"), "{e}");
    }

    /// A toolchain updated in place while it is being identified (here: right
    /// after its `-vV`) is not memoized with the old `-vV` under the new files' snapshot.
    #[cfg(unix)]
    #[test]
    fn update_during_identification_is_not_memoized_stale() {
        use crate::sys::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (script, _sysroot, _log, env) = fake(dir.path());
        let v2 = dir.path().join("v2");
        let tmp = dir.path().join("tmp");
        std::fs::write(
            &v2,
            r#"#!/bin/sh
if [ "$1" = "-vV" ]; then
  printf 'rustc 2.0.0\nbinary: rustc\nhost: fake-host\nrelease: 2.0.0\n'
else
  cd "${0%/*}/.." && pwd
fi
"#,
        )
        .unwrap();
        // The first `-vV` answers 1.0.0, then replaces this rustc with one answering 2.0.0.
        let v1 = r#"#!/bin/sh
if [ "$1" = "-vV" ]; then
  printf 'rustc 1.0.0\nbinary: rustc\nhost: fake-host\nrelease: 1.0.0\n'
  cp "V2" "TMP" && chmod 755 "TMP" && mv "TMP" "$0"
else
  cd "${0%/*}/.." && pwd
fi
"#
        .replace("V2", &v2.display().to_string())
        .replace("TMP", &tmp.display().to_string());
        std::fs::write(&script, v1).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Run through a proxy, as rustup's: the memo key (the proxy) does not change.
        let proxy = dir.path().join("proxy/rustc");
        std::fs::create_dir_all(proxy.parent().unwrap()).unwrap();
        std::fs::write(
            &proxy,
            format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", script.display()),
        )
        .unwrap();
        std::fs::set_permissions(&proxy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let c = ToolchainCache::new();
        let tools = [proxy];
        c.get(&tools, &env, dir.path()).unwrap();
        // Whatever the first answer was, the memo now describes the 2.0.0 on disk.
        assert_eq!(c.get(&tools, &env, dir.path()).unwrap().release, "2.0.0");
    }

    /// The ELF reader on a real ELF file: the test binary itself (Linux).
    #[cfg(target_os = "linux")]
    #[test]
    fn elf_dynamic_reads_a_real_binary() {
        let exe = std::env::current_exe().unwrap();
        let d = elf_dynamic(&exe).unwrap();
        assert!(d.needed.iter().any(|n| n.starts_with("libc.so")), "{d:?}");
        let files = elf_closure_with(&[exe], elf_dynamic, &lib_dirs()).unwrap();
        assert!(files.iter().all(|d| !is_c_runtime(&d.leaf)), "{files:?}");
    }

    /// The dylib closure read from Mach-O load commands with `object` is the file set
    /// `otool -l` gives (macOS; the toolchain on PATH).
    #[cfg(target_os = "macos")]
    #[test]
    fn closure_via_object_matches_otool() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let tc = ToolchainCache::new()
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let files =
            toolchain_files(&tc.sysroot, &tc.host, &[tc.sysroot.join("bin/rustc")]).unwrap();
        // The machine code `toolchain_files` reads the closure of.
        let bins: Vec<PathBuf> = files
            .entries
            .iter()
            .filter(|(n, p)| {
                !n.starts_with("deps/")
                    && p.is_file()
                    && (n.starts_with("bin/") || n.ends_with(".dylib") || n.contains("/bin/"))
            })
            .map(|(_, p)| p.clone())
            .collect();
        assert!(bins.len() >= 2, "{bins:?}");
        let set = |deps: Vec<Dep>| {
            deps.into_iter()
                .map(|d| (d.leaf, d.path, d.canon))
                .collect::<std::collections::BTreeSet<_>>()
        };
        let via_object = set(dylib_closure(&bins).unwrap());
        let via_otool = set(dylib_closure_with(&bins, otool_load_commands).unwrap());
        assert!(!via_object.is_empty());
        assert_eq!(via_object, via_otool);
    }

    /// The load commands as M1 read them, by parsing `otool -l` text: what
    /// [`load_commands`] must agree with.
    #[cfg(target_os = "macos")]
    fn otool_load_commands(file: &Path) -> std::io::Result<(Vec<String>, Vec<String>)> {
        let out = Command::new("otool")
            .arg("-l")
            .arg(file)
            .stdin(std::process::Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "otool -l {} failed: {}",
                file.display(),
                out.status
            )));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut loads = Vec::new();
        let mut rpaths = Vec::new();
        let mut cmd = "";
        for line in text.lines() {
            let line = line.trim();
            if line.ends_with("is not an object file") {
                return Ok((Vec::new(), Vec::new()));
            }
            let value = |rest: &str| match rest.rfind(" (offset ") {
                Some(i) => rest[..i].to_string(),
                None => rest.to_string(),
            };
            if let Some(c) = line.strip_prefix("cmd ") {
                cmd = c.trim();
            } else if let Some(rest) = line.strip_prefix("name ") {
                match cmd {
                    "LC_LOAD_DYLIB"
                    | "LC_REEXPORT_DYLIB"
                    | "LC_LAZY_LOAD_DYLIB"
                    | "LC_LOAD_UPWARD_DYLIB"
                    | "LC_LOAD_WEAK_DYLIB" => loads.push(value(rest)),
                    _ => {}
                }
            } else if let Some(rest) = line.strip_prefix("path ")
                && cmd == "LC_RPATH"
            {
                rpaths.push(value(rest));
            }
        }
        Ok((loads, rpaths))
    }

    /// A source tree under the fake sysroot: `lib/rustlib/src/rust` with two files.
    fn add_rust_src(sysroot: &Path) -> PathBuf {
        let src = sysroot.join("lib/rustlib/src/rust");
        std::fs::create_dir_all(src.join("library/std/src")).unwrap();
        std::fs::write(src.join("library/std/src/lib.rs"), b"//! std\n").unwrap();
        std::fs::write(src.join("library/std/src/fs.rs"), b"pub fn read() {}\n").unwrap();
        src
    }

    /// Adds to the fake toolchain at `sysroot` what rustup's llvm-tools, rust-docs and rustfmt
    /// components and another target's std install, with rustup's records of them.
    fn add_unread_components(sysroot: &Path) {
        let put = |rel: &str, bytes: &[u8]| {
            let p = sysroot.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        let llvm_tools = [
            "lib/rustlib/fake-host/bin/llvm-ar",
            "lib/rustlib/fake-host/bin/llc",
            "lib/rustlib/fake-host/lib/libLLVM.dylib",
        ];
        for f in llvm_tools {
            put(f, f.as_bytes());
        }
        let record = |files: &[&str]| {
            files
                .iter()
                .map(|f| format!("file:{f}\n"))
                .collect::<String>()
        };
        put(
            "lib/rustlib/manifest-llvm-tools-preview-fake-host",
            record(&llvm_tools).as_bytes(),
        );
        put("share/doc/rust/html/std/index.html", b"docs");
        put(
            "lib/rustlib/manifest-rust-docs-fake-host",
            record(&["share/doc/rust/html/std/index.html"]).as_bytes(),
        );
        put("bin/rustfmt", b"rustfmt");
        put("bin/cargo-fmt", b"cargo-fmt");
        put(
            "lib/rustlib/wasm32-unknown-unknown/lib/libstd-w.rlib",
            b"wasm std",
        );
        put(
            "lib/rustlib/components",
            b"rustc-fake-host\nrust-std-fake-host\nllvm-tools-preview-fake-host\n\
              rust-docs-fake-host\nrustfmt-preview-fake-host\nrust-std-wasm32-unknown-unknown\n",
        );
    }

    /// Two installs of one release with a commit hash that differ in everything that leaves
    /// rustc's output alone have one fingerprint, cross base and host std identity: install path
    /// and toolchain name, file times, rustup's records, the docs, rustfmt, cargo and clippy,
    /// llvm-tools, the linker pieces, other targets' std, and rust-src and rustc-dev's sources
    /// (which the wrapper remaps). A different rustc, driver or host std splits them; a
    /// different linker piece changes only what a link keys; without a commit hash the source
    /// trees count.
    #[cfg(unix)]
    #[test]
    fn variations_that_leave_output_alone_leave_the_identity_alone() {
        let dir = tempfile::tempdir().unwrap();
        let commit = Some("20ddd01716a87c0fcf06ae4752d85a4abc15bcdf");
        let toolchains = dir.path().join(".rustup/toolchains");
        let (a, _, env) = fake_at(&toolchains.join("1.0.0-fake-host"), commit);
        let b_root = dir
            .path()
            .join("elsewhere/.rustup/toolchains/stable-fake-host");
        let (b, _, _) = fake_at(&b_root, commit);
        add_unread_components(&b_root);
        let put = |rel: &str, bytes: &[u8]| {
            let p = b_root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        };
        put("lib/rustlib/fake-host/bin/rust-objcopy", b"objcopy2");
        put("lib/rustlib/fake-host/bin/rust-lld", b"lld");
        put("lib/rustlib/fake-host/bin/gcc-ld/ld.lld", b"ld.lld");
        add_rust_src(&b_root);
        put(
            "lib/rustlib/rustc-src/rust/compiler/rustc/src/main.rs",
            b"fn main() {}",
        );
        put("bin/clippy-driver", b"clippy");
        put("bin/cargo", b"cargo");
        touch(&b_root.join("lib/rustlib/fake-host/lib/libstd.rlib"));
        touch(&b_root.join("lib/librustc_driver-fake.dylib"));
        let hc = HashCache::new();
        let get = |rustc: &Path| {
            ToolchainCache::new()
                .get(&[rustc.to_path_buf()], &env, dir.path())
                .unwrap()
        };
        let (ta, tb) = (get(&a), get(&b));
        assert_ne!(ta.sysroot, tb.sysroot);
        assert_eq!(ta.fingerprint, tb.fingerprint);
        assert_eq!(ta.cross_base, tb.cross_base);
        let identity = |tc: &Toolchain| target_identity(tc, "fake-host", &hc).unwrap();
        assert!(identity(&ta).is_some());
        assert_eq!(identity(&ta), identity(&tb));
        assert_ne!(ta.link_tools, tb.link_tools, "the linker pieces differ");

        // What rustc runs or reads splits them.
        let changed = |commit: Option<&str>, change: &dyn Fn(&Path)| {
            let d = tempfile::tempdir().unwrap();
            let root = d.path().join("tc");
            let (c, _, _) = fake_at(&root, commit);
            change(&root);
            ToolchainCache::new().get(&[c], &env, d.path()).unwrap()
        };
        let append = |root: &Path, rel: &str| {
            let p = root.join(rel);
            let mut bytes = std::fs::read(&p).unwrap();
            bytes.extend_from_slice(b"\n");
            std::fs::write(&p, bytes).unwrap();
        };
        assert_eq!(changed(commit, &|_| {}).fingerprint, ta.fingerprint);
        for rel in [
            "bin/rustc",
            "lib/librustc_driver-fake.dylib",
            "lib/rustlib/fake-host/lib/libstd.rlib",
        ] {
            let tc = changed(commit, &|r| append(r, rel));
            assert_ne!(tc.fingerprint, ta.fingerprint, "{rel}");
        }
        let other_std = changed(commit, &|r| {
            append(r, "lib/rustlib/fake-host/lib/libstd.rlib")
        });
        assert_ne!(identity(&other_std), identity(&ta));
        let extra_lib = changed(commit, &|r| {
            std::fs::write(r.join("lib/rustlib/fake-host/lib/librustc_x.rlib"), b"x").unwrap();
        });
        assert_ne!(extra_lib.fingerprint, ta.fingerprint);
        assert_ne!(identity(&extra_lib), identity(&ta));
        // A stray file of llvm-tools' names that rustup did not record is a linker piece.
        let stray = changed(commit, &|r| {
            std::fs::write(r.join("lib/rustlib/fake-host/bin/llvm-nm"), b"stray").unwrap();
        });
        assert_eq!(stray.fingerprint, ta.fingerprint);
        assert_ne!(stray.link_tools, ta.link_tools);
        // Without a commit hash nothing remaps the sources: they count.
        let plain = changed(None, &|_| {});
        let with_src = changed(None, &|r| {
            add_rust_src(r);
        });
        assert_ne!(with_src.fingerprint, plain.fingerprint);
        assert_ne!(with_src.cross_base, plain.cross_base);
    }

    /// The fingerprint covers the Rust source trees' contents; while their stat
    /// listing is unchanged no source file is read again, even when the rest of the toolchain
    /// is recomputed.
    #[cfg(unix)]
    #[test]
    fn fingerprint_covers_rust_src_contents() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let without = ToolchainCache::new()
            .get(std::slice::from_ref(&script), &env, dir.path())
            .unwrap()
            .fingerprint;
        let src = add_rust_src(&sysroot);
        let c = ToolchainCache::new();
        let tools = [script];
        let fp = || c.get(&tools, &env, dir.path()).unwrap().fingerprint;
        let pristine = fp();
        assert_ne!(
            pristine, without,
            "a present tree differs from an absent one"
        );
        assert_eq!(fp(), pristine);
        assert_eq!(c.src_digests.load(Ordering::SeqCst), 1);
        // The std lib changes: the toolchain is recomputed, the source trees are not re-read.
        std::fs::write(
            sysroot.join("lib/rustlib/fake-host/lib/libstd.rlib"),
            b"std2",
        )
        .unwrap();
        let std2 = fp();
        assert_ne!(std2, pristine);
        assert_eq!(c.src_digests.load(Ordering::SeqCst), 1);
        // One edited source file: a new fingerprint once the trees are walked again (until
        // then, within `SRC_RECHECK` of the last walk, the memo stands; held here, so that does
        // not depend on how fast the machine runs this test).
        c.hold_sources();
        std::fs::write(src.join("library/std/src/fs.rs"), b"pub fn read() { }\n").unwrap();
        touch(&src.join("library/std/src/fs.rs"));
        assert_eq!(fp(), std2);
        c.recheck_sources();
        let edited = fp();
        assert_ne!(edited, std2);
        assert_eq!(c.src_digests.load(Ordering::SeqCst), 2);
        // A missing one too.
        std::fs::remove_file(src.join("library/std/src/fs.rs")).unwrap();
        c.recheck_sources();
        assert!(![std2, edited].contains(&fp()));
    }

    /// The source trees of a rustc with a commit hash are not part of its identity (the
    /// wrapper remaps them): they are neither read nor walked.
    #[cfg(unix)]
    #[test]
    fn remapped_sources_are_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let sysroot = dir.path().join("sysroot");
        let commit = "0123456789012345678901234567890123456789";
        let (script, _log, env) = fake_at(&sysroot, Some(commit));
        let src = add_rust_src(&sysroot);
        let c = ToolchainCache::new();
        let tools = [script];
        let before = src_walks();
        let first = c.get(&tools, &env, dir.path()).unwrap();
        std::fs::write(src.join("library/std/src/fs.rs"), b"pub fn read() { }\n").unwrap();
        c.recheck_sources();
        assert!(Arc::ptr_eq(
            &c.get(&tools, &env, dir.path()).unwrap(),
            &first
        ));
        // Another key of the same toolchain.
        let wt = &worktrees(dir.path(), 1)[0];
        assert!(Arc::ptr_eq(&c.get(&tools, &env, wt).unwrap(), &first));
        assert_eq!(src_walks() - before, 0);
        assert_eq!(c.src_digests.load(Ordering::SeqCst), 0);
    }

    /// Finder's `.DS_Store` files, which macOS writes into a toolchain's dirs when they are
    /// browsed (and rustc never reads), leave the fingerprint alone: a peer's synced toolchain
    /// was "still lacking" once one of them changed in the client's sysroot under the test.
    #[cfg(unix)]
    #[test]
    fn fingerprint_ignores_finder_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let src = add_rust_src(&sysroot);
        let tools = [script];
        let fp = || {
            ToolchainCache::new()
                .get(&tools, &env, dir.path())
                .unwrap()
                .fingerprint
        };
        let pristine = fp();
        for d in [
            sysroot.clone(),
            sysroot.join("lib/rustlib/fake-host/lib"),
            src.clone(),
            src.join("library"),
        ] {
            std::fs::write(d.join(".DS_Store"), b"Bud1 icon positions").unwrap();
        }
        assert_eq!(fp(), pristine, "a .DS_Store changed the toolchain");
        std::fs::write(src.join("library/.DS_Store"), b"Bud1 other view").unwrap();
        assert_eq!(fp(), pristine, "a .DS_Store changed the toolchain");
    }

    /// Byte-identical source trees at different paths (and with other mtimes)
    /// digest alike, as pristine installs on two machines do.
    #[cfg(unix)]
    #[test]
    fn rust_src_digest_ignores_path_and_times() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("elsewhere/b");
        add_rust_src(&a);
        std::fs::create_dir_all(&b).unwrap();
        let status = Command::new("cp")
            .arg("-R")
            .arg(a.join("lib"))
            .arg(b.join("lib"))
            .status()
            .unwrap();
        assert!(status.success());
        touch(&b.join("lib/rustlib/src/rust/library/std/src/lib.rs"));
        let hc = HashCache::new();
        let digest = |s: &Path| src_digest(&SrcTrees::of(s).unwrap(), &hc).unwrap();
        assert_eq!(digest(&a), digest(&b));
        let absent = dir.path().join("none");
        assert_ne!(digest(&a), digest(&absent));
        assert_eq!(digest(&absent), digest(&dir.path().join("none2")));
    }

    #[test]
    fn target_cfg_parsed_from_print_cfg() {
        let text = "debug_assertions\npanic=\"unwind\"\ntarget_env=\"gnu\"\n\
                    target_family=\"unix\"\ntarget_os=\"linux\"\ntarget_vendor=\"unknown\"\n";
        let c = TargetCfg::parse(text).unwrap();
        assert_eq!(
            (c.os.as_str(), c.family.as_str(), c.env.as_str()),
            ("linux", "unix", "gnu")
        );
        assert!(!c.is_apple());
        assert_eq!(TargetCfg::parse("unix\n"), None);
    }

    /// `rustc --print file-names` per crate type: the text around the probe's crate name; no
    /// line (a crate type the target drops) is `None`; anything else is not understood.
    #[test]
    fn output_names_parsed_from_print_file_names() {
        assert_eq!(names_from("mmrc_probe.elf\n"), Ok(Some(("", ".elf"))));
        assert_eq!(names_from("libmmrc_probe.so\n"), Ok(Some(("lib", ".so"))));
        assert_eq!(names_from(""), Ok(None));
        assert!(names_from("a\nb\n").is_err());
        assert!(names_from("other.so\n").is_err());
    }

    /// The real toolchain's host cfg, memoized per fingerprint and target.
    #[test]
    fn target_cfg_of_the_host() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let tcs = ToolchainCache::new();
        let tc = tcs
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let cfg = |t: &str| tcs.target_cfg(&tc, t, &env, cwd.path());
        let c = cfg(&tc.host).unwrap();
        assert_eq!(c.os, std::env::consts::OS);
        assert_eq!(c.is_apple(), cfg!(target_vendor = "apple"));
        assert!(Arc::ptr_eq(&c, &cfg(&tc.host).unwrap()));
        assert!(cfg("no-such-target").is_err());
        // The link names rustc gives the host's outputs.
        let (lib, dll, staticlib) = if cfg!(target_vendor = "apple") {
            ("lib", ".dylib", ".a")
        } else if cfg!(target_env = "msvc") {
            ("", ".dll", ".lib")
        } else if cfg!(windows) {
            ("lib", ".dll", ".a")
        } else {
            ("lib", ".so", ".a")
        };
        assert_eq!(
            c.names,
            Some(OutputNames {
                exe: Some(std::env::consts::EXE_SUFFIX.into()),
                dll: Some((lib.into(), dll.into())),
                staticlib: Some((lib.into(), staticlib.into())),
            })
        );
    }

    /// A fake toolchain under `dir` whose `bin/rustc` answers `--print cfg` (slowly, so
    /// concurrent asks overlap) and `--print file-names`, logging each run to `<dir>/log`.
    #[cfg(unix)]
    fn fake_cfg_toolchain(dir: &Path) -> (Toolchain, PathBuf) {
        use crate::sys::fs::PermissionsExt;
        let sysroot = dir.join("sysroot");
        std::fs::create_dir_all(sysroot.join("bin")).unwrap();
        let script = sysroot.join("bin/rustc");
        std::fs::write(
            &script,
            "#!/bin/sh\necho x >> \"${0%/*}/../../log\"\ncase \"$*\" in\n\
             *'--print cfg'*) /bin/sleep 0.3; echo 'target_os=\"fakeos\"';;\n\
             *'--crate-type bin'*) echo mmrc_probe;;\n\
             *'--crate-type cdylib'*) echo libmmrc_probe.so;;\n\
             *) echo libmmrc_probe.a;;\nesac\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tc = Toolchain {
            fingerprint: [9; 32],
            cross_base: [0; 32],
            link_tools: [0; 32],
            host: "fake-host".into(),
            release: "1.0.0".into(),
            commit: String::new(),
            sysroot,
        };
        (tc, dir.join("log"))
    }

    /// Concurrent misses for a target's cfg ask rustc once (one `--print cfg`,
    /// three `--print file-names`), and the answer is this cache's, not the process's.
    #[cfg(unix)]
    #[test]
    fn target_cfg_misses_ask_rustc_once() {
        let dir = tempfile::tempdir().unwrap();
        let (tc, log) = fake_cfg_toolchain(dir.path());
        let c = ToolchainCache::new();
        let cfgs: Vec<Arc<TargetCfg>> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| c.target_cfg(&tc, "fake-host", &[], dir.path()).unwrap()))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(cfgs.iter().all(|x| Arc::ptr_eq(x, &cfgs[0])));
        assert_eq!(cfgs[0].os, "fakeos");
        assert_eq!(
            cfgs[0].names,
            Some(OutputNames {
                exe: Some(String::new()),
                dll: Some(("lib".into(), ".so".into())),
                staticlib: Some(("lib".into(), ".a".into())),
            })
        );
        assert_eq!(invocations(&log), 4);
        // Another cache asks again: nothing is shared through a process-global memo.
        ToolchainCache::new()
            .target_cfg(&tc, "fake-host", &[], dir.path())
            .unwrap();
        assert_eq!(invocations(&log), 8);
    }

    /// A custom target, as a spec file or by a name `RUST_TARGET_PATH` or the
    /// cwd resolves, is understood with the compile's `RUST_TARGET_PATH` and cwd, on a stable
    /// rustc too (whose env has no `RUSTC_BOOTSTRAP`), and asked about every time (its spec
    /// may change). A name nothing resolves is an error.
    #[cfg(unix)]
    #[test]
    fn target_cfg_of_custom_targets() {
        let mut env: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| k != "RUST_TARGET_PATH" && k != "RUSTC_BOOTSTRAP")
            .collect();
        let tcs = ToolchainCache::new();
        let tc = tcs
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let host = tcs.target_cfg(&tc, &tc.host, &env, Path::new("/")).unwrap();
        let out = Command::new(tc.sysroot.join("bin/rustc"))
            .args(["-Zunstable-options", "--print", "target-spec-json"])
            .args(["--target", &tc.host])
            .env("RUSTC_BOOTSTRAP", "1")
            .output()
            .unwrap();
        assert!(out.status.success());
        let dir = tempfile::tempdir().unwrap();
        let (specs, cwd, elsewhere) = (
            dir.path().join("specs"),
            dir.path().join("cwd"),
            dir.path().join("elsewhere"),
        );
        for d in [&specs, &cwd, &elsewhere] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(specs.join("my-board.json"), &out.stdout).unwrap();
        std::fs::write(cwd.join("my-board.json"), &out.stdout).unwrap();
        let same_as_host = |c: &TargetCfg| {
            assert_eq!(
                (&c.os, &c.family, &c.env, &c.names),
                (&host.os, &host.family, &host.env, &host.names)
            );
        };
        // A spec file, by its path.
        let file = specs.join("my-board.json");
        let file = file.to_str().unwrap();
        let a = tcs.target_cfg(&tc, file, &env, &elsewhere).unwrap();
        same_as_host(&a);
        assert!(!Arc::ptr_eq(
            &a,
            &tcs.target_cfg(&tc, file, &env, &elsewhere).unwrap()
        ));
        // By name, in the cwd (no `RUST_TARGET_PATH`).
        same_as_host(&tcs.target_cfg(&tc, "my-board", &env, &cwd).unwrap());
        assert!(tcs.target_cfg(&tc, "my-board", &env, &elsewhere).is_err());
        // By name, on `RUST_TARGET_PATH` (relative to the cwd).
        env.push(("RUST_TARGET_PATH".into(), "../specs".into()));
        let b = tcs.target_cfg(&tc, "my-board", &env, &elsewhere).unwrap();
        same_as_host(&b);
        assert!(!Arc::ptr_eq(
            &b,
            &tcs.target_cfg(&tc, "my-board", &env, &elsewhere).unwrap()
        ));
    }

    /// The memo snapshot sees the driver, `rustlib/<host>/bin` files and each dep source,
    /// including a dep whose symlink now points at other bytes of the same size and mtime.
    #[cfg(unix)]
    #[test]
    fn snapshot_sees_driver_and_deps_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (_script, sysroot, _log, _env) = fake(dir.path());
        let dep = dir.path().join("libdep.1.0.dylib");
        std::fs::write(&dep, b"dep1").unwrap();
        let link = dir.path().join("libdep.1.dylib");
        crate::sys::fs::symlink(&dep, &link).unwrap();
        let deps = [link.clone()];
        let snap = || snapshot(&sysroot, "fake-host", &deps).unwrap();
        let mut seen = vec![snap()];
        for p in [
            sysroot.join("lib/librustc_driver-fake.dylib"),
            sysroot.join("lib/rustlib/fake-host/bin/rust-objcopy"),
            dep.clone(),
        ] {
            touch(&p);
            let now = snap();
            assert!(!seen.contains(&now), "{} not seen", p.display());
            seen.push(now);
        }
        // Another rustc of the same size and mtime.
        let rustc = sysroot.join("bin/rustc");
        let m = std::fs::metadata(&rustc).unwrap();
        let other = sysroot.join("bin/other");
        std::fs::write(&other, vec![b'x'; m.len() as usize]).unwrap();
        let f = std::fs::File::options().write(true).open(&other).unwrap();
        f.set_modified(m.modified().unwrap()).unwrap();
        std::fs::rename(&other, &rustc).unwrap();
        let now = snap();
        assert!(!seen.contains(&now), "replaced rustc not seen");
        seen.push(now);
        // Retarget the dep symlink to a same-size, same-mtime file elsewhere.
        let dep2 = dir.path().join("libdep.1.1.dylib");
        std::fs::write(&dep2, b"dep2").unwrap();
        let m = std::fs::metadata(&dep).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&dep2)
            .unwrap()
            .set_modified(m)
            .unwrap();
        std::fs::remove_file(&link).unwrap();
        crate::sys::fs::symlink(&dep2, &link).unwrap();
        let now = snap();
        assert!(!seen.contains(&now), "retargeted dep not seen");
        seen.push(now);
        // A dep that disappears.
        std::fs::remove_file(&link).unwrap();
        assert!(!seen.contains(&snap()));
    }

    /// The memo re-validates when the driver changes.
    #[cfg(unix)]
    #[test]
    fn memo_revalidates_when_driver_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, log, env) = fake(dir.path());
        let c = ToolchainCache::new();
        let tools = [script];
        let a = c.get(&tools, &env, dir.path()).unwrap();
        let n = invocations(&log);
        std::fs::write(sysroot.join("lib/librustc_driver-fake.dylib"), b"drv22").unwrap();
        let b = c.get(&tools, &env, dir.path()).unwrap();
        assert!(invocations(&log) > n);
        assert_ne!(a.fingerprint, b.fingerprint);
    }

    /// Concurrent misses on one cache compute the toolchain once.
    #[cfg(unix)]
    #[test]
    fn concurrent_misses_compute_once() {
        let dir = tempfile::tempdir().unwrap();
        let (script, _sysroot, log, env) = fake(dir.path());
        let c = ToolchainCache::new();
        let tools = [script];
        let fps: Vec<Digest> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| c.get(&tools, &env, dir.path()).unwrap().fingerprint))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(fps.iter().all(|f| *f == fps[0]));
        assert_eq!(invocations(&log), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_rustup_home_is_known_through_a_link() {
        let td = tempfile::tempdir().unwrap();
        let (home, link) = (td.path().join("home"), td.path().join("link"));
        std::fs::create_dir(&home).unwrap();
        crate::sys::fs::symlink(&home, &link).unwrap();
        assert!(same_dir(&link, &home) && same_dir(&home, &home));
        assert!(!same_dir(td.path(), &home) && !same_dir(Path::new(""), &home));
        let gone = td.path().join("gone");
        assert!(same_dir(&gone, &gone) && !same_dir(&gone, &home));
    }

    #[test]
    fn origin_of_synthetic_paths() {
        let o = |s: &str| origin_at(&Path::new(s).join("bin/rustc"), Path::new(s));
        let brew = |f: &str, v: &str| ToolchainOrigin::Homebrew {
            formula: f.into(),
            version: v.into(),
        };
        assert_eq!(
            o("/opt/homebrew/Cellar/rust/1.99.0"),
            brew("rust", "1.99.0")
        );
        assert_eq!(
            o("/usr/local/Cellar/rust/1.88.0_1"),
            brew("rust", "1.88.0_1")
        );
        assert_eq!(
            o("/home/linuxbrew/.linuxbrew/Cellar/rust/1.90.0"),
            brew("rust", "1.90.0")
        );
        let rustup = |t: &str| ToolchainOrigin::Rustup {
            toolchain: t.into(),
        };
        assert_eq!(
            o("/Users/someone/.rustup/toolchains/1.100.1-aarch64-apple-darwin"),
            rustup("1.100.1-aarch64-apple-darwin")
        );
        assert_eq!(
            o("/Users/someone/.rustup/toolchains/stable-aarch64-apple-darwin"),
            rustup("stable-aarch64-apple-darwin")
        );
        // A custom RUSTUP_HOME is recognized by rustup's settings file.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("rustup-home");
        let tc = home.join("toolchains/1.100.1-aarch64-apple-darwin");
        std::fs::create_dir_all(&tc).unwrap();
        assert_eq!(
            origin_at(&tc.join("bin/rustc"), &tc),
            ToolchainOrigin::Other
        );
        std::fs::write(home.join("settings.toml"), "version = \"12\"\n").unwrap();
        assert_eq!(
            origin_at(&tc.join("bin/rustc"), &tc),
            rustup("1.100.1-aarch64-apple-darwin")
        );
        // Anything else.
        assert_eq!(o("/usr/local"), ToolchainOrigin::Other);
        assert_eq!(o("/opt/rust/toolchains/x"), ToolchainOrigin::Other);
        assert_eq!(o("/"), ToolchainOrigin::Other);
        // The sysroot wins; a symlinked rustc into a keg is the fallback.
        let keg = dir.path().join("Cellar/rust/1.2.3");
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        std::fs::write(keg.join("bin/rustc"), b"").unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        crate::sys::fs::symlink(keg.join("bin/rustc"), dir.path().join("bin/rustc")).unwrap();
        assert_eq!(
            origin_at(&dir.path().join("bin/rustc"), Path::new("/nowhere")),
            brew("rust", "1.2.3")
        );
        // Display names it for status and doctor.
        assert_eq!(brew("rust", "1.99.0").to_string(), "homebrew rust 1.99.0");
        assert_eq!(rustup("stable").to_string(), "rustup stable");
        assert_eq!(ToolchainOrigin::Other.to_string(), "other");
    }

    /// A toolchain other machines can't install is named by where it came from, and its fix
    /// is one command on the machine that has it: `mmrc setup` for a Homebrew keg, rustup's
    /// installer for anything else. A rustup toolchain is none.
    #[cfg(unix)]
    #[test]
    fn local_only_names_the_machine_and_one_fix() {
        let of = |o: ToolchainOrigin, sysroot: &str| {
            LocalOnly::from_origin(&o, Path::new(sysroot), "1.100.1")
        };
        let rustup = ToolchainOrigin::Rustup {
            toolchain: "1.100.1-aarch64-apple-darwin".into(),
        };
        assert_eq!(of(rustup, "/u/.rustup/toolchains/1.100.1"), None);
        let brew = ToolchainOrigin::Homebrew {
            formula: "rust".into(),
            version: "1.100.1_1".into(),
        };
        let b = of(brew, "/opt/homebrew/Cellar/rust/1.100.1_1").unwrap();
        assert_eq!(
            format!("{}: {}", b.text("studio"), b.fix("studio")),
            "studio builds with Homebrew rust 1.100.1, which other machines cannot install: \
             run `mmrc setup` on studio to switch it to rustup's 1.100.1"
        );
        let other = |s: &str| of(ToolchainOrigin::Other, s).unwrap();
        assert_eq!(
            other("/nix/store/abc-rustc-1.100.1").what,
            "nix's rust 1.100.1"
        );
        assert_eq!(other("/usr").what, "the distribution's rust 1.100.1");
        let custom = other("/opt/rust");
        assert_eq!(custom.what, "a rust 1.100.1 not from rustup");
        assert!(!custom.homebrew);
        assert_eq!(
            custom.text("box"),
            "box builds with a rust 1.100.1 not from rustup, which other machines cannot \
             install: it compiles its own work and still serves others"
        );
        let fix = custom.fix("box");
        assert!(fix.starts_with("on box, install rustup with 1.100.1 as the default"));
        assert!(fix.contains("--default-toolchain 1.100.1"), "{fix}");
        assert!(fix.ends_with("run `mmrc setup`"), "{fix}");
    }

    /// The origin of the rustc on PATH matches its sysroot's layout, wherever it came from:
    /// a Homebrew keg is named by formula and version, anything else is never called a keg.
    #[cfg(unix)]
    #[test]
    fn origin_of_local_rustc_matches_its_layout() {
        let env: Vec<(String, String)> = std::env::vars().collect();
        let tc = ToolchainCache::new()
            .get(&[PathBuf::from("rustc")], &env, Path::new("."))
            .unwrap();
        let o = origin(&tc);
        let keg = |p: &Path| {
            let parent = p.parent()?;
            if parent.parent()?.file_name()? != "Cellar" {
                return None;
            }
            Some(ToolchainOrigin::Homebrew {
                formula: parent.file_name()?.to_string_lossy().into_owned(),
                version: p.file_name()?.to_string_lossy().into_owned(),
            })
        };
        let canon = std::fs::canonicalize(&tc.sysroot).unwrap();
        match keg(&tc.sysroot).or_else(|| keg(&canon)) {
            Some(want) => {
                let ToolchainOrigin::Homebrew { version, .. } = &want else {
                    unreachable!()
                };
                assert!(
                    version.starts_with(&tc.release),
                    "{version} vs {}",
                    tc.release
                );
                assert_eq!(o, want);
                // The sysroot wins over where the rustc was run from.
                assert_eq!(
                    origin_at(Path::new("/nowhere/bin/rustc"), &tc.sysroot),
                    want
                );
            }
            None => assert!(
                !matches!(o, ToolchainOrigin::Homebrew { .. }),
                "{o} for {}",
                tc.sysroot.display()
            ),
        }
    }

    /// Homebrew's own layout. `<prefix>/opt/<formula>` links to
    /// `../Cellar/<formula>/<version>` and `<prefix>/bin/rustc` into the keg, so a sysroot
    /// reported through `opt/` still names the keg.
    #[cfg(unix)]
    #[test]
    fn origin_of_homebrew_opt_layout() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path();
        let keg = prefix.join("Cellar/rust/1.0");
        std::fs::create_dir_all(keg.join("bin")).unwrap();
        std::fs::write(keg.join("bin/rustc"), b"").unwrap();
        std::fs::create_dir_all(prefix.join("opt")).unwrap();
        crate::sys::fs::symlink("../Cellar/rust/1.0", prefix.join("opt/rust")).unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        crate::sys::fs::symlink("../Cellar/rust/1.0/bin/rustc", prefix.join("bin/rustc")).unwrap();
        let want = ToolchainOrigin::Homebrew {
            formula: "rust".into(),
            version: "1.0".into(),
        };
        let opt = prefix.join("opt/rust");
        assert_eq!(origin_at(&opt.join("bin/rustc"), &opt), want);
        assert_eq!(origin_at(&prefix.join("bin/rustc"), &opt), want);
        assert_eq!(
            origin_at(&prefix.join("bin/rustc"), Path::new("/nowhere")),
            want
        );
    }

    /// `n` dirs `<dir>/wt<i>`, each with a `rust-toolchain.toml`: worktrees of a repo pinning
    /// its toolchain, one memo key each when `RUSTUP_TOOLCHAIN` is unset (non-rustup Rust).
    fn worktrees(dir: &Path, n: usize) -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let d = dir.join(format!("wt{i}"));
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
                d
            })
            .collect()
    }

    fn src_walks() -> usize {
        SRC_WALKS.with(std::cell::Cell::get)
    }

    /// Keys resolving to one sysroot (worktrees pinning one toolchain) share one answer,
    /// and its source trees are walked once per `SRC_RECHECK` for all of them, not once per
    /// key.
    #[cfg(unix)]
    #[test]
    fn keys_of_one_sysroot_share_the_answer_and_the_walks() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        add_rust_src(&sysroot);
        let wts = worktrees(dir.path(), 6);
        let c = ToolchainCache::new();
        let tools = [script];
        let first = c.get(&tools, &env, &wts[0]).unwrap();
        for w in &wts[1..] {
            let tc = c.get(&tools, &env, w).unwrap();
            assert!(Arc::ptr_eq(&tc, &first), "{} computed again", w.display());
        }
        c.recheck_sources();
        let before = src_walks();
        for w in &wts {
            assert!(Arc::ptr_eq(&c.get(&tools, &env, w).unwrap(), &first));
        }
        assert_eq!(
            src_walks() - before,
            1,
            "one walk for the sysroot, not one per key"
        );
        assert_eq!(c.src_digests.load(Ordering::SeqCst), 1);
    }

    /// The memo is bounded: past its cap (16 here, `MEMO_CAP` in use) the least
    /// recently used keys go, and the key just used stays.
    #[cfg(unix)]
    #[test]
    fn memo_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let (script, _sysroot, log, env) = fake(dir.path());
        let cap = 16;
        let wts = worktrees(dir.path(), cap + 4);
        let c = ToolchainCache {
            memo_cap: Some(cap),
            ..ToolchainCache::default()
        };
        let tools = [script];
        for w in &wts {
            c.get(&tools, &env, w).unwrap();
        }
        let held = c.memo.lock().unwrap().len();
        assert!(held <= cap, "{held} keys held");
        let n = invocations(&log);
        c.get(&tools, &env, wts.last().unwrap()).unwrap();
        assert_eq!(invocations(&log), n, "the last key used is still memoized");
    }

    /// A miss for one key does not wait for another key's probe (one worktree's first
    /// build does not queue behind every other's).
    #[cfg(unix)]
    #[test]
    fn misses_for_other_keys_do_not_wait() {
        use crate::sys::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (script, _sysroot, _log, env) = fake(dir.path());
        // Run from `slow`, this rustc waits for `<dir>/go`.
        let body = std::fs::read_to_string(&script).unwrap();
        let gate = "case \"$(pwd)\" in */slow) : > \"$d/../started\"; \
                    while [ ! -e \"$d/../go\" ]; do sleep 0.02; done;; esac\n";
        let body = body.replacen("echo x >>", &format!("{gate}echo x >>"), 1);
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let slow = dir.path().join("slow");
        let fast = dir.path().join("fast");
        for d in [&slow, &fast] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("rust-toolchain.toml"), "[toolchain]\n").unwrap();
        }
        let c = ToolchainCache::new();
        let tools = [script];
        std::thread::scope(|s| {
            let a = s.spawn(|| c.get(&tools, &env, &slow));
            let t = Instant::now();
            while !dir.path().join("started").exists() {
                assert!(
                    t.elapsed() < Duration::from_secs(30),
                    "slow probe never ran"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let (c, tools, env, fast) = (&c, &tools, &env, &fast);
            s.spawn(move || tx.send(c.get(tools, env, fast).map(|tc| tc.fingerprint)));
            let fast_done = rx.recv_timeout(Duration::from_secs(20));
            std::fs::write(dir.path().join("go"), "").unwrap();
            let a = a.join().unwrap().unwrap();
            let fast_fp = fast_done
                .expect("a miss for another key waited for the slow probe")
                .unwrap();
            assert_eq!(fast_fp, a.fingerprint);
        });
    }

    /// Another key's answer is taken only when a fresh probe finds the toolchain
    /// unchanged; a changed one is computed afresh, and the first key follows it.
    #[cfg(unix)]
    #[test]
    fn reuse_only_for_an_unchanged_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let (script, sysroot, _log, env) = fake(dir.path());
        let wts = worktrees(dir.path(), 2);
        let c = ToolchainCache::new();
        let tools = [script];
        let a = c.get(&tools, &env, &wts[0]).unwrap();
        std::fs::write(
            sysroot.join("lib/rustlib/fake-host/lib/libstd.rlib"),
            b"std22",
        )
        .unwrap();
        let b = c.get(&tools, &env, &wts[1]).unwrap();
        assert_ne!(a.fingerprint, b.fingerprint);
        assert_eq!(
            c.get(&tools, &env, &wts[0]).unwrap().fingerprint,
            b.fingerprint
        );
    }
}
