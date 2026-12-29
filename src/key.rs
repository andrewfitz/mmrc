//! Cache keys: deciding when two rustc invocations are the same unit.
//!
//! A key that is too loose serves wrong outputs; one that is too strict only loses sharing.
//! Where the two pull apart this module errs strict. Every value is fed to BLAKE3 tagged and
//! length-prefixed (see [`Feed`]) so different field sequences can never hash the same bytes.

use crate::Digest;
use crate::args::{CrateType, EmitKind, LibPathKind, RustcArgs};
use crate::depinfo::DepInfo;
use crate::envutil::lookup;
use crate::hashcache::HashCache;
use crate::toolchain::Toolchain;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::hash::Hash;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

/// Literal that replaces the target dir in normalized paths (manifests, stored output paths).
/// Keys hash roots as [`Token`]s and stored text keeps them as typed segments
/// ([`Roots::normalize_bytes`]), so neither confuses this text with the root.
pub const TARGET_PLACEHOLDER: &str = "@MMRC_TARGET@";
/// Literal that replaces the checkout root ("src root") the same way.
pub const SRC_PLACEHOLDER: &str = "@MMRC_SRC@";

/// What the wrapper remaps the target dir to in everything rustc embeds.
pub const REMAP_TARGET: &str = "/mmrc-target";
/// What the wrapper remaps the checkout root to in everything rustc embeds.
pub const REMAP_SRC: &str = "/mmrc-src";

/// A directory containing one of these is a target dir root: `CACHEDIR.TAG` (classic layout)
/// or `.rustc_info.json` (cargo 1.100 build-dir layout).
pub(crate) const TARGET_MARKERS: &[&str] = &["CACHEDIR.TAG", ".rustc_info.json"];

/// Host facts that affect linking, for one request environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostLinkInfo {
    /// macOS: `xcrun --show-sdk-version`. Linux: first line of `ldd --version` (the libc).
    pub sdk_version: String,
    /// macOS: `sw_vers -buildVersion`. Linux: `uname -r`.
    pub os_build: String,
}

/// Entries each of [`LinkMemo`]'s memos keeps.
const LINK_MEMO_CAP: usize = 64;

/// A map keeping its [`LINK_MEMO_CAP`] most recently used entries.
#[derive(Debug)]
struct Lru<K, V> {
    /// Key → (value, last use).
    map: HashMap<K, (V, u64)>,
    tick: u64,
}

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Lru {
            map: HashMap::new(),
            tick: 0,
        }
    }
}

impl<K: Hash + Eq + Clone, V: Clone> Lru<K, V> {
    fn get(&mut self, k: &K) -> Option<V> {
        self.tick += 1;
        let e = self.map.get_mut(k)?;
        e.1 = self.tick;
        Some(e.0.clone())
    }

    fn insert(&mut self, k: K, v: V) {
        if !self.map.contains_key(&k)
            && self.map.len() >= LINK_MEMO_CAP
            && let Some(old) = self
                .map
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(k, _)| k.clone())
        {
            self.map.remove(&old);
        }
        self.tick += 1;
        self.map.insert(k, (v, self.tick));
    }
}

/// What a request's [`HostLinkInfo`] depends on: its `DEVELOPER_DIR` and `SDKROOT`, the `xcrun`
/// it would run, and the SDK that `xcrun` names with its mtime (an SDK or Command Line Tools
/// update replaces it). Elsewhere than macOS the two variables and the [`Stamp`] of the
/// [`libc_files`]: a libc upgrade replaces them, and its version is asked again.
///
/// [`Stamp`]: crate::remote::linkid::Stamp
type HostKey = (
    Option<String>,
    Option<String>,
    Option<PathBuf>,
    Option<(String, u128)>,
    DeveloperStamp,
);

/// What `xcrun --show-sdk-path` answers from: the `xcrun` run and its file, `DEVELOPER_DIR`
/// and `SDKROOT`, and the [`mac_stamp`] of the developer dirs, their SDKs and `xcode-select`'s
/// choice.
///
/// [`mac_stamp`]: crate::remote::linkid::mac_stamp
type SdkKey = (
    PathBuf,
    crate::remote::linkid::Stamp,
    Option<String>,
    Option<String>,
    crate::remote::linkid::Stamp,
);

/// (canonical path, size, mtime, DEVELOPER_DIR) of a linker, and on macOS what the
/// `/usr/bin/cc` shim dispatches to ([`crate::remote::linkid::mac_stamp`]).
type VersionKey = (PathBuf, u64, u128, Option<String>, DeveloperStamp);

/// A compiler driver, and what else its library search dirs depend on: the flags it is asked
/// with, the working dir if there are any (they may name dirs relative to it), and
/// [`DRIVER_DIRS_ENV`]'s values.
type DriverKey = (
    VersionKey,
    Vec<String>,
    Option<PathBuf>,
    Vec<Option<String>>,
);

/// The state of the developer dirs' tools and SDKs, on macOS.
pub type DeveloperStamp = Option<crate::remote::linkid::Stamp>;

/// The [`DeveloperStamp`] for tools run with `env`.
pub fn developer_stamp(env: &[(String, String)]) -> DeveloperStamp {
    cfg!(target_os = "macos").then(|| crate::remote::linkid::mac_stamp(env, None))
}

/// Link facts for keys, per request environment: the host's SDK and OS build for
/// the request's `DEVELOPER_DIR`/`SDKROOT`, linker versions, and the library search dirs of
/// compiler drivers. The memos are bounded
/// ([`LINK_MEMO_CAP`] entries, least recently used first out).
#[derive(Debug, Default)]
pub struct LinkMemo {
    hosts: Mutex<Lru<HostKey, Arc<HostLinkInfo>>>,
    sdks: Mutex<Lru<SdkKey, String>>,
    linkers: Mutex<Lru<VersionKey, String>>,
    drivers: Mutex<Lru<DriverKey, Vec<PathBuf>>>,
    /// Tests: the host info every request gets (no host tools run).
    #[cfg(test)]
    fixed: Option<Arc<HostLinkInfo>>,
}

/// The variables of `env` a host link tool reads: `DEVELOPER_DIR` and `SDKROOT`.
fn link_env(env: &[(String, String)]) -> Vec<(&'static str, String)> {
    ["DEVELOPER_DIR", "SDKROOT"]
        .into_iter()
        .filter_map(|k| Some((k, lookup(env, k)?.to_string())))
        .collect()
}

/// A host tool's (stdout, stderr), trimmed, or why it could not run.
type ToolOutput = Result<(String, String), String>;

/// Run a host link tool with exactly the request's [`link_env`] (the daemon's own
/// `DEVELOPER_DIR`/`SDKROOT` never leak in).
fn link_tool(prog: &Path, args: &[&str], env: &[(&str, String)]) -> ToolOutput {
    let out = Command::new(prog)
        .args(args)
        .env_remove("DEVELOPER_DIR")
        .env_remove("SDKROOT")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) => Ok((
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            String::from_utf8_lossy(&o.stderr).trim().to_string(),
        )),
        Err(e) => Err(format!("unavailable ({:?})", e.kind())),
    }
}

/// stdout, else stderr, else why the tool failed: never a panic.
fn tool_text(r: ToolOutput) -> String {
    match r {
        Ok((o, _)) if !o.is_empty() => o,
        Ok((_, e)) if !e.is_empty() => e,
        Ok(_) => "unavailable (empty)".to_string(),
        Err(e) => e,
    }
}

impl LinkMemo {
    pub fn new() -> LinkMemo {
        LinkMemo::default()
    }

    /// A memo whose every request gets `host` (tests).
    #[cfg(test)]
    pub(crate) fn fixed(host: HostLinkInfo) -> LinkMemo {
        LinkMemo {
            fixed: Some(Arc::new(host)),
            ..LinkMemo::default()
        }
    }

    /// The host's link facts for a request with environment `env`, memoized by [`HostKey`].
    /// On macOS the SDK path comes from `xcrun --show-sdk-path`, run again only when its
    /// [`SdkKey`] changes; the SDK version and OS build are only asked on a miss.
    pub fn host_link_info(&self, env: &[(String, String)]) -> Arc<HostLinkInfo> {
        #[cfg(test)]
        if let Some(h) = &self.fixed {
            return h.clone();
        }
        self.host_link_info_on(env, cfg!(target_os = "macos"))
    }

    /// [`LinkMemo::host_link_info`] as on macOS (`macos`, asking `xcrun`) or elsewhere (asking
    /// `ldd`): tests ask either way on any host.
    fn host_link_info_on(&self, env: &[(String, String)], macos: bool) -> Arc<HostLinkInfo> {
        let vars = link_env(env);
        let var = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        // Run here, so found from here.
        let here = Path::new("");
        let xcrun = macos.then(|| crate::toolchain::resolve(Path::new("xcrun"), env, here));
        let sdk = xcrun.as_deref().and_then(|x| {
            let path = self.sdk_path(x, env, &vars, &|| {
                link_tool(x, &["--show-sdk-path"], &vars).ok().map(|o| o.0)
            })?;
            let mtime = std::fs::metadata(&path).map_or(0, |m| mtime_ns(&m));
            Some((path, mtime))
        });
        let libc = (!macos).then(|| crate::remote::linkid::Stamp::of(libc_files(env)));
        let key: HostKey = (var("DEVELOPER_DIR"), var("SDKROOT"), xcrun, sdk, libc);
        let mut hosts = self.hosts.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = hosts.get(&key) {
            return h;
        }
        drop(hosts);
        let ldd = ldd_path(env);
        let info = Arc::new(host_info_with(key.2.as_deref(), &ldd, &|prog, args| {
            link_tool(prog, args, &vars)
        }));
        self.hosts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, info.clone());
        info
    }

    /// The SDK path `xcrun` (at `xcrun`) names for `env` (its [`link_env`] `vars`): `ask`'s
    /// answer, memoized by [`SdkKey`]. `None` when `xcrun` could not run (not memoized).
    fn sdk_path(
        &self,
        xcrun: &Path,
        env: &[(String, String)],
        vars: &[(&'static str, String)],
        ask: &dyn Fn() -> Option<String>,
    ) -> Option<String> {
        let var = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        let key: SdkKey = (
            xcrun.to_path_buf(),
            crate::remote::linkid::Stamp::of([xcrun.to_path_buf()]),
            var("DEVELOPER_DIR"),
            var("SDKROOT"),
            crate::remote::linkid::mac_stamp(env, None),
        );
        if let Some(p) = self
            .sdks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
        {
            return Some(p);
        }
        let path = ask()?;
        self.sdks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, path.clone());
        Some(path)
    }

    /// `<linker> --version` (status, stdout, stderr) run with exactly `env`, memoized per linker
    /// file state and `DEVELOPER_DIR`, and on macOS per the state of the developer dirs' tools
    /// and SDKs: there the linker is usually the `/usr/bin/cc` shim, which a Command Line Tools
    /// or Xcode update leaves as it is. `None` if the linker can't be stat'ed.
    pub fn linker_version(&self, linker: &Path, env: &[(String, String)]) -> Option<String> {
        self.linker_version_at(linker, env, &developer_stamp(env))
    }

    /// [`Self::linker_version`], with the [`developer_stamp`] of `env` taken just before: one for
    /// all the linkers asked about.
    pub fn linker_version_at(
        &self,
        linker: &Path,
        env: &[(String, String)],
        stamp: &DeveloperStamp,
    ) -> Option<String> {
        let key = version_key(linker, env, stamp)?;
        if let Some(v) = self
            .linkers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
        {
            return Some(v);
        }
        let v = match Command::new(linker)
            .arg("--version")
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) => format!(
                "{}\n{}\n{}",
                o.status,
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
            Err(e) => format!("spawn error: {:?}", e.kind()),
        };
        self.linkers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, v.clone());
        Some(v)
    }

    /// The dirs compiler driver `driver` has its linker look for libraries in by itself, as
    /// `-print-search-dirs` answers with `flags`, run in `cwd` with exactly `env`; memoized by
    /// [`DriverKey`]. None for a linker that does not answer it.
    fn driver_dirs(
        &self,
        driver: &Path,
        flags: &[String],
        cwd: &Path,
        env: &[(String, String)],
    ) -> Vec<PathBuf> {
        let Some(version) = version_key(driver, env, &developer_stamp(env)) else {
            return Vec::new();
        };
        let vars = DRIVER_DIRS_ENV.map(|v| lookup(env, v).map(str::to_string));
        let key: DriverKey = (
            version,
            flags.to_vec(),
            (!flags.is_empty()).then(|| cwd.to_path_buf()),
            vars.to_vec(),
        );
        let memo = || self.drivers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dirs) = memo().get(&key) {
            return dirs;
        }
        let out = Command::new(driver)
            .args(flags)
            .arg("-print-search-dirs")
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let dirs = match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.strip_prefix("libraries: ="))
                .map(|l| std::env::split_paths(l).map(|d| cwd.join(d)).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        memo().insert(key, dirs.clone());
        dirs
    }
}

/// The [`VersionKey`] of `linker` for a request with environment `env` and its
/// [`developer_stamp`]; `None` if it can't be stat'ed.
fn version_key(
    linker: &Path,
    env: &[(String, String)],
    stamp: &DeveloperStamp,
) -> Option<VersionKey> {
    let m = std::fs::metadata(linker).ok()?;
    Some((
        linker.to_path_buf(),
        m.len(),
        mtime_ns(&m),
        lookup(env, "DEVELOPER_DIR").map(str::to_string),
        stamp.clone(),
    ))
}

/// Tagged, length-prefixed BLAKE3 feeding.
struct Feed(blake3::Hasher);

impl Feed {
    fn new(domain: &str) -> Feed {
        let mut f = Feed(blake3::Hasher::new());
        f.bytes("domain", domain.as_bytes());
        f
    }

    fn bytes(&mut self, tag: &str, b: &[u8]) {
        self.0.update(&(tag.len() as u64).to_le_bytes());
        self.0.update(tag.as_bytes());
        self.0.update(&(b.len() as u64).to_le_bytes());
        self.0.update(b);
    }

    fn str(&mut self, tag: &str, s: &str) {
        self.bytes(tag, s.as_bytes());
    }

    /// `s` split at its roots ([`Roots::tokens`]): a count under `tag`, then each token under
    /// its own tag. No text, whatever it spells, hashes like a root.
    fn norm(&mut self, tag: &str, s: &str, roots: &Roots) {
        self.split(tag, s.as_bytes(), roots);
    }

    /// [`Feed::norm`] for a path's bytes.
    fn norm_path(&mut self, tag: &str, p: &Path, roots: &Roots) {
        self.split(tag, p.as_os_str().as_encoded_bytes(), roots);
    }

    /// `b` split at its roots by bytes ([`Roots::tokens`]), and also as rustc's remaps read its
    /// paths ([`Roots::lexical_tokens`]) where that differs: two texts alike by bytes key apart
    /// when rustc remaps their paths by different roots.
    fn split(&mut self, tag: &str, b: &[u8], roots: &Roots) {
        let raw = roots.tokens(b);
        self.tokens(tag, &raw);
        self.lexical(&raw, b, roots);
    }

    /// [`Roots::lexical_tokens`] of `b`, when they differ from its `raw` tokens.
    fn lexical(&mut self, raw: &[Token], b: &[u8], roots: &Roots) {
        let lex = roots.lexical_tokens(b);
        if lex != raw {
            self.tokens("lexical", &lex);
        }
    }

    fn tokens(&mut self, tag: &str, tokens: &[Token]) {
        self.count(tag, tokens.len());
        for t in tokens {
            match t {
                Token::Lit(b) => self.bytes("lit", b),
                Token::Target => self.tag("root-target"),
                Token::Src => self.tag("root-src"),
                Token::TargetEscaped => self.tag("root-target-escaped"),
                Token::SrcEscaped => self.tag("root-src-escaped"),
            }
        }
    }

    fn path(&mut self, tag: &str, p: &Path) {
        self.bytes(tag, p.as_os_str().as_encoded_bytes());
    }

    fn count(&mut self, tag: &str, n: usize) {
        self.bytes(tag, &(n as u64).to_le_bytes());
    }

    fn tag(&mut self, tag: &str) {
        self.bytes(tag, &[]);
    }

    fn finish(&self) -> Digest {
        *self.0.finalize().as_bytes()
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn mtime_ns(m: &std::fs::Metadata) -> u128 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// The target dir of a compile: [`target_root_for`] its `--out-dir` and `--target`. Never the
/// filesystem root. `None` means nothing is normalized.
pub fn target_dir(args: &RustcArgs) -> Option<PathBuf> {
    target_root_for(args.out_dir.as_deref()?, args.target.as_deref())
}

/// Whether `d` holds one of the [`TARGET_MARKERS`].
fn marked(d: &Path) -> bool {
    TARGET_MARKERS.iter().any(|m| d.join(m).is_file())
}

/// The nearest ancestor of `p` (itself included) holding a [`TARGET_MARKERS`] file, and its
/// parent when that is marked too. Never the filesystem root.
fn marked_ancestor(p: &Path) -> Option<(&Path, Option<&Path>)> {
    let t = p
        .ancestors()
        .filter(|d| d.parent().is_some())
        .find(|d| marked(d))?;
    let up = t.parent().filter(|u| u.parent().is_some() && marked(u));
    Some((t, up))
}

/// The name of `target`'s dir in a target dir, as cargo gives it: the target, or a target
/// spec file's stem.
fn target_dir_name(target: &str) -> &std::ffi::OsStr {
    if target.ends_with(".json") {
        Path::new(target)
            .file_stem()
            .unwrap_or(std::ffi::OsStr::new(target))
    } else {
        std::ffi::OsStr::new(target)
    }
}

/// The target dir holding `p`, compiled for `target` (`--target`): its nearest ancestor
/// (itself included) containing `CACHEDIR.TAG` or `.rustc_info.json`; when that is `<t>/<the
/// target's dir>` and `<t>` is marked too, `<t>` (cargo marks both, and a cross compile in
/// `<t>/<target>` reads host units from `<t>/<profile>`). Never the filesystem root.
pub fn target_root_for(p: &Path, target: Option<&str>) -> Option<PathBuf> {
    let (t, up) = marked_ancestor(p)?;
    match (target, up) {
        (Some(name), Some(up)) if t.file_name() == Some(target_dir_name(name)) => {
            Some(up.to_path_buf())
        }
        _ => Some(t.to_path_buf()),
    }
}

/// The target dir holding `p` when the compile's target is unknown (the build a test binary
/// or build script belongs to): as [`target_root_for`], taking a marked dir inside a marked dir
/// for a target's dir when it has no `.rustc_info.json` (cargo writes that at a target dir's
/// root only).
pub fn target_root(p: &Path) -> Option<PathBuf> {
    let (t, up) = marked_ancestor(p)?;
    match up {
        Some(up) if !t.join(".rustc_info.json").is_file() => Some(up.to_path_buf()),
        _ => Some(t.to_path_buf()),
    }
}

/// The target dir (as [`Roots::of`] has it) of rustc arguments `argv` run in `cwd` that don't
/// parse: from their `--out-dir`, if they have one, and `--target` (the janitor records it).
pub fn target_dir_of_argv(argv: &[std::ffi::OsString], cwd: &Path) -> Option<PathBuf> {
    let value = |flag: &str| {
        use crate::sys::fs::OsStrExt;
        let joined = format!("{flag}=");
        let mut it = argv.iter();
        while let Some(a) = it.next() {
            if a == flag {
                return it.next().cloned();
            }
            if let Some(v) = a.as_encoded_bytes().strip_prefix(joined.as_bytes()) {
                return Some(std::ffi::OsStr::from_bytes(v).to_owned());
            }
        }
        None
    };
    let out = value("--out-dir")?;
    let target = value("--target");
    let target = target.as_ref().map(|t| t.to_string_lossy());
    target_root_for(&cwd.join(out), target.as_deref()).map(|t| lexical(&t))
}

/// The checkout root of a compile: rustc's cwd when cargo gave the crate root as a
/// relative path (path packages under the workspace root). `None` for an absolute crate root
/// (registry, git and out-of-tree path packages), when cargo's `CARGO_RUSTC_CURRENT_DIR` names
/// another dir (checked, not trusted), and for the filesystem root: such keys keep the
/// absolute checkout path.
pub fn src_root(args: &RustcArgs, env: &[(String, String)]) -> Option<PathBuf> {
    if !args.input_relative {
        return None;
    }
    if lookup(env, "CARGO_RUSTC_CURRENT_DIR").is_some_and(|d| Path::new(d) != args.cwd) {
        return None;
    }
    args.cwd.parent()?;
    Some(args.cwd.clone())
}

/// Segment tags of [`Roots::normalize_bytes`]: literal bytes, the target dir, the checkout,
/// and the target dir and checkout [`escaped`].
const SEG_LIT: u8 = b'L';
const SEG_TARGET: u8 = b'T';
const SEG_SRC: u8 = b'S';
const SEG_TARGET_ESCAPED: u8 = b't';
const SEG_SRC_ESCAPED: u8 = b's';

/// A piece of a value split at its roots ([`Roots::tokens`]): literal text (aliases already
/// replaced by their real path), or the target dir or checkout as a whole path, as it is or
/// [`escaped`] (a Windows path in rustc's JSON messages or a string literal).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Token {
    Lit(Vec<u8>),
    Target,
    Src,
    TargetEscaped,
    SrcEscaped,
}

/// A root found by [`scan_roots`]: the target dir, the checkout (each also [`escaped`]), or a
/// path replaced by fixed text (an alias by its real path).
#[derive(Clone, Copy)]
enum Root<'a> {
    Target,
    Src,
    TargetEscaped,
    SrcEscaped,
    Replace(&'a [u8]),
}

impl Root<'_> {
    /// The placeholder text a root becomes in normalized text; `None` for an alias.
    fn placeholder(self) -> Option<&'static [u8]> {
        match self {
            Root::Target | Root::TargetEscaped => Some(TARGET_PLACEHOLDER.as_bytes()),
            Root::Src | Root::SrcEscaped => Some(SRC_PLACEHOLDER.as_bytes()),
            Root::Replace(_) => None,
        }
    }
}

/// Path bytes `b` as a JSON string or a Rust string literal spells them: each `\` doubled
/// (a Windows path; a Unix path has none).
pub fn escaped(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 8);
    for &c in b {
        out.push(c);
        if c == b'\\' {
            out.push(c);
        }
    }
    out
}

/// The roots a compile's paths are normalized against: its target dir and its checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Roots {
    pub target: Option<PathBuf>,
    pub src: Option<PathBuf>,
    /// (alias, real) pairs normalized to `real` (the CARGO_HOME overlay; empty otherwise).
    pub aliases: Vec<(PathBuf, PathBuf)>,
    /// The target dir as the request spelled it (`--out-dir`'s ancestor), where that
    /// differs from `target` ([`lexical`]): text with that spelling reads as the target dir, and
    /// a hit replays the target dir with it.
    pub target_spelling: Option<PathBuf>,
    /// The checkout as the request spelled it (the cwd), where that differs from `src`.
    pub src_spelling: Option<PathBuf>,
    /// The compile's `CARGO_HOME` as (effective, real) ([`cargo_home`]); the wrapper
    /// remaps the first to the second on every compile ([`wrapper_remaps`]).
    pub cargo_home: Option<(PathBuf, PathBuf)>,
    /// The checkout of a package outside the workspace, or its dir ([`outside_package`]); such a
    /// unit has no `src`. The wrapper remaps it to itself, so rustc records its paths as they
    /// are, and as a peer can record them too.
    pub package: Option<PathBuf>,
}

/// The dir of a package cargo names by an absolute path that is no crate of a registry or git
/// source under `home` (a `CARGO_HOME` as [`cargo_home`] gives it): a path dependency outside
/// the workspace, such as the package a `fuzz` crate tests, or a vendored crate. It is rustc's
/// cwd; in a git checkout it is the top of that, whose other files the package may read
/// (`include_str!("../../../vectors/a.json")`), unless `home` lies in it.
fn outside_package(args: &RustcArgs, home: Option<&(PathBuf, PathBuf)>) -> Option<PathBuf> {
    let dir = lexical(&args.cwd);
    dir.parent()?;
    dir.to_str()?;
    let input = args.input.as_deref()?;
    let at_home = home.is_some_and(|(e, r)| dir.starts_with(e) || dir.starts_with(r));
    if args.input_relative || at_home || !lexical(input).starts_with(&dir) {
        return None;
    }
    let top = (dir.ancestors())
        .find(|d| d.join(".git").symlink_metadata().is_ok())
        .filter(|d| d.parent().is_some())
        .filter(|d| !home.is_some_and(|(e, r)| e.starts_with(d) || r.starts_with(d)))
        .map(Path::to_path_buf);
    Some(top.unwrap_or(dir))
}

/// The `CARGO_HOME` a compile with environment `env` runs under, as
/// (effective, real), both [`lexical`]: effective is `$CARGO_HOME`, else `$HOME/.cargo`; real is
/// `$MMRC_CARGO_HOME_REAL` (set by `mmrc cargo` for a run in an overlay), else the
/// effective one. `None` when the effective one is relative (cargo resolves it against its own
/// cwd, which rustc's need not be), the filesystem root, or `HOME` is unset; a relative or root
/// real one counts as unset.
pub fn cargo_home(env: &[(String, String)]) -> Option<(PathBuf, PathBuf)> {
    let set = |k: &str| lookup(env, k).filter(|v| !v.is_empty());
    let usable = |p: PathBuf| (p.is_absolute() && p.parent().is_some()).then(|| lexical(&p));
    let effective = match set("CARGO_HOME") {
        Some(h) => PathBuf::from(h),
        None => crate::fsutil::cargos_home(set)?.join(".cargo"),
    };
    let effective = usable(effective)?;
    let real = set(REAL_CARGO_HOME_VAR)
        .and_then(|r| usable(PathBuf::from(r)))
        .unwrap_or_else(|| effective.clone());
    Some((effective, real))
}

/// The variable naming the real `CARGO_HOME` of a run in an overlay.
pub const REAL_CARGO_HOME_VAR: &str = "MMRC_CARGO_HOME_REAL";

/// `p` rebuilt from its components: repeated `/` collapsed, `.` components dropped, a
/// trailing `/` stripped. `..` components stay (rustc matches remaps by components, without
/// resolving them).
pub fn lexical(p: &Path) -> PathBuf {
    p.components().collect()
}

#[cfg(test)]
thread_local! {
    /// This thread's paths are Windows paths whatever the OS: for tests.
    static WINDOWS_PATHS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this machine's paths are Windows paths, whose components `\` separates too.
fn windows_paths() -> bool {
    #[cfg(test)]
    if WINDOWS_PATHS.with(|w| w.get()) {
        return true;
    }
    cfg!(windows)
}

/// Whether `b` separates path components here: `/`, and on Windows also `\`.
fn is_sep(b: u8) -> bool {
    b == b'/' || (b == b'\\' && windows_paths())
}

/// A root path as normalization bytes: trailing separators dropped; `None` if nothing is left.
fn root_bytes(p: &Path) -> Option<&[u8]> {
    let b = p.as_os_str().as_encoded_bytes();
    let end = b.iter().rposition(|&c| !is_sep(c))? + 1;
    Some(&b[..end])
}

impl Roots {
    /// The roots of a parsed invocation (`env` is the wrapper's environment), each normalized
    /// [`lexical`]ly, with the spellings they had when those differ.
    pub fn of(args: &RustcArgs, env: &[(String, String)]) -> Roots {
        let (target, src) = (target_dir(args), src_root(args, env));
        let spelling = |p: &Option<PathBuf>| {
            p.clone()
                .filter(|p| p.as_os_str() != lexical(p).as_os_str())
        };
        let cargo_home = cargo_home(env);
        let package = outside_package(args, cargo_home.as_ref());
        let aliases = cargo_home
            .iter()
            .filter(|(effective, real)| effective != real)
            .cloned()
            .collect();
        Roots {
            target_spelling: spelling(&target),
            src_spelling: spelling(&src),
            target: target.as_deref().map(lexical),
            src: src.as_deref().map(lexical),
            aliases,
            cargo_home,
            package,
        }
    }

    /// The roots as the request spelled them, where that differs from the normalized ones.
    pub fn spellings(&self) -> impl Iterator<Item = &PathBuf> {
        [&self.target_spelling, &self.src_spelling]
            .into_iter()
            .flatten()
    }

    /// The target dir as the request spelled it.
    pub fn target_as_spelled(&self) -> Option<&Path> {
        self.target_spelling.as_deref().or(self.target.as_deref())
    }

    /// The checkout as the request spelled it.
    pub fn src_as_spelled(&self) -> Option<&Path> {
        self.src_spelling.as_deref().or(self.src.as_deref())
    }

    /// Whether a root has a `..` component (kept by [`lexical`]). Keys read such a root by its
    /// text, as rustc's remaps match it (it is not bound); only a peer can't place it in
    /// its scratch dir.
    pub fn has_parent_dir(&self) -> bool {
        [&self.target, &self.src]
            .into_iter()
            .flatten()
            .any(|p| p.components().any(|c| c == std::path::Component::ParentDir))
    }

    /// (from, root) pairs, longest `from` first (the target dir before a checkout that
    /// contains it).
    fn pairs(&self) -> Vec<(Cow<'_, [u8]>, Root<'_>)> {
        self.pairs_spelled(true)
    }

    /// [`Roots::pairs`]; with `spellings`, each root's other spelling too. A root that has a
    /// `\` is there [`escaped`] too.
    fn pairs_spelled(&self, spellings: bool) -> Vec<(Cow<'_, [u8]>, Root<'_>)> {
        let mut v: Vec<(Cow<'_, [u8]>, Root<'_>)> = Vec::new();
        for (root, r) in [(&self.target, Root::Target), (&self.src, Root::Src)] {
            if let Some(b) = root.as_deref().and_then(root_bytes) {
                v.push((Cow::Borrowed(b), r));
            }
        }
        for (alias, real) in &self.aliases {
            if let Some(a) = root_bytes(alias) {
                v.push((
                    Cow::Borrowed(a),
                    Root::Replace(real.as_os_str().as_encoded_bytes()),
                ));
            }
        }
        // Another spelling of a root reads as that root (the target dir on a tie).
        let named = |root: &Option<PathBuf>, p: &Path| {
            root.as_deref()
                .is_some_and(|r| r.as_os_str() == lexical(p).as_os_str())
        };
        for p in self.spellings().filter(|_| spellings) {
            let root = if named(&self.target, p) {
                Root::Target
            } else if named(&self.src, p) {
                Root::Src
            } else {
                continue;
            };
            if let Some(b) = root_bytes(p) {
                v.push((Cow::Borrowed(b), root));
            }
        }
        let escapes: Vec<(Cow<'_, [u8]>, Root<'_>)> = (v.iter())
            .filter(|(b, _)| b.contains(&b'\\'))
            .filter_map(|(b, r)| {
                let e = match r {
                    Root::Target => Root::TargetEscaped,
                    Root::Src => Root::SrcEscaped,
                    _ => return None,
                };
                Some((Cow::Owned(escaped(b)), e))
            })
            .collect();
        v.extend(escapes);
        // Stable: on equal length the target dir wins.
        v.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        v
    }

    /// `b` split at its roots, by the same whole-path rules as [`Roots::normalize`]: the target
    /// dir and checkout become [`Token::Target`] / [`Token::Src`], everything else (aliases
    /// replaced) merged into [`Token::Lit`]s. Text that spells a placeholder stays literal.
    pub fn tokens(&self, b: &[u8]) -> Vec<Token> {
        self.tokens_by(b, &view(&self.pairs()), byte_len)
    }

    /// [`Roots::tokens`] for text a program printed or wrote (a build script's stdout and the
    /// files of its `OUT_DIR`): a root also ends where a character that can't continue a path
    /// follows it (a newline, a space, a quote), as in `cargo:rustc-link-search=native=<OUT_DIR>`
    /// at the end of a line.
    pub fn text_tokens(&self, b: &[u8]) -> Vec<Token> {
        self.tokens_by(b, &view(&self.pairs()), text_len)
    }

    /// `b` split at the roots it names by whole components, as rustc's remaps match paths
    /// ([`lexical_len`]): where `b` spells a path with repeated `/` or `.` components, these can
    /// differ from [`Roots::tokens`]. The text `<t>/./pkg` is `[Target, "/./pkg"]` by bytes, but
    /// rustc remaps it as the checkout when that is `<t>/pkg`, and as the target dir otherwise.
    pub fn lexical_tokens(&self, b: &[u8]) -> Vec<Token> {
        self.tokens_by(b, &view(&self.pairs_spelled(false)), lexical_len)
    }

    fn tokens_by(
        &self,
        b: &[u8],
        pairs: &[(&[u8], Root<'_>)],
        len: fn(&[u8], &[u8]) -> Option<usize>,
    ) -> Vec<Token> {
        let mut out: Vec<Token> = Vec::new();
        let lit = |out: &mut Vec<Token>, t: &[u8]| match out.last_mut() {
            Some(Token::Lit(l)) => l.extend_from_slice(t),
            _ if t.is_empty() => {}
            _ => out.push(Token::Lit(t.to_vec())),
        };
        scan_roots_by(
            b,
            pairs,
            std::str::from_utf8(b).is_ok(),
            len,
            &mut |piece| match piece {
                Piece::Text(t) | Piece::Root(Root::Replace(t)) => lit(&mut out, t),
                Piece::Root(Root::Target) => out.push(Token::Target),
                Piece::Root(Root::Src) => out.push(Token::Src),
                Piece::Root(Root::TargetEscaped) => out.push(Token::TargetEscaped),
                Piece::Root(Root::SrcEscaped) => out.push(Token::SrcEscaped),
            },
        );
        out
    }

    /// Replace each root wherever it appears as a whole path (followed by a separator,
    /// `=` or the end, not preceded by a path character), scanning once and preferring the
    /// longer root at each position. The target dir and checkout become placeholders; aliases
    /// become their real path.
    pub fn normalize(&self, s: &str) -> String {
        let out = replace_roots(s.as_bytes(), &view(&self.pairs()), true);
        String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into())
    }

    /// An absolute path's text normalized as [`Roots::resolve`] reads it back: the longest root
    /// it starts with, by whole components, becomes its placeholder (an alias its real path); a
    /// root later in the path stays literal. [`Roots::normalize`] also replaced a root after
    /// `=` or a space inside a path, which `resolve` then read as a literal file that doesn't
    /// exist, so the real file's contents never reached the key.
    pub fn normalize_path(&self, s: &str) -> String {
        for (from, root) in self.pairs() {
            let Some(rest) = s.as_bytes().strip_prefix(&*from) else {
                continue;
            };
            if !rest.first().is_none_or(|&c| is_sep(c)) {
                continue;
            }
            let mut out = match root {
                Root::Replace(real) => real,
                r => r.placeholder().unwrap_or_default(),
            }
            .to_vec();
            out.extend_from_slice(rest);
            return String::from_utf8(out)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into());
        }
        s.to_string()
    }

    /// Stored text (stdout, stderr, the `.d`): `b` split at its roots by the rules of
    /// [`Roots::tokens`], encoded as typed segments, so that text round-trips through
    /// [`Roots::denormalize_bytes`] whatever it contains, placeholder text included.
    /// The bytes come back the same except where they name a path by text the roots read as
    /// another: an alias comes back as its real path, and a root, whichever
    /// of its spellings the text had, as the replaying request spells it.
    /// Each is the same path. Each [`Token`] is a tag byte: [`SEG_LIT`] followed by a u64 LE
    /// length and the bytes, [`SEG_TARGET`] or [`SEG_SRC`].
    pub fn normalize_bytes(&self, b: &[u8]) -> Vec<u8> {
        encode_tokens(self.tokens(b), b.len())
    }

    /// [`Roots::normalize_bytes`] split by [`Roots::text_tokens`].
    pub fn normalize_text_bytes(&self, b: &[u8]) -> Vec<u8> {
        encode_tokens(self.text_tokens(b), b.len())
    }

    /// Text stored by [`Roots::normalize_bytes`], with these roots put back as the request
    /// spelled them (a root that is unset here reads as its placeholder). Bytes that are not
    /// such an encoding (a damaged entry) are returned as they are.
    pub fn denormalize_bytes(&self, b: &[u8]) -> Vec<u8> {
        // Each root as this request spelled it.
        let root = |r: Option<&Path>, ph: &'static str| -> Vec<u8> {
            match r {
                Some(p) => p.as_os_str().as_encoded_bytes().to_vec(),
                None => ph.as_bytes().to_vec(),
            }
        };
        let mut out = Vec::with_capacity(b.len());
        let mut rest = b;
        while let Some((&tag, tail)) = rest.split_first() {
            rest = tail;
            match tag {
                SEG_TARGET => out.extend(root(self.target_as_spelled(), TARGET_PLACEHOLDER)),
                SEG_SRC => out.extend(root(self.src_as_spelled(), SRC_PLACEHOLDER)),
                SEG_TARGET_ESCAPED => {
                    out.extend(escaped(&root(self.target_as_spelled(), TARGET_PLACEHOLDER)))
                }
                SEG_SRC_ESCAPED => {
                    out.extend(escaped(&root(self.src_as_spelled(), SRC_PLACEHOLDER)))
                }
                SEG_LIT => {
                    let Some((len, tail)) = rest.split_first_chunk::<8>() else {
                        return b.to_vec();
                    };
                    let len = u64::from_le_bytes(*len);
                    let Some(lit) = usize::try_from(len).ok().and_then(|n| tail.get(..n)) else {
                        return b.to_vec();
                    };
                    out.extend_from_slice(lit);
                    rest = &tail[lit.len()..];
                }
                _ => return b.to_vec(),
            }
        }
        out
    }

    /// The real path for a path given absolute or placeholder-prefixed; `None` if its
    /// placeholder's root is unset.
    pub fn resolve(&self, s: &str) -> Option<PathBuf> {
        for (ph, root) in [
            (TARGET_PLACEHOLDER, &self.target),
            (SRC_PLACEHOLDER, &self.src),
        ] {
            if let Some(rest) = s.strip_prefix(ph)
                && rest.bytes().next().is_none_or(is_sep)
            {
                let r = root.as_ref()?;
                return Some(if rest.is_empty() {
                    r.clone()
                } else {
                    r.join(&rest[1..])
                });
            }
        }
        Some(PathBuf::from(s))
    }

    /// Bytes to search outputs for: the target dir and the checkout, each normalized,
    /// canonicalized and as spelled; and each alias (the overlay's link, as given and
    /// canonicalized). Normalization reads an alias as its real path, but rustc's remaps don't
    /// reach a path baked in as a value (`env!("CARGO_MANIFEST_DIR")` of a registry crate built
    /// in an overlay), so outputs naming one are bound, never shared with runs outside that
    /// overlay. Between overlays the link leads to the real cargo home, which is no needle:
    /// every registry crate names it.
    pub fn needles(&self) -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = Vec::new();
        let aliases = self.aliases.iter().map(|(a, real)| (a, Some(real)));
        let roots = [&self.target, &self.src].into_iter().flatten();
        for (root, real) in roots.map(|r| (r, None)).chain(aliases) {
            let mut add = |b: Vec<u8>| {
                if !b.is_empty() && !v.contains(&b) {
                    v.push(b);
                }
            };
            add(root.as_os_str().as_encoded_bytes().to_vec());
            if let Ok(c) = root.canonicalize()
                && !real.is_some_and(|r| c == *r || r.canonicalize().is_ok_and(|r| c == r))
            {
                add(c.as_os_str().as_encoded_bytes().to_vec());
            }
        }
        for p in self.spellings() {
            let b = p.as_os_str().as_encoded_bytes().to_vec();
            if !b.is_empty() && !v.contains(&b) {
                v.push(b);
            }
        }
        v
    }
}

/// Characters that can continue a path component; an occurrence of a root preceded by one of
/// these is the tail of some longer path, not the root.
fn is_path_char(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(c, '.' | '_' | '-' | '~' | '+' | '%' | '@' | '/')
        || (c == '\\' && windows_paths())
}

/// [`is_path_char`] for a byte of text that is not UTF-8: non-ASCII bytes count.
fn is_path_byte(b: u8) -> bool {
    b >= 0x80 || is_path_char(b as char)
}

/// Length of the UTF-8 sequence starting with `b` (1 for anything that can't start one).
fn utf8_len(b: u8) -> usize {
    match b {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

/// One pass of whole-path replacement: at each position not preceded by a path character, the
/// first of `pairs` (longest first) found there and followed by a separator, `=` or the end is
/// replaced. `text`: `hay` is UTF-8, judged by characters.
fn replace_roots(hay: &[u8], pairs: &[(&[u8], Root<'_>)], text: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(hay.len());
    scan_roots(hay, pairs, text, &mut |piece| {
        out.extend_from_slice(match piece {
            Piece::Text(t) | Piece::Root(Root::Replace(t)) => t,
            Piece::Root(r) => r.placeholder().unwrap_or_default(),
        })
    });
    out
}

/// [`Roots::pairs`] as the scans take them.
fn view<'p, 'r>(pairs: &'p [(Cow<'r, [u8]>, Root<'r>)]) -> Vec<(&'p [u8], Root<'r>)> {
    pairs.iter().map(|(b, r)| (b.as_ref(), *r)).collect()
}

/// A piece of scanned text: verbatim bytes, or a root found there.
enum Piece<'a, 'r> {
    Text(&'a [u8]),
    Root(Root<'r>),
}

/// The scan behind [`replace_roots`] and [`Roots::tokens`]: `emit` gets the text in order,
/// with each root occurrence as a [`Piece::Root`].
fn scan_roots<'a, 'r>(
    hay: &'a [u8],
    pairs: &[(&[u8], Root<'r>)],
    text: bool,
    emit: &mut dyn FnMut(Piece<'a, 'r>),
) {
    scan_roots_by(hay, pairs, text, byte_len, emit);
}

/// Whether `b` may follow a root that ends a whole path: a separator ([`is_sep`]), `=` or the
/// end (`None`).
fn ends_root(b: Option<&u8>) -> bool {
    b.is_none_or(|&c| c == b'=' || is_sep(c))
}

/// The length of `hay`'s start that is `root` (its bytes) as a whole path: followed by a
/// separator, `=` or the end.
fn byte_len(hay: &[u8], root: &[u8]) -> Option<usize> {
    (hay.starts_with(root) && ends_root(hay.get(root.len()))).then_some(root.len())
}

/// [`byte_len`], a root also ending before any byte that can't continue a path
/// ([`is_path_byte`]).
fn text_len(hay: &[u8], root: &[u8]) -> Option<usize> {
    let ends = |b: Option<&u8>| ends_root(b) || b.is_some_and(|&c| !is_path_byte(c));
    (hay.starts_with(root) && ends(hay.get(root.len()))).then_some(root.len())
}

/// Tokens of text `len` bytes long as [`Roots::normalize_bytes`] stores them.
fn encode_tokens(tokens: Vec<Token>, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 16);
    for t in tokens {
        match t {
            Token::Lit(l) => {
                out.push(SEG_LIT);
                out.extend_from_slice(&(l.len() as u64).to_le_bytes());
                out.extend_from_slice(&l);
            }
            Token::Target => out.push(SEG_TARGET),
            Token::Src => out.push(SEG_SRC),
            Token::TargetEscaped => out.push(SEG_TARGET_ESCAPED),
            Token::SrcEscaped => out.push(SEG_SRC_ESCAPED),
        }
    }
    out
}

/// The length of `hay`'s start that names `root` (an absolute [`lexical`] path's bytes) by
/// whole components, as rustc's remaps match a path (`Path::strip_prefix`): repeated separators
/// ([`is_sep`]) and `.` components in `hay` don't count, and the last component is followed by
/// a separator, `=` or the end. A Windows root's drive (`C:`, before its first separator) is
/// matched as it is.
fn lexical_len(hay: &[u8], root: &[u8]) -> Option<usize> {
    let first = root.iter().position(|&c| is_sep(c))?;
    let (drive, comps) = (&root[..first], &root[first + 1..]);
    if !hay.starts_with(drive) {
        return None;
    }
    let mut i = drive.len();
    for comp in comps.split(|&c| is_sep(c)) {
        let mut sep = false;
        loop {
            if hay.get(i).is_some_and(|&c| is_sep(c)) {
                i += 1;
                sep = true;
            } else if sep && hay.get(i) == Some(&b'.') && hay.get(i + 1).is_some_and(|&c| is_sep(c))
            {
                i += 1;
            } else {
                break;
            }
        }
        if !sep || comp.is_empty() || !hay[i..].starts_with(comp) {
            return None;
        }
        i += comp.len();
    }
    ends_root(hay.get(i)).then_some(i)
}

/// [`scan_roots`], a root found at a position when `len` gives the length of the text there
/// that names it.
fn scan_roots_by<'a, 'r>(
    hay: &'a [u8],
    pairs: &[(&[u8], Root<'r>)],
    text: bool,
    len: fn(&[u8], &[u8]) -> Option<usize>,
    emit: &mut dyn FnMut(Piece<'a, 'r>),
) {
    let mut i = 0;
    let mut start = 0;
    let mut after_path_char = false;
    while i < hay.len() {
        if !after_path_char
            && let Some((n, root)) = pairs.iter().find_map(|(f, r)| {
                (!f.is_empty())
                    .then(|| len(&hay[i..], f))
                    .flatten()
                    .map(|n| (n, r))
            })
        {
            if start < i {
                emit(Piece::Text(&hay[start..i]));
            }
            emit(Piece::Root(*root));
            i += n;
            start = i;
            after_path_char = hay[..i].last().is_some_and(|&c| is_path_byte(c));
            continue;
        }
        let n = if text { utf8_len(hay[i]) } else { 1 }.min(hay.len() - i);
        let ch = &hay[i..i + n];
        after_path_char = if n == 1 {
            is_path_byte(ch[0])
        } else {
            std::str::from_utf8(ch)
                .ok()
                .and_then(|c| c.chars().next())
                .is_some_and(is_path_char)
        };
        i += n;
    }
    if start < hay.len() {
        emit(Piece::Text(&hay[start..]));
    }
}

/// Replace `from` with `to` wherever it appears as a whole path (followed by a separator, `=` or the
/// end of string, and not preceded by a path character).
pub fn replace_whole_path(s: &str, from: &str, to: &str) -> String {
    let from = from.trim_end_matches(|c: char| u8::try_from(c).is_ok_and(is_sep));
    let out = replace_roots(
        s.as_bytes(),
        &[(from.as_bytes(), Root::Replace(to.as_bytes()))],
        true,
    );
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into())
}

/// [`replace_whole_path`] for bytes (byte rules when `b` is not UTF-8).
pub fn replace_whole_path_bytes(b: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let end = from.iter().rposition(|&c| !is_sep(c)).map_or(0, |e| e + 1);
    replace_roots(
        b,
        &[(&from[..end], Root::Replace(to))],
        std::str::from_utf8(b).is_ok(),
    )
}

/// Whether `name` may be in the key's environment allowlist for a compile with environment `env`
/// (without configured extras). A remote job ships these. Clippy's variables count whenever
/// `env` is a `cargo clippy` run's: cargo sets them for every rustc it spawns, also the
/// plain-rustc ones that don't key them, and shipping a variable rustc ignores changes nothing.
/// Of [`LINKER_ENV`], only `LD_RUN_PATH` goes (a peer's link must write the same runpath); the
/// others name this machine's tools and libraries, and a compile that sets them links here only
/// ([`crate::remote::platform::Platform::link_identity`]).
pub(crate) fn in_key_env(name: &str, env: &[(String, String)]) -> bool {
    env_in_key(name, &[], under_cargo_clippy(env)) || name == "LD_RUN_PATH"
}

/// Whether an environment variable is part of the key; `clippy`: clippy-driver runs the compile.
/// `CARGO`, `CARGO_PRIMARY_PACKAGE` and clippy's own variables only matter to clippy: rustc
/// ignores them and `option_env!` reads are tracked as `# env-dep:` in the full key.
/// `CLIPPY_DISABLE_DOCS_LINKS` changes clippy's diagnostics and its `.d` does not record it. Every
/// Apple OS's `*_DEPLOYMENT_TARGET` is: rustc reads the target OS's one into the objects' minimum
/// OS and records no `# env-dep:` for it. `RUSTUP_TOOLCHAIN` is not: rustc never reads it, and the
/// toolchain it names is in the key by content (its fingerprint). On Windows a name counts in any
/// case, as it is read there.
fn env_in_key(name: &str, extra: &[String], clippy: bool) -> bool {
    env_in_key_as(name, extra, clippy, cfg!(windows))
}

/// [`env_in_key`], names compared without their case if `any_case`.
fn env_in_key_as(name: &str, extra: &[String], clippy: bool, any_case: bool) -> bool {
    if any_case && name.contains(|c: char| c.is_ascii_lowercase()) {
        return extra.iter().any(|e| e.eq_ignore_ascii_case(name))
            || env_in_key_as(&name.to_ascii_uppercase(), extra, clippy, any_case);
    }
    if extra
        .iter()
        .any(|e| e == name || (any_case && e.eq_ignore_ascii_case(name)))
    {
        return true;
    }
    if matches!(
        name,
        "CARGO"
            | "CARGO_PRIMARY_PACKAGE"
            | "CLIPPY_ARGS"
            | "CLIPPY_CONF_DIR"
            | "CLIPPY_DISABLE_DOCS_LINKS"
    ) {
        return clippy;
    }
    if name.ends_with("_DEPLOYMENT_TARGET") {
        return true;
    }
    if name.starts_with("CARGO_") {
        return cargo_sets_for_rustc(name);
    }
    if name.starts_with("RUSTC_") {
        return !matches!(name, "RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER");
    }
    matches!(
        name,
        "SDKROOT" | "OUT_DIR" | "LIBRARY_PATH" | "RUST_TARGET_PATH"
    )
}

/// Whether cargo sets the `CARGO_*` variable `name` for rustc: what a proc macro may read
/// without declaring it. Any other is cargo's own setting (`CARGO_TERM_*`, `CARGO_BUILD_*`,
/// `CARGO_PROFILE_*`, ...), whose effect on a compile shows in rustc's argv, or another tool's
/// (cargo-make exports the git commit and the task's name as `CARGO_MAKE_*`). rustc reads none
/// of those, and an `env!`/`option_env!` read of one is tracked as `# env-dep:` in the full key.
fn cargo_sets_for_rustc(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "CARGO_PKG_",
        "CARGO_MANIFEST_",
        "CARGO_BIN_EXE_",
        "CARGO_CFG_",
        "CARGO_FEATURE_",
        // Artifact dependencies.
        "CARGO_BIN_DIR_",
        "CARGO_BIN_FILE_",
        "CARGO_CDYLIB_DIR_",
        "CARGO_CDYLIB_FILE_",
        "CARGO_STATICLIB_DIR_",
        "CARGO_STATICLIB_FILE_",
    ];
    matches!(
        name,
        "CARGO_CRATE_NAME"
            | "CARGO_BIN_NAME"
            | "CARGO_TARGET_TMPDIR"
            | "CARGO_RUSTC_CURRENT_DIR"
            | "CARGO_ENCODED_RUSTFLAGS"
    ) || PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Allowlisted variables with their raw (last) values, sorted by name; `clippy`: clippy-driver
/// runs the compile.
fn allowed_env<'a>(
    env: &'a [(String, String)],
    extra: &[String],
    clippy: bool,
) -> BTreeMap<&'a str, &'a str> {
    let mut m = BTreeMap::new();
    for (k, v) in env {
        if env_in_key(k, extra, clippy) {
            m.insert(k.as_str(), v.as_str());
        }
    }
    m
}

/// The allowlisted environment (plus configured `extra` names), values normalized, sorted by
/// name. Later duplicates win. Tests only: [`prekey`] hashes [`allowed_env`]'s values as tokens.
#[cfg(test)]
pub fn key_env(env: &[(String, String)], extra: &[String], roots: &Roots) -> Vec<(String, String)> {
    allowed_env(env, extra, false)
        .into_iter()
        .map(|(k, v)| (k.to_string(), roots.normalize(v)))
        .collect()
}

/// Run a host tool with `env` added to its environment, returning (stdout, stderr) or a
/// description of why it failed.
pub(crate) fn command_output(
    prog: impl AsRef<OsStr>,
    args: &[&str],
    env: &[(String, String)],
) -> ToolOutput {
    let out = Command::new(prog)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) => Ok((
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            String::from_utf8_lossy(&o.stderr).trim().to_string(),
        )),
        Err(e) => Err(format!("unavailable ({:?})", e.kind())),
    }
}

/// Host SDK and OS build identity, the host tools run with `env` added to the daemon's own (a
/// peer's `DEVELOPER_DIR`, say), not memoized. Failures are recorded as text, never panics.
/// Keys use [`LinkMemo::host_link_info`] instead, which runs them with the request's variables
/// only.
pub fn host_link_info(env: &[(String, String)]) -> HostLinkInfo {
    let xcrun = cfg!(target_os = "macos").then_some(Path::new("xcrun"));
    host_info_with(xcrun, &ldd_path(env), &|prog, args| {
        command_output(prog, args, env)
    })
}

/// The `ldd` a request with environment `env` asks for its libc: the first on its `PATH`, else
/// on the daemon's; plain `ldd` if neither has one (its run then says it is unavailable).
fn ldd_path(env: &[(String, String)]) -> PathBuf {
    crate::remote::linkid::which("ldd", env).unwrap_or_else(|| PathBuf::from("ldd"))
}

/// Off macOS, the files a libc upgrade replaces, for a stat stamp of the libc whose version
/// [`host_info_with`] reports: the `ldd` it asks (glibc installs it with each release; musl's
/// is its loader or a script running it) and the C library this process runs on (`libc.so.6`,
/// `ld-musl-*.so.1`, from `/proc/self/maps`; none when statically linked). Only stats are paid
/// per request, never a process.
pub(crate) fn libc_files(env: &[(String, String)]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = crate::remote::linkid::which("ldd", env)
        .into_iter()
        .collect();
    files.extend(own_libc().iter().cloned());
    files
}

/// The C library this process has mapped (its path as loaded), read once.
fn own_libc() -> &'static Option<PathBuf> {
    static LIBC: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    LIBC.get_or_init(|| {
        std::fs::read_to_string("/proc/self/maps")
            .ok()
            .and_then(|maps| libc_in_maps(&maps))
    })
}

/// The C library's path in `/proc/<pid>/maps` text: the first mapping of a `libc.so*`,
/// `libc-*.so` (older glibc) or `ld-musl-*` file, its `(deleted)` suffix dropped (it was
/// replaced since it was loaded: its path names the new one).
fn libc_in_maps(maps: &str) -> Option<PathBuf> {
    maps.lines().find_map(|line| {
        let path = line.split_once('/').map(|(_, rest)| format!("/{rest}"))?;
        let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
        let name = Path::new(path).file_name()?.to_str()?;
        let libc = name.starts_with("libc.so")
            || (name.starts_with("libc-") && name.ends_with(".so"))
            || name.starts_with("ld-musl-");
        libc.then(|| PathBuf::from(path))
    })
}

/// [`HostLinkInfo`] from the host tools as `run` runs them: `xcrun` (the one to ask) and
/// `sw_vers` on macOS, `ldd` (the one to ask) and `uname` elsewhere.
fn host_info_with(
    xcrun: Option<&Path>,
    ldd: &Path,
    run: &dyn Fn(&Path, &[&str]) -> ToolOutput,
) -> HostLinkInfo {
    let out = |prog: &Path, args: &[&str]| tool_text(run(prog, args));
    match xcrun {
        Some(xcrun) => HostLinkInfo {
            sdk_version: out(xcrun, &["--show-sdk-version"]),
            os_build: out(Path::new("sw_vers"), &["-buildVersion"]),
        },
        None => {
            // glibc prints its version on the first stdout line; musl prints to stderr.
            let sdk_version = match run(ldd, &["--version"]) {
                Ok((o, _)) if !o.is_empty() => o.lines().next().unwrap_or_default().to_string(),
                r => tool_text(r),
            };
            HostLinkInfo {
                sdk_version,
                os_build: out(Path::new("uname"), &["-r"]),
            }
        }
    }
}

/// Whether [`HostLinkInfo::os_build`] is keyed on a host running `os`: on macOS it is the OS
/// build, which the pre-key names; elsewhere it is the kernel release (`uname -r`),
/// which no link reads (the libc is `sdk_version`, the linker is keyed by content and version,
/// its environment by [`LINKER_ENV`]). Link identity treats it as informational everywhere.
fn os_build_keyed(os: &str) -> bool {
    os == "macos"
}

/// What the linker reads from the environment, keyed for linking units only: `LD_RUN_PATH`
/// (GNU ld writes it as `DT_RUNPATH` when no `-rpath` is given),
/// `COMPILER_PATH`/`GCC_EXEC_PREFIX`, which choose the `ld` the compiler driver runs,
/// `GNUTARGET`/`LDEMULATION`, GNU ld's default format and emulation, and what Nix's `cc` and
/// `ld` add to a link or leave out of it. rustc passes them through to the linker and records
/// none of them as an `# env-dep:`.
pub(crate) const LINKER_ENV: [&str; 17] = [
    "LD_RUN_PATH",
    "COMPILER_PATH",
    "GCC_EXEC_PREFIX",
    "GNUTARGET",
    "LDEMULATION",
    "NIX_LDFLAGS",
    "NIX_LDFLAGS_BEFORE",
    "NIX_LDFLAGS_AFTER",
    "NIX_LDFLAGS_FOR_BUILD",
    "NIX_CFLAGS_LINK",
    "NIX_CFLAGS_LINK_FOR_BUILD",
    "NIX_CFLAGS_COMPILE",
    "NIX_HARDENING_ENABLE",
    "NIX_DYNAMIC_LINKER",
    "NIX_DONT_SET_RPATH",
    "NIX_NO_SELF_RPATH",
    "NIX_SET_BUILD_ID",
];

/// The linker rustc runs without a `-C linker`: the one its `-C linker-flavor` stands for, else
/// the target spec's (`specs`, [`spec_values`]) or the one its flavor stands for, else the
/// target's own ([`target_linker`]) if it is installed, else `link.exe` for an MSVC target and
/// `cc` for any other.
fn default_linker(
    args: &RustcArgs,
    target: &str,
    specs: &[serde_json::Value],
    env: &[(String, String)],
) -> String {
    let flavor = codegen_values(&args.argv)
        .iter()
        .rev()
        .find_map(|v| flavor_linker(v.strip_prefix("linker-flavor=")?));
    let field = |k: &str| specs.iter().find_map(|s| s.get(k)?.as_str());
    flavor
        .or_else(|| field("linker"))
        .or_else(|| flavor_linker(field("linker-flavor")?))
        .map(str::to_string)
        .or_else(|| {
            target_linker(target)
                .filter(|l| resolve_program(Path::new(l), &args.cwd, env).is_some())
        })
        .unwrap_or_else(|| {
            let msvc = target.ends_with("-windows-msvc");
            if msvc { "link.exe" } else { "cc" }.into()
        })
}

/// The linker rustc runs for a linker flavor given without a linker.
fn flavor_linker(flavor: &str) -> Option<&'static str> {
    Some(match flavor {
        "gcc" | "gnu-cc" | "gnu-lld-cc" | "darwin-cc" | "darwin-lld-cc" | "unix-cc"
        | "wasm-lld-cc" => "cc",
        "ld.lld" | "ld64.lld" | "wasm-ld" | "lld-link" | "gnu-lld" | "darwin-lld" | "wasm-lld"
        | "msvc-lld" => "lld",
        "ld" | "gnu" | "darwin" | "unix" => "ld",
        "msvc" => "link.exe",
        "em" | "em-cc" if cfg!(windows) => "emcc.bat",
        "em" | "em-cc" => "emcc",
        "bpf" | "bpf-linker" => "bpf-linker",
        "llbc" => "llvm-bitcode-linker",
        "ptx" | "ptx-linker" => "rust-ptx-linker",
        _ => return None,
    })
}

/// The linker rustc runs for `target` without a `-C linker`, when it is a cross compiler with a
/// name of its own.
fn target_linker(target: &str) -> Option<String> {
    let arch = target.split('-').next()?;
    let named = match target {
        "hexagon-unknown-linux-musl" => "hexagon-unknown-linux-musl-clang",
        "hexagon-unknown-qurt" => "hexagon-clang",
        "aarch64-kmc-solid_asp3" => "aarch64-kmc-elf-gcc",
        "m68k-unknown-none-elf" => "m68k-linux-gnu-ld",
        "sparc-unknown-none-elf" => "sparc-elf-gcc",
        "x86_64-pc-cygwin" => "x86_64-pc-cygwin-gcc",
        "x86_64-lynx-lynxos178" => "x86_64-lynx-lynxos178-gcc",
        "powerpc64-sony-ps3" => "mold",
        "x86_64-unikraft-linux-musl" => "kraftld",
        "armv7-oe-linux-gnueabihf" => "arm-oe-linux-gnueabi-gcc",
        "bpfeb-unknown-none" | "bpfel-unknown-none" => "bpf-linker",
        t if t.starts_with("armv7a-kmc-") => "arm-kmc-eabi-gcc",
        t if t.contains("-nto-qnx") || t.ends_with("-qnx") => "qcc",
        t if t.ends_with("-uwp-windows-gnu") => "gcc",
        _ => "",
    };
    if !named.is_empty() {
        Some(named.into())
    } else if target.ends_with("-oe-linux-gnu") {
        Some(format!("{arch}-oe-linux-gcc"))
    } else if target.ends_with("-helenos") {
        let arch = match arch {
            "x86_64" => "amd64",
            "powerpc" => "ppc",
            a => a,
        };
        Some(format!("{arch}-helenos-gcc"))
    } else if target.ends_with("-windows-gnu") {
        Some(format!("{arch}-w64-mingw32-gcc"))
    } else if target.ends_with("-windows-gnullvm") {
        Some(format!("{arch}-w64-mingw32-clang"))
    } else if target.starts_with("avr-") {
        Some("avr-gcc".into())
    } else if target.starts_with("msp430-") {
        Some("msp430-elf-gcc".into())
    } else if target.starts_with("xtensa-esp") {
        Some(format!("xtensa-{}-elf-gcc", target.split('-').nth(1)?))
    } else if target.ends_with("-esp-espidf") {
        Some("riscv32-esp-elf-gcc".into())
    } else {
        None
    }
}

/// Pre-key: everything known before compiling. See the module docs and the design spec.
///
/// Covers the toolchain fingerprint (plus the cross-target std listing, any `--sysroot`
/// override's std listing and source dirs, and target spec JSON), argv split at the roots (the
/// wrapper's sysroot source remaps for this toolchain, at their fixed leading positions, keyed
/// under their own fields by hash; whether each source dir is used; a dir's path too if any
/// other remap overlaps it; link-only options only for a unit that links,
/// [`crate::args::link_only_positions`]; never the terminal's width), the allowlisted
/// environment ([`allowed_env`], split the same way),
/// the cwd (split too: it is the checkout root when there is one), the crate root and
/// `--extern` contents, native libraries, the archives an rlib may bundle
/// ([`bundled_archives`]); for linking units also every file in the native
/// search dirs, files named by link args, linker identity and host link info; and clippy
/// configuration for clippy runs (`clippy`: the compile's tools are `[clippy-driver, rustc]`;
/// not decided by the environment, which cargo-clippy gives every rustc it spawns). Values are
/// hashed as [`Token`]s, so no text collides with a root. When a remap other than the wrapper's
/// exact prefix touches a root ([`user_remap_overlaps`]), the roots themselves (as spelled too)
/// are keyed: the unit is bound to them ([`bound_to_roots`]).
pub fn prekey(
    tc: &Toolchain,
    args: &RustcArgs,
    env: &[(String, String)],
    extra_env: &[String],
    clippy: bool,
    hc: &HashCache,
    link: &LinkMemo,
) -> io::Result<Digest> {
    let roots = Roots::of(args, env);
    prekey_at(&roots, tc, args, env, extra_env, clippy, hc, link)
}

/// [`prekey`] of an invocation whose [`Roots::of`] are `roots`.
#[allow(clippy::too_many_arguments)]
pub fn prekey_at(
    roots: &Roots,
    tc: &Toolchain,
    args: &RustcArgs,
    env: &[(String, String)],
    extra_env: &[String],
    clippy: bool,
    hc: &HashCache,
    link: &LinkMemo,
) -> io::Result<Digest> {
    let mut h = Feed::new("mmrc.prekey.v1");

    // Outputs then carry the user's rewrite of a root's path, which no placeholder undoes.
    if bound_to_roots(args, roots, tc) {
        literal_roots(&mut h, roots, ["user-remap-target", "user-remap-src"]);
    }

    // Output the same on every host: the tools apart from their host, the target's std and
    // how this host writes paths (rustc hashes a file's name by the components its host
    // splits it into).
    match host_free_identity(tc, args)? {
        Some(id) => {
            h.bytes("toolchain-host-free", &id);
            h.str(
                "path-style",
                if windows_paths() { "windows" } else { "unix" },
            );
        }
        None => {
            h.bytes("toolchain", &tc.fingerprint);
            // The linker pieces only some links run (`rust-lld`, the `rust-objcopy` that strips).
            if args.links_executable() && runs_link_tools(&args.argv, &tc.host) {
                h.bytes("toolchain-link-tools", &tc.link_tools);
            }
        }
    }
    // `native` is this machine's CPU, which the fingerprint doesn't name.
    // A target spec's `"cpu": "native"` too.
    if wants_native_cpu(&args.argv) || spec_wants_native_cpu(args, env, tc)? {
        h.str("native-cpu", &native_cpu(tc, args)?);
    }
    target_spec(&mut h, args, env, tc, hc)?;
    host_plugin_files(&mut h, args, tc, hc)?;
    let std_name = target_lib_name(args, tc);
    // A cross target's std lives outside the host fingerprint.
    if args.target.as_deref().is_some_and(|t| t != tc.host) {
        std_listing(
            &mut h,
            &tc.sysroot.join("lib/rustlib").join(&std_name).join("lib"),
            hc,
        )?;
    }
    // A `--sysroot` override supplies core/std itself; those rlibs are not in the `.d`.
    for sysroot in sysroot_flags(&args.argv) {
        let dir = args.cwd.join(sysroot);
        h.path("sysroot-flag", &dir);
        std_listing(
            &mut h,
            &dir.join("lib/rustlib").join(&std_name).join("lib"),
            hc,
        )?;
        // Its source dirs decide how std spans render, as the toolchain's do.
        for src in &SYSROOT_SRCS {
            h.str("sysroot-flag-src", &src.presence(&dir));
        }
    }

    // The wrapper's sysroot source remaps for this toolchain
    // ([`SYSROOT_SRCS`]) are keyed under their own fields, by hash and not the sysroot path
    // (which differs between machines), only at the fixed leading positions where the wrapper
    // inserts them ([`argv_fields`]). The same text anywhere else (a user remap, a flag's value)
    // is an ordinary argument, path included.
    // The twins follow from the roots and the user's remaps, both keyed, and make an
    // overlay's outputs those of a plain build: not keyed, so the two share.
    let prefix = exact_prefix(args, roots, tc);
    let mut unkeyed = prefix.clone().map_or_else(Vec::new, |(_, u)| u);
    // A build in a terminal, in a pipe or in a window of another width share. A stored
    // diagnostic replays wrapped as the build that stored it had it, as cargo's own do.
    unkeyed.extend(crate::args::diagnostic_width_positions(&args.argv));
    // The linker and its arguments change only what a link writes: a unit that doesn't link
    // shares its key with the same unit linked otherwise.
    if !args.links_executable() {
        unkeyed.extend(crate::args::link_only_positions(&args.argv));
    }
    let fields: Vec<ArgField> = argv_fields(&args.argv, &tc.sysroot)
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !unkeyed.contains(i))
        .map(|(_, f)| f)
        .collect();
    let lead = fields
        .iter()
        .take_while(|f| matches!(f, ArgField::SysrootRemap(..)))
        .count();
    // A source dir the wrapper remaps to the toolchain's own commit (a real dir, no link)
    // keys as an absent one: rustc writes the same code and diagnostics either way
    // ([`crate::toolchain::src_identity`]; for the crate hash see [`Srcs`]). Any other state is
    // keyed as it is.
    let neutral: Vec<&str> = SYSROOT_SRCS
        .iter()
        .filter(|src| {
            let wrapper_remapped = fields[..lead]
                .iter()
                .any(|f| *f == ArgField::SysrootRemap(src.remap_field, &tc.commit));
            let dir = tc.sysroot.join(src.dir);
            !dir.exists()
                || (wrapper_remapped
                    && crate::toolchain::is_commit_hash(&tc.commit)
                    && std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()))
        })
        .map(|src| src.remap_field)
        .collect();
    let keyed: Vec<&ArgField> = fields
        .iter()
        .filter(|f| !matches!(f, ArgField::SysrootRemap(field, _) if neutral.contains(field)))
        .collect();
    h.count("argv", keyed.len());
    for f in keyed {
        match f {
            ArgField::SysrootRemap(field, hash) => h.str(field, hash),
            ArgField::Arg(a) => h.norm("arg", a, roots),
        }
    }
    for src in &SYSROOT_SRCS {
        let dir = tc.sysroot.join(src.dir);
        // Whether rustc uses the dir (it needs a confirm file): a forged first argument on a
        // machine without it must not key like the wrapper's remap.
        if neutral.contains(&src.remap_field) {
            h.tag(src.present_field);
        } else {
            h.str(src.present_field, &src.presence(&tc.sysroot));
        }
        // Another remap that overlaps the dir (contains it, or lies inside it): where the
        // sysroot is decides which remap those paths get. Component-wise, as
        // rustc's `Path::strip_prefix` matches.
        let covers = |from: &str| dir.starts_with(from) || Path::new(from).starts_with(&dir);
        let user = prefix.as_ref().map_or(lead, |(len, _)| *len).max(lead);
        if user_remap_froms(&args.argv[user..]).any(covers) {
            h.path(src.dir_field, &dir);
        } else if user_remap_froms(&args.argv[lead..user]).any(covers) {
            // Only the wrapper's exact prefix covers it (a toolchain inside
            // the checkout): its place relative to the roots decides those paths, as for any
            // other path the key splits at the roots.
            h.tag(src.dir_field);
            h.norm_path("sysroot-src-dir-at-roots", &dir, roots);
        }
    }

    let kenv = allowed_env(env, extra_env, clippy);
    h.count("env", kenv.len());
    for (k, v) in &kenv {
        h.str("env-name", k);
        h.norm("env-value", v, roots);
    }

    h.norm_path("cwd", &args.cwd, roots);

    let input = args
        .input
        .as_deref()
        .ok_or_else(|| invalid("rustc invocation has no input file"))?;
    h.bytes("input", &hc.hash_file(input)?);

    let externs: Vec<(&str, &Path)> = args
        .externs
        .iter()
        .filter_map(|e| Some((e.name.as_str(), e.path.as_deref()?)))
        .collect();
    h.count("externs", externs.len());
    for (name, p) in externs {
        h.str("extern-name", name);
        h.norm_path("extern-path", p, roots);
        h.bytes("extern-hash", &hc.hash_file(p)?);
    }

    // What the target specs bring into a link.
    let specs = match args.links_executable() {
        true => spec_values(args, env, tc)?,
        false => Vec::new(),
    };
    // Hashed for every crate type, not only linking ones: `-l static=` libraries are bundled
    // into rlibs and staticlibs, and rustc's dep-info does not list them.
    if !args.native_libs.is_empty() {
        native_libs(&mut h, args, env, &specs, hc, roots)?;
    }
    if !args.links_executable() {
        bundled_archives(&mut h, args, env, hc, roots)?;
    }

    let own_lld = links_with_own_lld(args, tc);
    let target = args.target.as_deref().unwrap_or(&tc.host);
    let msvc = !own_lld && target.ends_with("-windows-msvc");
    if args.links_executable() {
        link_inputs(&mut h, args, env, &specs, hc, roots)?;
        // Whichever linker runs: rustc gives it the libraries of the MSVC tools and SDK it finds.
        if msvc {
            msvc_linker(&mut h, target, hc)?;
            for var in MSVC_ENV {
                h.str("msvc-env-name", var);
                match lookup(env, var) {
                    Some(v) => h.norm("msvc-env-value", v, roots),
                    None => h.tag("msvc-env-unset"),
                }
            }
        }
        let default = default_linker(args, target, &specs, env);
        // `link.exe` as rustc finds it, keyed above.
        let found = cfg!(windows) && msvc && args.linker.is_none() && default == "link.exe";
        // The toolchain's own linker, which the toolchain's identity covers.
        if own_lld {
            h.tag("linker-own-lld");
        } else if !found
            && let Some(driver) = linker_identity(&mut h, args, &default, env, hc, link)?
        {
            driver_ld(&mut h, &driver, args, env, &specs, hc)?;
            if !msvc {
                for (name, file) in default_libs(&driver, args, target, &specs, env, link) {
                    h.str("default-lib", &name);
                    h.bytes("default-lib-hash", &hc.hash_file(&file)?);
                }
            }
        }
        for var in LINKER_ENV {
            h.str("linker-env-name", var);
            match lookup(env, var) {
                Some(v) => h.norm("linker-env-value", v, roots),
                None => h.tag("linker-env-unset"),
            }
        }
        if !own_lld {
            let host = link.host_link_info(env);
            h.str("sdk-version", &host.sdk_version);
            if os_build_keyed(std::env::consts::OS) {
                h.str("os-build", &host.os_build);
            }
        }
    }

    if clippy {
        clippy_config(&mut h, args, env, hc, roots)?;
    }

    Ok(h.finish())
}

/// The targets whose units rustc links with the toolchain's own `rust-lld` (or, for WASI
/// preview 2, its `wasm-component-ld`) and the target std's self-contained objects, running
/// nothing of the host's: what such a unit writes depends on the toolchain and the target
/// only.
pub const OWN_LLD_TARGETS: &[&str] = &[
    "wasm32-unknown-unknown",
    "wasm32v1-none",
    "wasm64-unknown-unknown",
    "wasm32-wasip1",
    "wasm32-wasip1-threads",
    "wasm32-wasip2",
    "x86_64-unknown-none",
    "aarch64-unknown-none",
    "aarch64-unknown-none-softfloat",
    "loongarch64-unknown-none",
    "loongarch64-unknown-none-softfloat",
    "riscv32i-unknown-none-elf",
    "riscv32im-unknown-none-elf",
    "riscv32imc-unknown-none-elf",
    "riscv32imac-unknown-none-elf",
    "riscv32imafc-unknown-none-elf",
    "riscv64gc-unknown-none-elf",
    "riscv64imac-unknown-none-elf",
    "thumbv6m-none-eabi",
    "thumbv7m-none-eabi",
    "thumbv7em-none-eabi",
    "thumbv7em-none-eabihf",
    "thumbv8m.base-none-eabi",
    "thumbv8m.main-none-eabi",
    "thumbv8m.main-none-eabihf",
    "armv7a-none-eabi",
    "armv7a-none-eabihf",
    "armv7r-none-eabi",
    "armv7r-none-eabihf",
    "armebv7r-none-eabi",
    "armebv7r-none-eabihf",
    "armv8r-none-eabihf",
    "x86_64-unknown-uefi",
    "aarch64-unknown-uefi",
    "i686-unknown-uefi",
];

/// Whether `args` (compiled with `tc`) links, if it links, with the toolchain's own linker
/// only: its target is one of [`OWN_LLD_TARGETS`] and nothing chooses another linker
/// (`-C linker`, `-C linker-flavor`, `-C link-self-contained`).
pub fn links_with_own_lld(args: &RustcArgs, tc: &Toolchain) -> bool {
    args.linker.is_none() && argv_links_with_own_lld(&args.argv, &tc.host)
}

/// [`links_with_own_lld`] from the command line `argv` alone, for a toolchain of host `host`
/// (the target when `argv` names none).
pub fn argv_links_with_own_lld(argv: &[String], host: &str) -> bool {
    let targets = crate::args::flag_values(argv, &["--target"]);
    let target = targets.last().map_or(host, |t| t.as_str());
    OWN_LLD_TARGETS.contains(&target)
        && !codegen_values(argv).iter().any(|v| {
            v.starts_with("linker=")
                || v.starts_with("linker-flavor")
                || v.starts_with("link-self-contained")
        })
}

/// Whether linking with command line `argv` (compiled with a toolchain of host `host`, the
/// target when `argv` names none) may run the toolchain's own linker pieces
/// ([`Toolchain::link_tools`]). For an Apple target rustc links with the system's `cc` and
/// `ld`, and runs a piece only to strip (`rust-objcopy`): without `-C strip` and with nothing
/// choosing a linker, none runs. So two installs of one release whose pieces differ (rustup's
/// llvm-tools brings the library `rust-objcopy` loads) link such a unit alike. For any other
/// target the default linker may be the toolchain's `rust-lld`: yes.
pub fn runs_link_tools(argv: &[String], host: &str) -> bool {
    let targets = crate::args::flag_values(argv, &["--target"]);
    let target = targets.last().map_or(host, |t| t.as_str());
    let apple = !target.ends_with(".json") && target.contains("-apple-");
    let mut options = codegen_values(argv);
    options.extend(crate::args::flag_values(argv, &["-Z"]));
    !apple
        || !linker_choice_args(argv).is_empty()
        || options.iter().any(|v| {
            let (name, value) = v.split_once('=').unwrap_or((v, ""));
            match name.replace('_', "-").as_str() {
                "strip" => value != "none",
                "link-arg" | "link-args" | "link-dead-code" => false,
                name => name.starts_with("link"),
            }
        })
}

/// Whether what `args` writes depends on its toolchain's release and target, not on the
/// machine's host: a built-in target, no `--sysroot`, no codegen backend or LLVM plugin of
/// the host's, and nothing linked unless with the toolchain's own linker
/// ([`links_with_own_lld`]). A proc-macro or dylib it loads is keyed by its contents, which
/// differ by host; and every crate that loaded one records that build's hash, which its
/// dependents key by content in turn.
pub fn output_host_free(args: &RustcArgs, tc: &Toolchain) -> bool {
    !args.target.as_deref().is_some_and(|t| t.ends_with(".json"))
        && sysroot_flags(&args.argv).is_empty()
        && host_plugins(&args.argv).is_empty()
        && (!args.links_executable() || links_with_own_lld(args, tc))
}

/// What the key names `tc` by for `args` when its output is the same on every host
/// ([`output_host_free`], [`crate::toolchain::host_free`]): the target identity
/// ([`crate::toolchain::target_identity`]: the tools apart from their host, the target, its
/// std's contents). `None`: the host's own fingerprint.
pub fn host_free_identity(tc: &Toolchain, args: &RustcArgs) -> io::Result<Option<Digest>> {
    if !output_host_free(args, tc) || !crate::toolchain::host_free(tc) {
        return Ok(None);
    }
    let target = args.target.as_deref().unwrap_or(&tc.host);
    crate::toolchain::target_identity(tc, target, crate::toolchain::digests())
}

/// A sysroot source dir the wrapper remaps to a path-free prefix.
pub struct SysrootSrc {
    /// The dir, relative to the sysroot.
    pub dir: &'static str,
    /// The remap's target before the commit hash.
    pub to: &'static str,
    /// The file rustc requires under `dir` before it uses it (`real_source_base_dir`).
    confirm: &'static str,
    remap_field: &'static str,
    dir_field: &'static str,
    present_field: &'static str,
}

/// The wrapper inserts `--remap-path-prefix=<sysroot>/<dir>=<to><commit hash>` for each of
/// these whose dir exists, in this order, as the first rustc arguments: rust-src (std) and
/// rustc-dev's sources (`rustc_private` crates).
pub const SYSROOT_SRCS: [SysrootSrc; 2] = [
    SysrootSrc {
        dir: "lib/rustlib/src/rust",
        to: "/rustc/",
        confirm: "library/std/src/lib.rs",
        remap_field: "rust-src-remap",
        dir_field: "rust-src-dir",
        present_field: "rust-src-present",
    },
    SysrootSrc {
        dir: "lib/rustlib/rustc-src/rust",
        to: "/rustc-dev/",
        confirm: "compiler/rustc/src/main.rs",
        remap_field: "rustc-src-remap",
        dir_field: "rustc-src-dir",
        present_field: "rustc-src-present",
    },
];

impl SysrootSrc {
    /// Whether `<sysroot>/<dir>` is a dir, whether it has rustc's confirm file, and the
    /// symlink's target if it is one. The target is a conservative superset: no rustc measured
    /// (1.100.1) puts a symlinked dir's destination in its outputs, but one that resolved the
    /// link would render paths the wrapper's remap doesn't cover.
    fn presence(&self, sysroot: &Path) -> String {
        let dir = sysroot.join(self.dir);
        // `{:?}`: `None` for no symlink can't be confused with any target.
        let link = std::fs::read_link(&dir).ok();
        format!(
            "{}{} {link:?}",
            u8::from(dir.is_dir()),
            u8::from(dir.join(self.confirm).is_file()),
        )
    }

    /// The commit hash if `arg` is the wrapper's remap of this dir under `sysroot`.
    fn remap_hash<'a>(&self, arg: &'a str, sysroot: &Path) -> Option<&'a str> {
        let from = sysroot.join(self.dir);
        let hash = arg
            .strip_prefix("--remap-path-prefix=")?
            .strip_prefix(from.to_str()?)?
            .strip_prefix('=')?
            .strip_prefix(self.to)?;
        crate::toolchain::is_commit_hash(hash).then_some(hash)
    }
}

/// Which [`SYSROOT_SRCS`] dirs a toolchain has. rustc looks std's sources up in them, and a
/// crate that uses a std macro gets another crate hash where they are than where they aren't,
/// remapped or not: both are good compiles of it and share a key, but what was built against
/// one doesn't fit the other.
pub type Srcs = [bool; 2];

/// The [`Srcs`] of the toolchain at `sysroot`.
pub fn srcs_at(sysroot: &Path) -> Srcs {
    SYSROOT_SRCS
        .each_ref()
        .map(|s| sysroot.join(s.dir).is_dir())
}

/// The [`Srcs`] of the toolchain that the wrapper made `args` for, by the remaps it put first.
pub fn srcs_of(args: &[String]) -> Srcs {
    let mut left = args.iter();
    let mut next = left.next();
    SYSROOT_SRCS.each_ref().map(|s| {
        let found = next
            .and_then(|a| a.strip_prefix("--remap-path-prefix="))
            .and_then(|v| v.rsplit_once('='))
            .is_some_and(|(from, to)| {
                (from.strip_suffix(s.dir)).is_some_and(|h| h.ends_with(['/', '\\']))
                    && (to.strip_prefix(s.to)).is_some_and(crate::toolchain::is_commit_hash)
            });
        if found {
            next = left.next();
        }
        found
    })
}

/// How [`prekey`] hashes one argv entry.
#[derive(Debug, PartialEq, Eq)]
enum ArgField<'a> {
    /// The wrapper's remap of a [`SysrootSrc`]: its field and the commit hash.
    SysrootRemap(&'static str, &'a str),
    /// Anything else, split at the roots.
    Arg(&'a str),
}

/// `argv` as [`prekey`] hashes it: the wrapper's [`SYSROOT_SRCS`] remaps for `sysroot` only at
/// the leading positions where it inserts them (each one present takes the next position, in
/// [`SYSROOT_SRCS`] order); every other entry is an [`ArgField::Arg`].
fn argv_fields<'a>(argv: &'a [String], sysroot: &Path) -> Vec<ArgField<'a>> {
    let mut out = Vec::with_capacity(argv.len());
    for src in &SYSROOT_SRCS {
        if let Some(hash) = argv.get(out.len()).and_then(|a| src.remap_hash(a, sysroot)) {
            out.push(ArgField::SysrootRemap(src.remap_field, hash));
        }
    }
    let lead = out.len();
    out.extend(argv[lead..].iter().map(|a| ArgField::Arg(a)));
    out
}

/// The (from, to) of every `--remap-path-prefix` in `argv` (`=` or two-argument form; rustc
/// splits at the last `=`).
fn remap_pairs(argv: &[String]) -> impl Iterator<Item = (&str, &str)> {
    argv.iter()
        .enumerate()
        .filter_map(|(i, a)| match a.strip_prefix("--remap-path-prefix") {
            Some("") => argv.get(i + 1).map(String::as_str),
            Some(v) => v.strip_prefix('='),
            None => None,
        })
        .filter_map(|v| v.rsplit_once('='))
}

/// The `from` of every `--remap-path-prefix` in `argv`.
fn user_remap_froms(argv: &[String]) -> impl Iterator<Item = &str> {
    remap_pairs(argv).map(|(from, _)| from)
}

/// The remaps the wrapper puts first after the tools, before any user argument, in this
/// order, as (from, to):
/// - for each [`SYSROOT_SRCS`] dir that exists, `<sysroot>/<dir>` to `<to><hash>`, where the
///   sysroot is the last `--sysroot` argument if any, else `sysroot` (`rustc --print sysroot`),
///   and the hash is the rustc's commit hash (none without a hash or a sysroot);
/// - the effective `CARGO_HOME` of `roots` to its real one ([`cargo_home`]): itself
///   without an overlay, the real one from an overlay. rustc marks the registry and
///   git crates' paths remapped, here as on a peer that maps its scratch dir back, so both
///   write the same bytes. In an overlay (or a link to the real one) the real one to itself
///   comes first ([`home_identity`]): rustc's working dir for a registry or git crate is its
///   package dir with the links resolved, under the real `CARGO_HOME`, and is then remapped
///   as in a plain build;
/// - the checkout of `roots` to [`REMAP_SRC`] and its target dir to [`REMAP_TARGET`], for
///   those it has, the deeper root's last: the target dir's after the checkout's when
///   they are disjoint, equal, or the target dir is inside the checkout; the checkout's after
///   the target dir's when the checkout is inside the target dir.
///
/// - before those, the dir of a package outside the workspace ([`Roots::package`]) to itself;
///
/// - Right after the `CARGO_HOME` element and only in an overlay: each user remap
///   of `args` that covers the real `CARGO_HOME` again, rewritten onto the overlay's path
///   ([`home_twins`]), so overlay sources get the user's rewrite as the real ones do in a
///   plain build;
///
/// rustc applies the last matching remap, so a user remap that matches a path wins over these,
/// and each root's paths get that root's remap even inside the other root, as the
/// key's root tokens ([`Roots::tokens`], longest root first) read them. `args` are the user's
/// (without this prefix).
pub fn wrapper_remaps(
    args: &RustcArgs,
    roots: &Roots,
    sysroot: Option<&Path>,
    hash: Option<&str>,
) -> Vec<(PathBuf, String)> {
    wrapper_remaps_for(args, roots, sysroot, hash, &args.argv)
}

/// [`wrapper_remaps`] with the user's arguments `user` (for the twins).
fn wrapper_remaps_for(
    args: &RustcArgs,
    roots: &Roots,
    sysroot: Option<&Path>,
    hash: Option<&str>,
    user: &[String],
) -> Vec<(PathBuf, String)> {
    let (mut out, roots_remaps) = wrapper_remap_parts(args, roots, sysroot, hash);
    out.extend(home_twins(roots, user));
    out.extend(roots_remaps);
    out
}

/// Remaps (before the twins, after them): [`wrapper_remap_parts`].
type RemapParts = (Vec<(PathBuf, String)>, Vec<(PathBuf, String)>);

/// [`wrapper_remaps`] but the twins ([`home_twins`]): the remaps before them (the sysroot
/// source dirs, then the `CARGO_HOME` element) and those after them (the roots).
fn wrapper_remap_parts(
    args: &RustcArgs,
    roots: &Roots,
    sysroot: Option<&Path>,
    hash: Option<&str>,
) -> RemapParts {
    let mut out = Vec::new();
    let sysroot = match sysroot_flags(&args.argv).last() {
        Some(s) => Some(args.cwd.join(s)),
        None => sysroot.map(Path::to_path_buf),
    };
    if let (Some(sysroot), Some(hash)) = (sysroot, hash) {
        for src in &SYSROOT_SRCS {
            let dir = sysroot.join(src.dir);
            if dir.is_dir() {
                out.push((dir, format!("{}{hash}", src.to)));
            }
        }
    }
    // Not UTF-8: no element (the key's exact-prefix check builds the same list).
    if let Some((from, to)) = &roots.cargo_home
        && let Some(real) = to.to_str()
    {
        if from != to {
            out.push((to.clone(), real.to_string()));
        }
        out.push((from.clone(), real.to_string()));
    }
    let mut after = Vec::new();
    if let Some(p) = &roots.package
        && let Some(text) = p.to_str()
    {
        after.push((p.clone(), text.to_string()));
    }
    let src = roots
        .src
        .as_ref()
        .map(|s| (s.clone(), REMAP_SRC.to_string()));
    let target = roots
        .target
        .as_ref()
        .map(|t| (t.clone(), REMAP_TARGET.to_string()));
    // The deeper root's remap last, so that it wins for its own paths.
    let checkout_inside_target = matches!(
        (&roots.src, &roots.target),
        (Some(s), Some(t)) if s != t && s.starts_with(t)
    );
    if checkout_inside_target {
        after.extend(target.into_iter().chain(src));
    } else {
        after.extend(src.into_iter().chain(target));
    }
    (out, after)
}

/// In an overlay (effective `CARGO_HOME` `L`, real `R`), for each user remap in
/// `user` (in order) whose absolute FROM is `R`, inside it, or an ancestor of it (by whole
/// components, as rustc matches), a twin rustc applies to `L`'s paths the same way: FROM
/// `R/sub` becomes `L/sub` (same TO); FROM an ancestor `A` of `R` becomes `L` with TO
/// `TO/<R minus A>`. Placed after the `CARGO_HOME` element, a twin wins over it for the paths
/// its original would have rewritten under `R`, and the last matching twin is the last matching
/// original's, as in a plain build. A user remap whose FROM covers `L` itself would still win
/// over every twin: [`user_remap_overlaps`] binds such units instead. Empty outside an overlay.
fn home_twins(roots: &Roots, user: &[String]) -> Vec<(PathBuf, String)> {
    let Some((l, r)) = roots.cargo_home.as_ref().filter(|(l, r)| l != r) else {
        return Vec::new();
    };
    remap_pairs(user)
        .filter_map(|(from, to)| {
            let from = lexical(Path::new(from));
            if !from.is_absolute() {
                return None;
            }
            if let Ok(rest) = from.strip_prefix(r) {
                let twin = if rest.as_os_str().is_empty() {
                    l.clone()
                } else {
                    l.join(rest)
                };
                Some((twin, to.to_string()))
            } else if let Ok(rest) = r.strip_prefix(&from) {
                Some((l.clone(), Path::new(to).join(rest).to_str()?.to_string()))
            } else {
                None
            }
        })
        .collect()
}

/// Whether a `--remap-path-prefix` in `args` that mmrc can't account
/// for touches a root of `roots` (the checkout or the target dir), so that outputs carry that
/// remap's rewrite of the root's paths and the unit must be keyed to the literal roots.
///
/// mmrc accounts only for an exact prefix: when `args` starts with exactly
/// [`wrapper_remaps`] for this request's toolchain `tc` (its sysroot, and its commit hash) and
/// `roots`, those leading entries don't count. Every other `--remap-path-prefix`, wherever it is
/// and whatever its text (the same text as the wrapper's included), counts when its FROM is
/// absolute and is a root, an ancestor of one or inside one, by whole path components (as
/// rustc matches a prefix); or when it is an overlay's path or an ancestor of it,
/// which would win over the twins ([`home_twins`]). If the prefix isn't exact, nothing in it
/// is exempt. `-Z remap-cwd-prefix` is a remap from the working directory, after all others.
pub fn user_remap_overlaps(args: &RustcArgs, roots: &Roots, tc: &Toolchain) -> bool {
    let exempt = wrapper_prefix_len(args, roots, tc).unwrap_or(0);
    let cwd = (crate::args::flag_values(&args.argv, &["-Z"]).iter())
        .any(|v| v.starts_with("remap-cwd-prefix="))
        .then(|| args.cwd.to_str())
        .flatten();
    let froms = user_remap_froms(&args.argv[exempt..]).chain(cwd);
    froms.into_iter().any(|from| {
        let from = Path::new(from);
        from.is_absolute()
            && ([&roots.target, &roots.src]
                .into_iter()
                .flatten()
                .any(|root| root.starts_with(from) || from.starts_with(root))
                || roots
                    .aliases
                    .iter()
                    .any(|(alias, _)| alias.starts_with(lexical(from))))
    })
}

/// The number of arguments of the exact [`wrapper_remaps`] prefix (for `tc`'s sysroot
/// and commit hash, and `roots`) that `args` starts with, or `None` if it doesn't start with
/// exactly that prefix.
pub fn wrapper_prefix_len(args: &RustcArgs, roots: &Roots, tc: &Toolchain) -> Option<usize> {
    exact_prefix(args, roots, tc).map(|(len, _)| len)
}

/// [`wrapper_prefix_len`], and the positions in it that are not keyed: the twins
/// ([`home_twins`]) and the real `CARGO_HOME`'s remap to itself ([`home_identity`]). The twins
/// follow from the user's remaps after the prefix, so each possible twin count is tried. The
/// remaps around them are made once (each sysroot source dir is looked up once per call),
/// and the twins sit right after those before them, wherever those end (no `CARGO_HOME`
/// element when the real one is not UTF-8).
fn exact_prefix(args: &RustcArgs, roots: &Roots, tc: &Toolchain) -> Option<(usize, Vec<usize>)> {
    let hash = Some(tc.commit.as_str()).filter(|h| crate::toolchain::is_commit_hash(h));
    let text = |remaps: &[(PathBuf, String)]| -> Option<Vec<String>> {
        remaps
            .iter()
            .map(|(from, to)| Some(format!("--remap-path-prefix={}={to}", from.to_str()?)))
            .collect()
    };
    let (before, after) = wrapper_remap_parts(args, roots, Some(&tc.sysroot), hash);
    let (before, after) = (text(&before)?, text(&after)?);
    let argv = &args.argv;
    if !argv.starts_with(&before) {
        return None;
    }
    let (at, base) = (before.len(), before.len() + after.len());
    let identity = home_identity(roots).then(|| at - 2);
    let candidates = remap_pairs(argv).count();
    (0..=candidates).find_map(|t| {
        let user = argv.get(base + t..)?;
        let twins = text(&home_twins(roots, user))?;
        (twins.len() == t && argv[at..].starts_with(&twins) && argv[at + t..].starts_with(&after))
            .then(|| (base + t, identity.into_iter().chain(at..at + t).collect()))
    })
}

/// Whether the wrapper's prefix for `roots` has the real `CARGO_HOME`'s remap to itself
/// before the `CARGO_HOME` element: the effective one is another path (an overlay, or a link
/// to the real one) and the real one is UTF-8. It makes the compile's output that of a plain
/// build with the real one, whose own element is that remap: it is not keyed, so the two share.
fn home_identity(roots: &Roots) -> bool {
    roots
        .cargo_home
        .as_ref()
        .is_some_and(|(effective, real)| effective != real && real.to_str().is_some())
}

/// Whether the unit is keyed to its literal roots: a remap mmrc can't account for touches
/// one ([`user_remap_overlaps`]). A root with a `..` component is not bound: rustc
/// matches remaps and the key matches roots by the same components, `..` included.
pub fn bound_to_roots(args: &RustcArgs, roots: &Roots, tc: &Toolchain) -> bool {
    user_remap_overlaps(args, roots, tc)
}

/// The values of every `-C` (`-C x`, `-Cx`, `--codegen x`, `--codegen=x`, the end of a short
/// cluster) option in `argv`, as rustc reads them ([`crate::args::flag_values`]).
fn codegen_values(argv: &[String]) -> Vec<String> {
    crate::args::flag_values(argv, &["-C", "--codegen"])
}

/// The options of `argv` that have rustc load host code into the compile: each
/// `-Z codegen-backend=` and `-Z llvm-plugins=`.
pub(crate) fn host_plugins(argv: &[String]) -> Vec<String> {
    crate::args::flag_values(argv, &["-Z"])
        .into_iter()
        .filter(|v| v.starts_with("codegen-backend=") || v.starts_with("llvm-plugins="))
        .collect()
}

/// The contents of what [`host_plugins`] names, which dep-info leaves out: files, and for a
/// backend given by name the sysroot's `librustc_codegen_<name>*` (not in the toolchain's
/// fingerprint, which matters for one built locally).
fn host_plugin_files(
    h: &mut Feed,
    args: &RustcArgs,
    tc: &Toolchain,
    hc: &HashCache,
) -> io::Result<()> {
    for opt in host_plugins(&args.argv) {
        let (name, value) = opt.split_once('=').unwrap_or((&opt, ""));
        let backend = name == "codegen-backend";
        let plugins = value.split_whitespace().filter(|_| !backend);
        for v in backend.then_some(value).into_iter().chain(plugins) {
            let p = args.cwd.join(v);
            if p.is_file() {
                h.bytes("host-plugin", &hc.hash_file(&p)?);
            } else if backend {
                let rustlib = tc.sysroot.join("lib/rustlib").join(&tc.host);
                let lib = format!("rustc_codegen_{v}");
                h.str("codegen-backend", v);
                dir_files(h, &rustlib.join("codegen-backends"), hc, |f| {
                    f.contains(&lib)
                })?;
            }
        }
    }
    for f in option_files(args) {
        h.bytes("option-file", &hc.hash_file(&f)?);
    }
    Ok(())
}

/// The files the values of `-C` and `-Z` options name and dep-info leaves out
/// (`-Zsanitizer-ignorelist=`, `-Zsanitizer-dataflow-abilist=`, `-Cllvm-args=-x=<file>`,
/// `-Zoffload=Host=<file>`): each value, and each of its `,`- or space-separated parts, whole
/// and after its last `=`, that is a file. The linker's options ([`link_inputs`]) and
/// [`host_plugins`] have their own fields.
pub(crate) fn option_files(args: &RustcArgs) -> Vec<PathBuf> {
    let mut named: Vec<String> = Vec::new();
    for opt in crate::args::flag_values(&args.argv, &["-C", "--codegen", "-Z"]) {
        let Some((name, value)) = opt.split_once('=') else {
            continue;
        };
        if matches!(
            name,
            "link-arg"
                | "link-args"
                | "linker"
                | "pre-link-arg"
                | "pre-link-args"
                | "codegen-backend"
                | "llvm-plugins"
        ) {
            continue;
        }
        let parts = value.split(|c: char| c == ',' || c.is_whitespace());
        for part in std::iter::once(value).chain(parts) {
            let after = part.rsplit_once('=').map(|(_, f)| f);
            for f in std::iter::once(part).chain(after) {
                if !f.is_empty() && !named.iter().any(|n| n == f) {
                    named.push(f.to_string());
                }
            }
        }
    }
    (named.into_iter().map(|f| args.cwd.join(f)))
        .filter(|p| p.is_file())
        .collect()
}

/// Whether `argv` asks for the host's own CPU: any `-C target-cpu=native` or
/// `-Z tune-cpu=native`, however spelled (cargo turns `RUSTFLAGS`, `build.rustflags` and
/// `cargo rustc -- ...` into such arguments). Any occurrence counts, a superset of the last one
/// winning.
pub(crate) fn wants_native_cpu(argv: &[String]) -> bool {
    crate::args::flag_values(argv, &["-C", "--codegen", "-Z"])
        .into_iter()
        .any(|v| v == "target-cpu=native" || v == "tune-cpu=native")
}

/// [`native_cpu`]'s memo: (rustc, toolchain fingerprint, `--target`) to its answer.
type NativeMemo = HashMap<(PathBuf, Digest, Option<String>), Arc<String>>;

static NATIVE_CPU: Mutex<Option<NativeMemo>> = Mutex::new(None);

/// The host CPU as `tc`'s rustc resolves `-C target-cpu=native` for this compile's
/// target: the output of `<sysroot>/bin/rustc --print cfg --print target-cpus -C
/// target-cpu=native [--target T]` (the resolved target features, and the CPU `native` stands
/// for), memoized per (rustc, toolchain, target) for the process's lifetime. Two machines with
/// one toolchain and different CPU models answer differently. An error if
/// rustc can't say: such a unit is not keyed (it compiles uncached), never keyed without its CPU.
fn native_cpu(tc: &Toolchain, args: &RustcArgs) -> io::Result<Arc<String>> {
    let rustc = tc.sysroot.join("bin/rustc");
    let target = args.target.clone();
    let k = (rustc.clone(), tc.fingerprint, target.clone());
    let memo = |g: &mut Option<NativeMemo>| g.get_or_insert_with(HashMap::new).get(&k).cloned();
    if let Some(v) = memo(&mut NATIVE_CPU.lock().unwrap_or_else(|p| p.into_inner())) {
        return Ok(v);
    }
    let mut c = Command::new(&rustc);
    c.args([
        "--print",
        "cfg",
        "--print",
        "target-cpus",
        "-C",
        "target-cpu=native",
    ]);
    if let Some(t) = &target {
        c.args(["--target", t]);
    }
    let out = c
        .current_dir(&args.cwd)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let text = String::from_utf8(out.stdout).map_err(|_| invalid("rustc --print: not UTF-8"))?;
    if !out.status.success() || text.trim().is_empty() {
        return Err(invalid(format!(
            "{} --print cfg -C target-cpu=native failed",
            rustc.display()
        )));
    }
    let v = Arc::new(text);
    NATIVE_CPU
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(k, v.clone());
    Ok(v)
}

/// Target spec JSON contents: `--target <path>.json`, or for a target given by name each
/// `<dir>/<target>.json` found on `RUST_TARGET_PATH` (with its path) and the sysroot's
/// `lib/rustlib/<target>/target.json` (by content only: the sysroot's path differs between
/// machines, and a `--sysroot` override's is keyed as such) ([`spec_paths`]).
fn target_spec(
    h: &mut Feed,
    args: &RustcArgs,
    env: &[(String, String)],
    tc: &Toolchain,
    hc: &HashCache,
) -> io::Result<()> {
    let Some(t) = args.target.as_deref() else {
        return Ok(());
    };
    if t.ends_with(".json") {
        h.bytes("target-spec", &hc.hash_file(&args.cwd.join(t))?);
    } else {
        let (on_path, in_sysroot) = spec_paths(args, env, tc);
        for p in on_path {
            h.path("target-spec-path", &p);
            h.bytes("target-spec", &hc.hash_file(&p)?);
        }
        for p in in_sysroot {
            h.bytes("target-spec-sysroot", &hc.hash_file(&p)?);
        }
    }
    Ok(())
}

/// The target spec files a compile may read, as (keyed with their path, keyed by content
/// only): `--target <path>.json`; or, for a target given by name, each `<dir>/<target>.json`
/// on `RUST_TARGET_PATH`, or in the cwd without it ([`crate::toolchain::target_path_specs`]),
/// then `<sysroot>/lib/rustlib/<target>/target.json` (rustc's `Target::search` fallback),
/// `<sysroot>` being each `--sysroot` override, else the toolchain's. Only existing files; a
/// builtin target reads none of them, so keying one that exists costs sharing at most.
fn spec_paths(
    args: &RustcArgs,
    env: &[(String, String)],
    tc: &Toolchain,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Some(t) = args.target.as_deref() else {
        return (Vec::new(), Vec::new());
    };
    if t.ends_with(".json") {
        return (vec![args.cwd.join(t)], Vec::new());
    }
    let on_path = crate::toolchain::target_path_specs(t, env, &args.cwd);
    let flags = sysroot_flags(&args.argv);
    let sysroots: Vec<PathBuf> = if flags.is_empty() {
        vec![tc.sysroot.clone()]
    } else {
        flags.iter().map(|d| args.cwd.join(d)).collect()
    };
    let in_sysroot = sysroots
        .into_iter()
        .map(|d| d.join("lib/rustlib").join(t).join("target.json"))
        .filter(|p| p.is_file())
        .collect();
    (on_path, in_sysroot)
}

/// The target specs of the compile ([`spec_paths`]). An error (the unit is not keyed) for one
/// that can't be read or parsed.
fn spec_values(
    args: &RustcArgs,
    env: &[(String, String)],
    tc: &Toolchain,
) -> io::Result<Vec<serde_json::Value>> {
    let (on_path, in_sysroot) = spec_paths(args, env, tc);
    on_path
        .into_iter()
        .chain(in_sysroot)
        .map(|p| -> io::Result<serde_json::Value> {
            serde_json::from_slice(&std::fs::read(&p)?)
                .map_err(|e| invalid(format!("{}: {e}", p.display())))
        })
        .collect()
}

/// Whether a target spec of the compile sets `"cpu": "native"`, which, like
/// `-C target-cpu=native`, stands for this machine's CPU.
fn spec_wants_native_cpu(
    args: &RustcArgs,
    env: &[(String, String)],
    tc: &Toolchain,
) -> io::Result<bool> {
    let specs = spec_values(args, env, tc)?;
    Ok(specs
        .iter()
        .any(|v| v.get("cpu").and_then(|c| c.as_str()) == Some("native")))
}

/// Every string in `v`, each followed by its `,`-separated parts when it has any (a `-Wl,`
/// list), as [`link_arg_pieces`] gives the command line's.
fn json_pieces(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => {
            out.push(s.clone());
            if s.contains(',') {
                out.extend(s.split(',').map(str::to_string));
            }
        }
        serde_json::Value::Array(a) => a.iter().for_each(|v| json_pieces(v, out)),
        serde_json::Value::Object(o) => o.values().for_each(|v| json_pieces(v, out)),
        _ => {}
    }
}

/// Name of the `lib/rustlib/<name>` dir holding the std for this compile.
fn target_lib_name(args: &RustcArgs, tc: &Toolchain) -> String {
    match args.target.as_deref() {
        Some(t) if t.ends_with(".json") => Path::new(t)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        Some(t) => t.to_string(),
        None => tc.host.clone(),
    }
}

/// Values of `--sysroot X` / `--sysroot=X` in argv ([`crate::args::flag_values`]).
pub(crate) fn sysroot_flags(argv: &[String]) -> Vec<String> {
    crate::args::flag_values(argv, &["--sysroot"])
}

/// A std lib dir by content, or "missing": every entry under it, recursively,
/// sorted by path relative to it, with each file's content digest (memoized by `hc` while the
/// file's stat stamp holds) and each symlink's target (and the digest of the file it names).
fn std_listing(h: &mut Feed, dir: &Path, hc: &HashCache) -> io::Result<()> {
    let mut entries = Vec::new();
    match std_walk(dir, Path::new(""), &mut entries) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound && !dir.exists() => {
            h.str("std-dir", "missing");
            return Ok(());
        }
        Err(e) => return Err(e),
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    h.count("std-dir", entries.len());
    for (rel, link, stamp) in &entries {
        h.bytes("std-name", rel.as_os_str().as_encoded_bytes());
        if let Some(target) = link {
            h.path("std-link", target);
        }
        match hc.hash_listed(&dir.join(rel), *stamp) {
            Ok(d) => h.bytes("std-hash", &d),
            // A dir behind a link (not followed), or a dangling link.
            Err(e) if link.is_some() => h.str("std-unread", &format!("{:?}", e.kind())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => h.tag("std-vanished"),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A std lib dir by content alone, for comparing two machines' installs of one std: every
/// entry under it, recursively, sorted by path relative to it, with the digest of the file it
/// is or names (where a symlink points is left out: the install path differs between
/// machines), but those at a path in `skip`. `None` if the dir does not exist.
pub fn std_digest(
    dir: &Path,
    skip: &std::collections::HashSet<PathBuf>,
    hc: &HashCache,
) -> io::Result<Option<Digest>> {
    let mut entries = Vec::new();
    match std_walk(dir, Path::new(""), &mut entries) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound && !dir.exists() => return Ok(None),
        Err(e) => return Err(e),
    }
    entries.retain(|(rel, ..)| !skip.contains(rel));
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut h = Feed::new("mmrc.std.v1");
    h.count("std-dir", entries.len());
    for (rel, link, stamp) in &entries {
        h.bytes("std-name", rel.as_os_str().as_encoded_bytes());
        match hc.hash_listed(&dir.join(rel), *stamp) {
            Ok(d) => h.bytes("std-hash", &d),
            Err(e) if link.is_some() => h.str("std-unread", &format!("{:?}", e.kind())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => h.tag("std-vanished"),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(h.finish()))
}

/// An entry of a std lib dir: its path in it, the link's target for a symlink, and a file's
/// stamp if the dir's listing had it.
type StdEntry = (PathBuf, Option<PathBuf>, Option<crate::hashcache::Stamp>);

/// Every file and symlink under `dir/rel` (real dirs walked, symlinked ones not).
fn std_walk(dir: &Path, rel: &Path, out: &mut Vec<StdEntry>) -> io::Result<()> {
    use crate::sys::fs::Kind;
    for e in crate::sys::fs::list(&dir.join(rel))? {
        let rel = rel.join(&e.name);
        match e.kind {
            Kind::Dir => match std_walk(dir, &rel, out) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                r => r?,
            },
            Kind::Symlink => {
                let to = std::fs::read_link(dir.join(&rel))?;
                out.push((rel, Some(to), None));
            }
            Kind::File | Kind::Other => out.push((rel, None, e.stamp)),
        }
    }
    Ok(())
}

/// Name and content of every regular file directly in `dir` (symlinks followed) whose name is
/// `wanted`.
fn dir_files(
    h: &mut Feed,
    dir: &Path,
    hc: &HashCache,
    wanted: impl Fn(&str) -> bool,
) -> io::Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            h.tag("dir-missing");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for e in rd {
        let e = e?;
        let p = e.path();
        if wanted(&e.file_name().to_string_lossy()) && p.is_file() {
            files.push((e.file_name(), p));
        }
    }
    files.sort();
    h.count("dir-files", files.len());
    for (name, p) in &files {
        h.bytes("dir-file", name.as_encoded_bytes());
        match hc.hash_file(p) {
            Ok(d) => h.bytes("dir-file-hash", &d),
            Err(e) if e.kind() == io::ErrorKind::NotFound => h.tag("dir-file-vanished"),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Values of `-C link-arg(s)=` and `-Z pre-link-arg(s)=` in any spelling, as rustc reads them
/// ([`crate::args::flag_values`]).
pub(crate) fn link_arg_values(argv: &[String]) -> Vec<String> {
    crate::args::flag_values(argv, &["-C", "--codegen", "-Z"])
        .into_iter()
        .filter_map(|opt| {
            let (k, v) = opt.split_once('=').unwrap_or((&opt, ""));
            matches!(
                k,
                "link-arg" | "link-args" | "pre-link-arg" | "pre-link-args"
            )
            .then(|| v.to_string())
        })
        .collect()
}

/// Each linker argument of `-C link-arg(s)=` and `-Z pre-link-arg(s)=`, as rustc passes it to
/// the linker (a `link-arg` whole, spaces included; a `link-args` split at whitespace), each
/// followed by its `,`-separated parts when it has any (a `-Wl,` list).
pub(crate) fn link_arg_pieces(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for opt in crate::args::flag_values(argv, &["-C", "--codegen", "-Z"]) {
        let (k, v) = opt.split_once('=').unwrap_or((&opt, ""));
        let args: Vec<&str> = match k {
            "link-arg" | "pre-link-arg" => vec![v],
            "link-args" | "pre-link-args" => v.split_whitespace().collect(),
            _ => continue,
        };
        for a in args {
            out.push(a.to_string());
            if a.contains(',') {
                out.extend(a.split(',').map(str::to_string));
            }
        }
    }
    out
}

/// The library search dirs among [`link_arg_pieces`] ([`piece_dirs`]).
pub(crate) fn link_arg_dirs(args: &RustcArgs) -> Vec<PathBuf> {
    piece_dirs(&link_arg_pieces(&args.argv), &args.cwd)
}

/// The library search dirs among linker arguments `pieces`: `-L<dir>`, `-L <dir>`,
/// `--library-path=<dir>` and `link.exe`'s `/LIBPATH:<dir>`.
fn piece_dirs(pieces: &[String], cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut it = pieces.iter();
    while let Some(p) = it.next() {
        let msvc = p.split_once(':').filter(|(opt, _)| {
            opt.eq_ignore_ascii_case("/LIBPATH") || opt.eq_ignore_ascii_case("-LIBPATH")
        });
        let dir = match (msvc, p.strip_prefix("-L")) {
            (Some((_, d)), _) => Some(d.trim_matches('"')),
            (None, Some("")) => it.next().map(String::as_str),
            (None, Some(d)) => Some(d),
            (None, None) => p.strip_prefix("--library-path="),
        };
        out.extend(dir.filter(|d| !d.is_empty()).map(|d| cwd.join(d)));
    }
    out
}

/// The dirs of the path list `var` of `env`, its empty entries left out.
fn env_dirs(env: &[(String, String)], var: &str, cwd: &Path) -> Vec<PathBuf> {
    std::env::split_paths(lookup(env, var).unwrap_or_default())
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| cwd.join(d))
        .collect()
}

/// The parts of linker argument `piece` that may name a file it reads: the whole, what follows
/// its last `=`, `-T` or `@` (a response file: its contents are arguments), and the value of a
/// `link.exe` option (`/DEF:<file>`, `/ORDER:@<file>`).
pub(crate) fn link_arg_files(piece: &str) -> impl Iterator<Item = &str> {
    let msvc = piece
        .strip_prefix(['/', '-'])
        .and_then(|p| p.split_once(':'))
        .map(|(_, f)| f.trim_start_matches('@').trim_matches('"'));
    [
        Some(piece),
        piece.rsplit_once('=').map(|(_, f)| f),
        piece.strip_prefix("-T"),
        piece.strip_prefix('@'),
        msvc,
    ]
    .into_iter()
    .flatten()
    .filter(|f| !f.is_empty())
}

/// The libraries among [`link_arg_pieces`] ([`piece_libs`]).
pub(crate) fn link_arg_libs(args: &RustcArgs) -> Vec<(String, Vec<PathBuf>)> {
    piece_libs(&link_arg_pieces(&args.argv), args)
}

/// The libraries the `-l` options among linker arguments `pieces` ask for (`-lfoo`,
/// `-l foo`, `-l:<file>`), each with every existing candidate file in the native, all and
/// framework search dirs of `args` and the `-L` dirs of `pieces`. None found: a library in the
/// linker's own dirs ([`default_libs`]), as for a `-l` flag.
fn piece_libs(pieces: &[String], args: &RustcArgs) -> Vec<(String, Vec<PathBuf>)> {
    let mut dirs: Vec<PathBuf> = args
        .lib_paths
        .iter()
        .filter(|(k, _)| {
            matches!(
                k,
                LibPathKind::Native | LibPathKind::All | LibPathKind::Framework
            )
        })
        .map(|(_, d)| d.clone())
        .collect();
    dirs.extend(piece_dirs(pieces, &args.cwd));
    let mut out = Vec::new();
    let mut it = pieces.iter();
    while let Some(p) = it.next() {
        let name = match p.strip_prefix("-l") {
            Some("") => match it.next() {
                Some(n) => n.as_str(),
                None => break,
            },
            Some(n) => n,
            None => continue,
        };
        let candidates = piece_lib_names(name);
        let files = dirs
            .iter()
            .flat_map(|d| candidates.iter().map(move |c| d.join(c)))
            .filter(|f| f.is_file())
            .collect();
        out.push((name.to_string(), files));
    }
    out
}

/// The file names the library `name` of a linker's `-l<name>` option may have in a search dir.
fn piece_lib_names(name: &str) -> Vec<String> {
    match name.strip_prefix(':') {
        Some(file) => vec![file.to_string()],
        None => ["a", "so", "dylib", "tbd", "dll.a"]
            .iter()
            .map(|ext| format!("lib{name}.{ext}"))
            .chain([format!("{name}.lib")])
            .collect(),
    }
}

/// Whether the linker looks for native libraries in a `-L` dir of this kind.
fn is_native(kind: LibPathKind) -> bool {
    matches!(
        kind,
        LibPathKind::Native | LibPathKind::All | LibPathKind::Framework
    )
}

/// Whether file `name` is a static library's.
fn is_archive(name: &str) -> bool {
    name.ends_with(".a") || name.ends_with(".lib")
}

/// The static archives an rlib or staticlib may bundle without a `-l` flag: a
/// `#[link(kind = "static")]` in the source names one, the crate's build script only prints its
/// dir, and rustc's dep-info does not list it. So, for a unit with a build script, those in its
/// native search dirs that are in its own `OUT_DIR` or outside the target dir. A dir elsewhere
/// in the target dir is a dependency's: every dependent gets it and none bundles from it. A
/// staticlib alone does: it takes in the objects of every dependency's rlib, the archives that
/// one bundled among them, and only the direct ones' rlibs are on its command line.
fn bundled_archives(
    h: &mut Feed,
    args: &RustcArgs,
    env: &[(String, String)],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<()> {
    let links = args.emit.is_empty() || args.emit.iter().any(|e| e.kind == EmitKind::Link);
    let staticlib = args.crate_types.contains(&CrateType::Staticlib);
    let own = lookup(env, "OUT_DIR");
    if !links || (own.is_none() && !staticlib) {
        return Ok(());
    }
    for (kind, dir) in &args.lib_paths {
        let in_target = roots.target.as_deref().is_some_and(|t| dir.starts_with(t));
        let own = own.is_some_and(|o| dir.starts_with(o));
        if is_native(*kind) && (staticlib || own || !in_target) {
            h.norm_path("bundled-dir", dir, roots);
            dir_files(h, dir, hc, is_archive)?;
        }
    }
    Ok(())
}

/// Whether every file of a search dir is hashed: only dirs inside the target dir
/// (build-script output) or the checkout. System dirs such as `/opt/homebrew/lib` hold
/// thousands of files; there only static archives, linker scripts, where shared libraries'
/// links lead ([`shared_links`]), resolved `-l` libraries and link-arg operands count.
fn hash_whole_dir(dir: &Path, roots: &Roots, cwd: &Path) -> bool {
    roots.target.as_deref().is_some_and(|t| dir.starts_with(t)) || dir.starts_with(cwd)
}

/// Whether file `name` is a linker script's.
pub(crate) fn is_linker_script(name: &str) -> bool {
    [".x", ".ld", ".lds"].iter().any(|e| name.ends_with(e))
}

/// Where the shared libraries' links in `dir` lead (`libfoo.so` to `libfoo.so.3`, or into the
/// library's versioned install dir): a link writes the name of the library it found into its
/// output, and a transitive dependency's `-l` is not on the command line. Nothing for a dir
/// that can't be read.
fn shared_links(h: &mut Feed, dir: &Path) {
    let mut links: Vec<(std::ffi::OsString, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(".so") || name.ends_with(".dylib")
        })
        .filter_map(|e| Some((e.file_name(), std::fs::read_link(e.path()).ok()?)))
        .collect();
    links.sort();
    h.count("shared-links", links.len());
    for (name, to) in &links {
        h.bytes("shared-link", name.as_encoded_bytes());
        h.path("shared-link-to", to);
    }
}

/// The dirs beside the `-L` flags' where the linker looks for a unit's libraries: the link
/// args' ([`link_arg_dirs`]) and `LIBRARY_PATH`'s, which the compiler driver adds.
pub(crate) fn linker_dirs(args: &RustcArgs, env: &[(String, String)]) -> Vec<PathBuf> {
    let mut dirs = link_arg_dirs(args);
    dirs.extend(env_dirs(env, "LIBRARY_PATH", &args.cwd));
    dirs
}

/// The linker arguments of a compile: its own ([`link_arg_pieces`]) and those of its target
/// specs `specs`.
fn all_link_pieces(args: &RustcArgs, specs: &[serde_json::Value]) -> Vec<String> {
    let mut pieces = link_arg_pieces(&args.argv);
    for spec in specs {
        json_pieces(spec, &mut pieces);
    }
    pieces
}

/// [`linker_dirs`], with the dirs the target specs `specs` name.
fn linker_dirs_with(
    args: &RustcArgs,
    env: &[(String, String)],
    specs: &[serde_json::Value],
) -> Vec<PathBuf> {
    let mut dirs = piece_dirs(&all_link_pieces(args, specs), &args.cwd);
    dirs.extend(env_dirs(env, "LIBRARY_PATH", &args.cwd));
    dirs
}

/// Link-time inputs that are not `-l` flags: every file in the search dirs (native, all and
/// framework, and [`linker_dirs_with`]) inside the target dir or checkout (linker scripts such as
/// `memory.x`, objects), and of the others what [`hash_whole_dir`] says; files named by link
/// args and by the target specs `specs`; for a link with a linker script, the scripts in the
/// working directory, where its `INCLUDE` looks; and the libraries the `-l` options of both
/// resolve to ([`piece_libs`]).
fn link_inputs(
    h: &mut Feed,
    args: &RustcArgs,
    env: &[(String, String)],
    specs: &[serde_json::Value],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<()> {
    let native = (args.lib_paths.iter()).filter(|(kind, _)| is_native(*kind));
    let dirs = native.map(|(_, d)| d.clone());
    for dir in dirs.chain(linker_dirs_with(args, env, specs)) {
        if hash_whole_dir(&dir, roots, &args.cwd) {
            h.norm_path("link-dir", &dir, roots);
            dir_files(h, &dir, hc, |_| true)?;
        } else {
            // A transitive dependency may have bundled one of the archives here: its rlib holds
            // the code, and nothing on this command line names that rlib or its `-l` flag.
            h.norm_path("link-dir-archives", &dir, roots);
            dir_files(h, &dir, hc, |n| is_archive(n) || is_linker_script(n))?;
            shared_links(h, &dir);
        }
    }
    for v in &link_arg_values(&args.argv) {
        h.norm("link-arg", v, roots);
    }
    let pieces = all_link_pieces(args, specs);
    let script = |p: &String| p.starts_with("-T") || p.contains("script") || is_linker_script(p);
    if pieces.iter().any(script) {
        h.tag("link-scripts");
        dir_files(h, &args.cwd, hc, is_linker_script)?;
    }
    for piece in &pieces {
        for c in link_arg_files(piece) {
            let p = args.cwd.join(c);
            if p.is_file() {
                h.norm_path("link-arg-file", &p, roots);
                h.bytes("link-arg-hash", &hc.hash_file(&p)?);
            }
        }
    }
    for (name, files) in piece_libs(&pieces, args) {
        h.str("link-arg-lib", &name);
        if files.is_empty() {
            h.tag("link-arg-lib-unresolved");
        }
        for p in files {
            h.norm_path("link-arg-lib-file", &p, roots);
            h.bytes("link-arg-lib-hash", &hc.hash_file(&p)?);
        }
    }
    Ok(())
}

/// The file names a `-l static=<name>` library may have in a search dir: `lib<name>.a`,
/// `<name>.lib` (MSVC), and the name itself (`+verbatim`).
pub(crate) fn static_lib_names(name: &str) -> Vec<String> {
    vec![
        format!("lib{name}.a"),
        format!("{name}.lib"),
        name.to_string(),
    ]
}

/// The file names a `-l <name>` library of any kind may have in a search dir: the
/// [`static_lib_names`], shared libraries, macOS text stubs and frameworks, and Windows
/// import libraries (`lib<name>.dll.a`, `<name>.dll.lib`, `lib<name>.lib`).
pub(crate) fn native_lib_names(name: &str) -> Vec<String> {
    let mut v = static_lib_names(name);
    v.extend([
        format!("lib{name}.dylib"),
        format!("lib{name}.so"),
        format!("lib{name}.tbd"),
        format!("{name}.framework/{name}"),
        format!("lib{name}.dll.a"),
        format!("{name}.dll.lib"),
        format!("lib{name}.lib"),
    ]);
    v
}

/// Every existing candidate file ([`native_lib_names`]) for each `-l` in native/all/framework
/// search dirs, and for a unit that links in the linker's own ([`linker_dirs_with`] the target
/// specs `specs`, and on Windows `LIB`'s).
fn native_libs(
    h: &mut Feed,
    args: &RustcArgs,
    env: &[(String, String)],
    specs: &[serde_json::Value],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<()> {
    let native = (args.lib_paths.iter()).filter(|(kind, _)| is_native(*kind));
    let mut dirs: Vec<PathBuf> = native.map(|(_, d)| d.clone()).collect();
    if args.links_executable() {
        dirs.extend(linker_dirs_with(args, env, specs));
        if cfg!(windows) {
            dirs.extend(env_dirs(env, "LIB", &args.cwd));
        }
    }
    h.count("native-libs", args.native_libs.len());
    for lib in &args.native_libs {
        let name = &lib.name;
        h.str("lib-kind", lib.kind.as_deref().unwrap_or(""));
        h.str("lib-name", name);
        let candidates = native_lib_names(name);
        let mut found = false;
        for dir in &dirs {
            for c in &candidates {
                let p = dir.join(c);
                if p.is_file() {
                    found = true;
                    h.norm_path("lib-file", &p, roots);
                    h.bytes("lib-hash", &hc.hash_file(&p)?);
                }
            }
        }
        if !found {
            h.tag("lib-unresolved");
        }
    }
    Ok(())
}

/// The variables that change what a compiler driver says of its library search dirs, or which
/// driver a wrapper called by that name runs.
const DRIVER_DIRS_ENV: [&str; 4] = ["PATH", "COMPILER_PATH", "GCC_EXEC_PREFIX", "LIBRARY_PATH"];

/// Where Apple's linker looks for libraries and frameworks outside the SDK, whose version is in
/// the key.
const APPLE_LIB_DIRS: [&str; 2] = ["/usr/local/lib", "/Library/Frameworks"];

/// The dirs a link for `target` with compiler driver `driver` looks for libraries in with no `-L`
/// naming them: those the driver tells ([`LinkMemo::driver_dirs`], asked with the link args that
/// change them), the `/usr/local/lib` twin of each `/usr/lib` one, which GNU `ld` adds by itself,
/// and [`APPLE_LIB_DIRS`].
fn default_lib_dirs(
    driver: &Path,
    args: &RustcArgs,
    target: &str,
    specs: &[serde_json::Value],
    env: &[(String, String)],
    link: &LinkMemo,
) -> Vec<PathBuf> {
    let pieces = all_link_pieces(args, specs);
    let mut flags = piece_linker_choices(&pieces);
    flags.retain(|f| f.starts_with("-B"));
    let mut it = pieces.iter();
    while let Some(p) = it.next() {
        if ["-m32", "-m64", "-mx32"].contains(&p.as_str())
            || ["--sysroot=", "--target="].iter().any(|f| p.starts_with(f))
        {
            flags.push(p.clone());
        } else if p == "--sysroot" || p == "-target" {
            flags.extend(
                it.next()
                    .map(|v| [p.clone(), v.clone()])
                    .into_iter()
                    .flatten(),
            );
        }
    }
    // rustc has the driver link with it for them.
    let x86 = |t: &str| t.starts_with('i') && t[1..].starts_with(|c: char| c.is_ascii_digit());
    if x86(target) && !target.contains("windows") && !target.contains("apple") {
        flags.insert(0, "-m32".to_string());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in link.driver_dirs(driver, &flags, &args.cwd, env) {
        // gcc spells them `/usr/lib/gcc/<triple>/<version>/../../..`.
        let named = crate::remote::job_server::collapse(&d).unwrap_or_default();
        let twin = (named.strip_prefix("/usr").ok())
            .filter(|rest| rest.as_os_str().as_encoded_bytes().starts_with(b"lib"))
            .map(|rest| Path::new("/usr/local").join(rest));
        dirs.push(d);
        dirs.extend(twin);
    }
    if target.contains("-apple-") {
        dirs.extend(APPLE_LIB_DIRS.map(PathBuf::from));
    }
    dirs
}

/// Every file, by name and path, that a `-l` flag or linker argument of a unit linking for
/// `target` with compiler driver `driver` may resolve to in the [`default_lib_dirs`], for those
/// that no other search dir serves (a `static` one: with an archive). A file reached through two
/// dirs, one a link to the other, comes once.
fn default_libs(
    driver: &Path,
    args: &RustcArgs,
    target: &str,
    specs: &[serde_json::Value],
    env: &[(String, String)],
    link: &LinkMemo,
) -> Vec<(String, PathBuf)> {
    let native = (args.lib_paths.iter()).filter(|(kind, _)| is_native(*kind));
    let mut dirs: Vec<PathBuf> = native.map(|(_, d)| d.clone()).collect();
    dirs.extend(linker_dirs_with(args, env, specs));
    let mut unserved: Vec<Vec<String>> = Vec::new();
    for lib in &args.native_libs {
        let serve = match lib.kind.as_deref() {
            Some("static") => static_lib_names(&lib.name),
            _ => native_lib_names(&lib.name),
        };
        if !(dirs.iter()).any(|d| serve.iter().any(|n| d.join(n).is_file())) {
            unserved.push(native_lib_names(&lib.name));
        }
    }
    for (name, files) in piece_libs(&all_link_pieces(args, specs), args) {
        if files.is_empty() {
            unserved.push(piece_lib_names(&name));
        }
    }
    if unserved.is_empty() {
        return Vec::new();
    }
    // [`piece_libs`] leaves out `LIBRARY_PATH`.
    let mut dirs = env_dirs(env, "LIBRARY_PATH", &args.cwd);
    dirs.extend(default_lib_dirs(driver, args, target, specs, env, link));
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in unserved.into_iter().flatten() {
        for dir in &dirs {
            let p = dir.join(&name);
            if p.is_file() && seen.insert(std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone())) {
                out.push((name.clone(), p));
            }
        }
    }
    out
}

/// Whether linking unit `args` names a library that the linker finds in dirs of its own
/// ([`default_libs`]), which the key has by its contents: another machine may have another
/// version of it there.
pub fn links_default_libs(
    args: &RustcArgs,
    env: &[(String, String)],
    tc: &Toolchain,
    link: &LinkMemo,
) -> bool {
    let target = args.target.as_deref().unwrap_or(&tc.host);
    if target.ends_with("-windows-msvc") || links_with_own_lld(args, tc) {
        return false;
    }
    let specs = spec_values(args, env, tc).unwrap_or_default();
    let name = (args.linker.clone())
        .unwrap_or_else(|| PathBuf::from(default_linker(args, target, &specs, env)));
    resolve_program(&name, &args.cwd, env)
        .is_some_and(|d| !default_libs(&d, args, target, &specs, env, link).is_empty())
}

/// Resolve a program the way `Command` would for rustc: paths against cwd, bare names on PATH.
fn resolve_program(name: &Path, cwd: &Path, env: &[(String, String)]) -> Option<PathBuf> {
    if name.components().count() > 1 || name.is_absolute() {
        let p = cwd.join(name);
        return p.is_file().then_some(p);
    }
    lookup(env, "PATH")?;
    programs_on_path(name, cwd, env).next()
}

/// Every program called `name` (a bare name) on `PATH`, in its order.
fn programs_on_path(
    name: &Path,
    cwd: &Path,
    env: &[(String, String)],
) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(lookup(env, "PATH").unwrap_or_default())
        .map(move |d| crate::sys::fs::exe_path(&cwd.join(d).join(name)))
        .filter(|c| c.is_file())
}

/// The variables that point an MSVC target's default linker at other MSVC tools, Windows SDK or
/// libraries: those of a Visual Studio developer prompt, which rustc's lookup honors; and those
/// holding options that `link.exe` and `lld-link` add to their command line (`LINK`, `_LINK_`).
pub(crate) const MSVC_ENV: [&str; 9] = [
    "VCINSTALLDIR",
    "VCToolsVersion",
    "VCToolsInstallDir",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "LIB",
    "LIBPATH",
    "LINK",
    "_LINK_",
];

/// An MSVC target's default linker on Windows, as rustc finds it ([`crate::sys::msvc_link`]):
/// `link.exe`'s contents (never its path), the MSVC tools' and the Windows SDK's versions.
#[cfg(windows)]
fn msvc_linker(h: &mut Feed, target: &str, hc: &HashCache) -> io::Result<()> {
    match crate::sys::msvc_link(target) {
        Some(m) => {
            h.bytes("msvc-link-hash", &hc.hash_file(&m.link)?);
            h.str("msvc-tools-version", &m.tools_version);
            h.str("msvc-sdk-version", &m.sdk_version);
        }
        None => h.tag("msvc-link-missing"),
    }
    Ok(())
}

#[cfg(not(windows))]
fn msvc_linker(h: &mut Feed, target: &str, hc: &HashCache) -> io::Result<()> {
    let _ = (h, target, hc);
    Ok(())
}

/// The linker's name (`args`' `-C linker`, else `default`), resolved path, contents and
/// `--version`, asked by the name rustc runs it by (`cc` may be a link to a program that acts
/// by its name); for a bare name also the contents of the other programs of that name on `PATH`,
/// one of which a `cc` that is ccache's runs. Returns the path rustc runs.
fn linker_identity(
    h: &mut Feed,
    args: &RustcArgs,
    default: &str,
    env: &[(String, String)],
    hc: &HashCache,
    link: &LinkMemo,
) -> io::Result<Option<PathBuf>> {
    let name = args
        .linker
        .clone()
        .unwrap_or_else(|| PathBuf::from(default));
    h.path("linker", &name);
    match resolve_program(&name, &args.cwd, env) {
        None => {
            h.tag("linker-unresolved");
            Ok(None)
        }
        Some(p) => {
            let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            h.path("linker-resolved", &canon);
            // Content hash as well as `--version`: wrapper scripts often report a fixed version.
            h.bytes("linker-hash", &hc.hash_file(&canon)?);
            match link.linker_version(&p, env) {
                Some(v) => h.str("linker-version", &v),
                None => h.tag("linker-version-unknown"),
            }
            if name.components().count() == 1 {
                for other in programs_on_path(&name, &args.cwd, env) {
                    if std::fs::canonicalize(&other).is_ok_and(|c| c != canon) {
                        match hc.hash_file(&other) {
                            Ok(d) => h.bytes("linker-namesake-hash", &d),
                            Err(_) => h.tag("linker-namesake-unknown"),
                        }
                    }
                }
            }
            Ok(Some(p))
        }
    }
}

/// The variables with which a compiler driver looks for its `ld` in dirs of the user's choosing.
pub(crate) const DRIVER_TOOL_ENV: [&str; 2] = ["COMPILER_PATH", "GCC_EXEC_PREFIX"];

/// The link arguments with which the compiler driver runs a linker of the user's choosing,
/// as the driver gets them: `-B<dir>` (or `-B` `<dir>`), `-fuse-ld=<name or path>` and
/// `--ld-path=<path>`, from `-C link-arg(s)` however they came (`RUSTFLAGS`, the cargo config);
/// and the `-fuse-ld=lld` rustc itself gives the driver for a `-C linker-flavor` or
/// `-C linker-features` that asks for lld, or for a target that links with lld once
/// `-C link-self-contained=-linker` leaves out the toolchain's own.
pub(crate) fn linker_choice_args(argv: &[String]) -> Vec<String> {
    let mut out = piece_linker_choices(&link_arg_pieces(argv));
    let lld = codegen_values(argv).iter().any(|v| {
        let (name, value) = v.split_once('=').unwrap_or((v, ""));
        match name {
            "linker-flavor" => value.ends_with("-lld-cc"),
            "linker-features" => value.split(',').any(|f| f == "+lld"),
            "link-self-contained" => value
                .split(',')
                .any(|f| matches!(f, "-linker" | "no" | "n" | "off" | "false")),
            _ => false,
        }
    });
    if lld {
        out.push("-fuse-ld=lld".to_string());
    }
    out
}

/// Those of linker arguments `pieces` that choose the compiler driver's linker, a `-B` joined
/// with its dir.
fn piece_linker_choices(pieces: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = pieces.iter();
    while let Some(p) = it.next() {
        if p == "-B" {
            out.extend(it.next().map(|d| format!("-B{d}")));
        } else if p.starts_with("-B") || p.starts_with("-fuse-ld=") || p.starts_with("--ld-path=") {
            out.push(p.clone());
        }
    }
    out
}

/// [`linker_choice_args`] of a compile, with what its target specs `specs` choose: their link
/// args, and the lld of a `linker-flavor` that has the driver run it.
fn linker_choices(args: &RustcArgs, specs: &[serde_json::Value]) -> Vec<String> {
    let mut out = linker_choice_args(&args.argv);
    let mut pieces = Vec::new();
    for spec in specs {
        json_pieces(spec, &mut pieces);
        let flavor = spec.get("linker-flavor").and_then(|f| f.as_str());
        if flavor.is_some_and(|f| f.ends_with("-lld-cc")) {
            out.push("-fuse-ld=lld".to_string());
        }
    }
    out.extend(piece_linker_choices(&pieces));
    out
}

/// The contents of the `ld` on `env`'s `PATH`, by the name `driver` would run it by (a cross
/// `<triple>-gcc` its `<triple>-ld`): a distribution's gcc has no `ld` of its own and runs that
/// one. A driver that does have one is keyed by its contents already. (A Mac's `cc` runs its
/// developer dir's.)
fn path_ld(
    h: &mut Feed,
    driver: &Path,
    args: &RustcArgs,
    env: &[(String, String)],
    hc: &HashCache,
) -> io::Result<()> {
    let canon = std::fs::canonicalize(driver).unwrap_or_else(|_| driver.to_path_buf());
    let name = canon.file_name().unwrap_or_default().to_string_lossy();
    // `x86_64-linux-gnu-gcc-13`, as `cc` resolves to, runs plain `ld` or its own triple's.
    let triple = (name.find("-gcc").or_else(|| name.find("-clang"))).map(|i| &name[..i]);
    let named = triple.map(|t| format!("{t}-ld"));
    for ld in named.iter().map(String::as_str).chain(["ld"]) {
        if let Some(p) = resolve_program(Path::new(ld), &args.cwd, env) {
            h.str("path-ld", ld);
            match hc.hash_file(&p) {
                Ok(d) => h.bytes("path-ld-hash", &d),
                Err(_) => h.tag("path-ld-unknown"),
            }
        }
    }
    Ok(())
}

/// With [`DRIVER_TOOL_ENV`] set in `env` or a linker chosen by link args or the target specs
/// `specs` ([`linker_choices`]), the contents of each linker compiler driver `driver` may run: the
/// file `-fuse-ld=<path>` or `--ld-path=<path>` names, and the `ld` (and for
/// `-fuse-ld=<name>`, `ld.<name>` and `ld64.<name>`) the driver says it runs
/// (`-print-prog-name=`, as gcc and clang answer it, with the `-B` dirs, run with exactly `env`;
/// a bare name is looked up on `PATH`). Their paths are not keyed.
fn driver_ld(
    h: &mut Feed,
    driver: &Path,
    args: &RustcArgs,
    env: &[(String, String)],
    specs: &[serde_json::Value],
    hc: &HashCache,
) -> io::Result<()> {
    let chosen = linker_choices(args, specs);
    if chosen.is_empty() && !DRIVER_TOOL_ENV.iter().any(|v| lookup(env, v).is_some()) {
        if !cfg!(target_os = "macos") {
            path_ld(h, driver, args, env, hc)?;
        }
        return Ok(());
    }
    let mut progs = vec!["ld".to_string()];
    for c in &chosen {
        let named = c.strip_prefix("--ld-path=").or_else(|| {
            c.strip_prefix("-fuse-ld=")
                .filter(|v| v.contains(['/', '\\']))
        });
        if let Some(file) = named {
            h.str("driver-ld-file", "named");
            match hc.hash_file(&args.cwd.join(file)) {
                Ok(d) => h.bytes("driver-ld-hash", &d),
                Err(_) => h.tag("driver-ld-unknown"),
            }
        } else if let Some(name) = c.strip_prefix("-fuse-ld=") {
            progs.push(format!("ld.{name}"));
            progs.push(format!("ld64.{name}"));
        }
    }
    let dirs: Vec<&String> = chosen.iter().filter(|c| c.starts_with("-B")).collect();
    for prog in &progs {
        let named = Command::new(driver)
            .args(&dirs)
            .arg(format!("-print-prog-name={prog}"))
            .current_dir(&args.cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|n| !n.is_empty() && !n.contains('\n'));
        h.str("driver-prog", prog);
        match named.and_then(|n| resolve_program(Path::new(&n), &args.cwd, env)) {
            Some(ld) => h.bytes("driver-ld-hash", &hc.hash_file(&ld)?),
            None => h.tag("driver-ld-unknown"),
        }
    }
    Ok(())
}

/// `env` is that of a `cargo clippy` run (which every rustc it spawns inherits, clippy-driver
/// or not).
fn under_cargo_clippy(env: &[(String, String)]) -> bool {
    lookup(env, "CLIPPY_ARGS").is_some()
        || lookup(env, "RUSTC_WORKSPACE_WRAPPER")
            .is_some_and(|w| Path::new(w).file_stem() == Some(OsStr::new("clippy-driver")))
}

/// Clippy's config lookup: `CLIPPY_CONF_DIR`, else `CARGO_MANIFEST_DIR`, then ancestors; the
/// first directory holding `.clippy.toml` or `clippy.toml` wins. Its path is normalized (its
/// contents are hashed), so checkouts share clippy runs too.
fn clippy_config(
    h: &mut Feed,
    args: &RustcArgs,
    env: &[(String, String)],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<()> {
    let found = clippy_config_files(&args.cwd, env);
    if found.is_empty() {
        h.tag("clippy-conf-none");
        return Ok(());
    }
    h.count("clippy-conf", found.len());
    for p in &found {
        h.norm_path("clippy-conf-path", p, roots);
        h.bytes("clippy-conf-hash", &hc.hash_file(p)?);
    }
    Ok(())
}

/// The clippy config files a clippy run in `cwd` with `env` reads, as [`clippy_config`] keys
/// them: in the first of `CLIPPY_CONF_DIR` (else `CARGO_MANIFEST_DIR`, else `cwd`) and its
/// ancestors holding any, its `.clippy.toml` and `clippy.toml`. A remote clippy job ships
/// these.
pub(crate) fn clippy_config_files(cwd: &Path, env: &[(String, String)]) -> Vec<PathBuf> {
    let start = lookup(env, "CLIPPY_CONF_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| lookup(env, "CARGO_MANIFEST_DIR"))
        .map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
    for dir in start.ancestors() {
        let found: Vec<PathBuf> = [".clippy.toml", "clippy.toml"]
            .iter()
            .map(|n| dir.join(n))
            .filter(|p| p.is_file())
            .collect();
        if !found.is_empty() {
            return found;
        }
    }
    Vec::new()
}

/// Copy of `info` with relative file paths joined onto `cwd`. rustc writes `.d` paths as given
/// on its command line (relative for workspace members); [`full_key`] needs absolute paths.
/// `info` is rustc's, which names real paths only: a relative path that spells a placeholder is
/// a file under `cwd`, so a normalized path is never ambiguous.
pub fn absolutize(info: &DepInfo, cwd: &Path) -> DepInfo {
    let files = info.files.iter().map(|f| cwd.join(f)).collect();
    DepInfo {
        files,
        env: info.env.clone(),
    }
}

/// (path tokens, real path) for a manifest file given absolute or placeholder-prefixed.
fn manifest_path(f: &Path, roots: &Roots) -> io::Result<(Vec<Token>, PathBuf)> {
    let s = f
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 manifest path"))?;
    let real = roots
        .resolve(s)
        .ok_or_else(|| invalid(format!("{s}: placeholder without its root")))?;
    if !real.is_absolute() {
        return Err(invalid(format!("relative manifest path {s}")));
    }
    Ok((roots.tokens(real.as_os_str().as_encoded_bytes()), real))
}

/// Full key: pre-key plus the current contents of the manifest's files (keyed by normalized
/// path, so a path under the target dir or checkout matches across them) and the current values of its
/// `# env-dep:` names. A listed file that no longer exists changes the key; relative manifest
/// paths are an error (see [`absolutize`]).
pub fn full_key(
    prekey: &Digest,
    manifest: &DepInfo,
    env: &[(String, String)],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<Digest> {
    let mut files = BTreeMap::new();
    for f in &manifest.files {
        let (norm, real) = manifest_path(f, roots)?;
        files.insert(norm, real);
    }
    let mut h = Feed::new("mmrc.full.v1");
    h.bytes("prekey", prekey);
    h.count("files", files.len());
    for (norm, real) in &files {
        h.tokens("file", norm);
        h.lexical(norm, real.as_os_str().as_encoded_bytes(), roots);
        match hc.hash_file(real) {
            Ok(d) => h.bytes("file-hash", &d),
            Err(e) if e.kind() == io::ErrorKind::NotFound => h.tag("file-missing"),
            Err(e) => return Err(e),
        }
    }
    let names: BTreeSet<&str> = manifest.env.iter().map(|(k, _)| k.as_str()).collect();
    h.count("env", names.len());
    for n in names {
        h.str("env-name", n);
        match lookup(env, n) {
            Some(v) => h.norm("env-value", v, roots),
            None => h.tag("env-unset"),
        }
    }
    Ok(h.finish())
}

/// Key for a dir-bound entry: only reusable from the same (target dir, checkout) pair, each
/// spelled the same way (such outputs carry the root as spelled).
pub fn bound_key(key: &Digest, roots: &Roots) -> Digest {
    let mut h = Feed::new("mmrc.bound.v1");
    h.bytes("key", key);
    literal_roots(&mut h, roots, ["target-dir", "src-root"]);
    h.finish()
}

/// The roots of `roots` (normalized, then each spelling) under `tags` (target dir, checkout),
/// and the effective `CARGO_HOME` (an overlay's link, else the real one), so an entry
/// bound in an overlay never replays into a run of the same target dir outside it.
fn literal_roots(h: &mut Feed, roots: &Roots, tags: [&str; 2]) {
    let [t, s] = tags;
    let effective_home = roots
        .cargo_home
        .as_ref()
        .map(|(effective, _)| effective.clone());
    for (tag, root) in [
        (t, &roots.target),
        (s, &roots.src),
        (t, &roots.target_spelling),
        (s, &roots.src_spelling),
        ("cargo-home", &effective_home),
    ] {
        match root {
            Some(p) => h.path(tag, p),
            None => h.tag(tag),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::parse;
    use std::ffi::OsString;
    use std::fs;

    const DEPS: &[&str] = &["crossbeam-deque", "serde", "libc"];

    fn write(p: &Path, content: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn s(p: &Path) -> String {
        p.to_str().unwrap().to_string()
    }

    fn toolchain(root: &Path) -> Toolchain {
        Toolchain {
            fingerprint: [7; 32],
            cross_base: [0; 32],
            link_tools: [0; 32],
            host: "x86_64-unknown-linux-gnu".into(),
            release: "1.100.0".into(),
            commit: String::new(),
            sysroot: root.join("sysroot"),
        }
    }

    /// The sources a toolchain has are read alike from its dirs and from the arguments the
    /// wrapper made for it, on this machine or another; a remap of the user's is none.
    #[test]
    fn srcs_of_a_toolchain_and_of_its_arguments() {
        let td = tempfile::tempdir().unwrap();
        let args = |a: &[&str]| -> Vec<String> { a.iter().map(|x| x.to_string()).collect() };
        for srcs in [[false; 2], [true, false], [false, true], [true; 2]] {
            let sysroot = td.path().join(format!("{srcs:?}"));
            fs::create_dir_all(&sysroot).unwrap();
            let mut v = Vec::new();
            for (src, _) in SYSROOT_SRCS.iter().zip(srcs).filter(|(_, has)| *has) {
                let dir = sysroot.join(src.dir);
                fs::create_dir_all(&dir).unwrap();
                v.push(format!("--remap-path-prefix={}={}abc123", s(&dir), src.to));
            }
            v.extend(args(&["--remap-path-prefix=/w=/mmrc-src", "src/lib.rs"]));
            assert_eq!(srcs_at(&sysroot), srcs);
            assert_eq!(srcs_of(&v), srcs, "{v:?}");
        }
        let windows = r"--remap-path-prefix=C:\t\lib/rustlib/src/rust=/rustc/abc123";
        assert_eq!(srcs_of(&args(&[windows])), [true, false]);
        for other in [
            "--remap-path-prefix=/t/lib/rustlib/src/rust=/mine",
            "--remap-path-prefix=/t/mylib/rustlib/src/rust=/rustc/abc123",
            "--crate-name",
        ] {
            assert_eq!(srcs_of(&args(&[other])), [false; 2], "{other}");
        }
        let later = args(&[
            "--crate-name",
            "--remap-path-prefix=/t/lib/rustlib/src/rust=/rustc/a",
        ]);
        assert_eq!(srcs_of(&later), [false; 2], "not the wrapper's place");
    }

    /// Link facts pinned to one SDK and OS build (no host tools run).
    fn link() -> LinkMemo {
        LinkMemo::fixed(HostLinkInfo {
            sdk_version: "15.0".into(),
            os_build: "24A1".into(),
        })
    }

    /// A one-crate checkout at `root/name`.
    fn checkout(root: &Path, name: &str) -> PathBuf {
        let w = root.join(name);
        write(&w.join("Cargo.toml"), "[package]\nname = \"foo\"\n");
        write(&w.join("src/lib.rs"), "pub fn f() -> u32 { 1 }\n");
        w
    }

    /// A new-layout (cargo 1.100) target dir: `.rustc_info.json` at the root, one out dir per unit.
    fn target_new(root: &Path, name: &str) -> PathBuf {
        let t = root.join(name);
        write(&t.join(".rustc_info.json"), "{}");
        for d in DEPS {
            write(&dep_rlib(&t, d), &format!("rlib of {d}"));
        }
        t
    }

    fn dep_dir(t: &Path, dep: &str) -> PathBuf {
        t.join(format!("debug/build/{dep}/0123456789abcdef/out"))
    }

    fn dep_rlib(t: &Path, dep: &str) -> PathBuf {
        dep_dir(t, dep).join(format!("lib{}.rlib", dep.replace('-', "_")))
    }

    fn out_dir(t: &Path) -> PathBuf {
        t.join("debug/build/foo/80744c9b2e627876/out")
    }

    /// Cargo-like lib invocation of the checkout `w` into target dir `t`, plus extra args.
    fn lib_args(w: &Path, t: &Path, extra: &[String]) -> RustcArgs {
        let mut v: Vec<String> = [
            "--crate-name",
            "foo",
            "--edition=2021",
            "src/lib.rs",
            "--error-format=json",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-80744c9b2e627876",
            "--out-dir",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect();
        v.push(s(&out_dir(t)));
        for d in DEPS {
            v.push("-L".into());
            v.push(format!("dependency={}", s(&dep_dir(t, d))));
        }
        for d in DEPS {
            v.push("--extern".into());
            v.push(format!("{}={}", d.replace('-', "_"), s(&dep_rlib(t, d))));
        }
        v.extend(extra.iter().cloned());
        let os: Vec<OsString> = v.into_iter().map(OsString::from).collect();
        parse(&os, w).unwrap()
    }

    fn env(w: &Path, t: &Path) -> Vec<(String, String)> {
        vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("CARGO_MANIFEST_DIR".into(), s(w)),
            ("CARGO_PKG_NAME".into(), "foo".into()),
            ("CARGO_PRIMARY_PACKAGE".into(), "1".into()),
            ("OUT_DIR".into(), s(&out_dir(t))),
            ("CARGO_TARGET_DIR".into(), s(t)),
        ]
    }

    fn set(env: &mut Vec<(String, String)>, k: &str, v: &str) {
        env.retain(|(n, _)| n != k);
        env.push((k.into(), v.into()));
    }

    struct Fx {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        tc: Toolchain,
        hc: HashCache,
    }

    fn fx() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::sys::fs::simplified(&tmp.path().canonicalize().unwrap());
        Fx {
            tc: toolchain(&root),
            _tmp: tmp,
            root,
            hc: HashCache::new(),
        }
    }

    impl Fx {
        fn key(&self, a: &RustcArgs, env: &[(String, String)]) -> Digest {
            prekey(&self.tc, a, env, &[], false, &self.hc, &link()).unwrap()
        }

        /// [`Fx::key`] of a compile clippy-driver runs.
        fn clippy_key(&self, a: &RustcArgs, env: &[(String, String)]) -> Digest {
            prekey(&self.tc, a, env, &[], true, &self.hc, &link()).unwrap()
        }
    }

    /// Roots with only a target dir.
    fn tr(t: &Path) -> Roots {
        Roots {
            target: Some(t.to_path_buf()),
            ..Roots::default()
        }
    }

    /// Rustup toolchains of one release on two hosts (a `.rustup/toolchains/<name>` sysroot
    /// each, the same std for `target`): what differs is their host and fingerprint.
    fn rustup_pair(root: &Path, target: &str) -> (Toolchain, Toolchain) {
        let tc = |host: &str, fp: u8| {
            let sysroot = root.join(format!(".rustup/toolchains/1.100.0-{host}"));
            write(
                &sysroot.join(format!("lib/rustlib/{target}/lib/libstd-1.rlib")),
                "std",
            );
            Toolchain {
                fingerprint: [fp; 32],
                cross_base: [3; 32],
                link_tools: [0; 32],
                host: host.into(),
                release: "1.100.0".into(),
                commit: "20ddd01716a8".into(),
                sysroot,
            }
        };
        (
            tc("aarch64-apple-darwin", 1),
            tc("x86_64-unknown-linux-gnu", 2),
        )
    }

    /// A unit whose output depends on its target only keys the toolchain apart from its host:
    /// machines of other hosts share it for that target, unless they write paths otherwise
    /// (Windows) or another std; a unit that links with the host's tools, or a toolchain that
    /// is not an official rustup build, keys the host's own fingerprint.
    #[cfg(unix)]
    #[test]
    fn host_free_units_share_keys_across_hosts() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let target = "wasm32-unknown-unknown";
        let (mac, linux) = rustup_pair(&f.root, target);
        let key = |tc: &Toolchain, extra: &[&str]| {
            let mut x: Vec<String> = vec!["--target".into(), target.into()];
            x.extend(extra.iter().map(|e| e.to_string()));
            prekey(
                tc,
                &lib_args(&w, &t, &x),
                &env(&w, &t),
                &[],
                false,
                &f.hc,
                &link(),
            )
            .unwrap()
        };
        assert_eq!(key(&mac, &[]), key(&linux, &[]), "an rlib");
        // A wasm binary links with the toolchain's own rust-lld.
        let bin = ["--crate-type", "bin"];
        assert_eq!(key(&mac, &bin), key(&linux, &bin), "a wasm binary");
        let with_cc = ["--crate-type", "bin", "-C", "linker=cc"];
        assert_ne!(
            key(&mac, &with_cc),
            key(&linux, &with_cc),
            "a linker of the host's"
        );
        for backend in ["codegen-backend=cranelift", "codegen_backend=cranelift"] {
            let backend = ["-Z", backend];
            assert_ne!(key(&mac, &backend), key(&linux, &backend));
        }

        // Another std for the target: another key.
        let std = linux
            .sysroot
            .join(format!("lib/rustlib/{target}/lib/libstd-1.rlib"));
        write(&std, "another std");
        assert_ne!(key(&mac, &[]), key(&linux, &[]));
        write(&std, "std");
        assert_eq!(key(&mac, &[]), key(&linux, &[]));

        // Windows writes paths otherwise.
        let unix = key(&mac, &[]);
        WINDOWS_PATHS.with(|x| x.set(true));
        let windows = key(&mac, &[]);
        WINDOWS_PATHS.with(|x| x.set(false));
        assert_ne!(unix, windows);

        // A linked toolchain of the same release is not an official build.
        let mut linked = linux.clone();
        let named = f.root.join(".rustup/toolchains/mine");
        fs::rename(&linked.sysroot, &named).unwrap();
        linked.sysroot = named;
        assert_ne!(key(&mac, &[]), key(&linked, &[]));
        let mut no_commit = mac.clone();
        no_commit.commit = String::new();
        assert_ne!(key(&mac, &[]), key(&no_commit, &[]));
    }

    /// A codegen backend and LLVM plugins are host code no dep-info names: keyed by their
    /// contents, a backend given by name found in the sysroot's `codegen-backends`.
    #[test]
    fn codegen_backends_and_llvm_plugins_keyed_by_content() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let lib = f.root.join("ext/librustc_codegen_x.so");
        let named = f.tc.sysroot.join(format!(
            "lib/rustlib/{}/codegen-backends/librustc_codegen_x-1.100.0.so",
            f.tc.host
        ));
        for (file, flag) in [
            (&lib, format!("-Zcodegen-backend={}", s(&lib))),
            (&lib, format!("-Zcodegen_backend={}", s(&lib))),
            (&lib, format!("-Zllvm-plugins={}", s(&lib))),
            (&named, "-Zcodegen-backend=x".to_string()),
        ] {
            write(file, "v1");
            let a = lib_args(&w, &t, std::slice::from_ref(&flag));
            let e = env(&w, &t);
            let k1 = f.key(&a, &e);
            write(file, "v2, longer");
            assert_ne!(k1, f.key(&a, &e), "{flag}");
        }
    }

    #[test]
    fn same_unit_in_two_target_dirs_same_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        let a = lib_args(&w, &ta, &[]);
        let b = lib_args(&w, &tb, &[]);
        assert_eq!(target_dir(&a), Some(ta.clone()));
        assert_eq!(target_dir(&b), Some(tb.clone()));
        assert_ne!(a.argv, b.argv);
        assert_eq!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));

        // Without a target-dir marker nothing is normalized: no sharing.
        fs::remove_file(tb.join(".rustc_info.json")).unwrap();
        assert_eq!(target_dir(&b), None);
        assert_ne!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
    }

    /// A unit for `--target` compiled into `<t>/<triple>` (cargo marks it as a target dir too)
    /// reads host units from `<t>/debug`: the same unit in two target dirs at different paths
    /// keys alike.
    #[test]
    fn cross_unit_keys_alike_in_two_target_dirs() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let triple = "aarch64-apple-darwin";
        let unit = |name: &str| {
            let t = target_new(&f.root, name);
            write(&t.join("CACHEDIR.TAG"), "Signature: x");
            write(&t.join(triple).join("CACHEDIR.TAG"), "Signature: x");
            let tt = t.join(triple);
            let m = t.join("debug/deps/libm-0123456789abcdef.dylib");
            write(&m, "proc macro");
            let out = tt.join("debug/build/foo/80744c9b2e627876/out");
            fs::create_dir_all(&out).unwrap();
            let argv: Vec<OsString> = [
                "--crate-name",
                "foo",
                "--edition=2021",
                "src/lib.rs",
                "--crate-type",
                "lib",
                "--emit=dep-info,metadata,link",
                "--target",
                triple,
                "--out-dir",
                &s(&out),
                "-L",
                &format!("dependency={}", s(&tt.join("debug/deps"))),
                "-L",
                &format!("dependency={}", s(&t.join("debug/deps"))),
                "--extern",
                &format!("m={}", s(&m)),
            ]
            .iter()
            .map(OsString::from)
            .collect();
            let a = parse(&argv, &w).unwrap();
            let mut e = env(&w, &t);
            set(&mut e, "OUT_DIR", &s(&out));
            f.key(&a, &e)
        };
        assert_eq!(unit("ta"), unit("elsewhere/tb"));
    }

    /// Byte vs component: rustc remaps a path by whole
    /// components, so `<root>//ta/x` is under the target dir `<root>/ta` for rustc but not by
    /// bytes. The same text in a compile into `<root>/tb` is under no root: the two key apart.
    /// Paths only spelled differently where the key reads a root (`.//ta` for a request spelling
    /// its target dir so) still share; so does text spelled alike in both.
    #[cfg(unix)]
    #[test]
    fn roots_named_by_components_key_like_rustc_remaps() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        let key = |t: &Path, v: &str| {
            let mut e = env(&w, t);
            set(&mut e, "CARGO_PKG_FOO", v);
            f.key(&lib_args(&w, t, &[]), &e)
        };
        let odd = format!("{}//ta/x", s(&f.root));
        assert_ne!(key(&ta, &odd), key(&tb, &odd));
        let elsewhere = format!("{}//tc/x", s(&f.root));
        assert_eq!(key(&ta, &elsewhere), key(&tb, &elsewhere));
        assert_eq!(key(&ta, "a//b"), key(&tb, "a//b"));
        // `[Target, "/./pkg"]` by bytes in both: the checkout `<t>/pkg` in one, nothing in the
        // other.
        let (wa, wb) = (checkout(&ta, "pkg"), checkout(&tb, "zzz"));
        let nested = |w: &Path, t: &Path| {
            let mut e = env(w, t);
            set(&mut e, "CARGO_PKG_FOO", &format!("{}/./pkg/src", s(t)));
            f.key(&lib_args(w, t, &[]), &e)
        };
        assert_ne!(nested(&wa, &ta), nested(&wb, &tb));
    }

    #[test]
    fn target_dir_old_new_and_cross_layouts() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let os = |v: Vec<String>| -> Vec<OsString> { v.into_iter().map(OsString::from).collect() };
        let with_out = |out: &Path| {
            parse(
                &os(vec!["src/lib.rs".into(), "--out-dir".into(), s(out)]),
                &w,
            )
            .unwrap()
        };
        // Old layout: <t>/debug/deps with CACHEDIR.TAG at the root.
        let old = f.root.join("old");
        write(
            &old.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        );
        fs::create_dir_all(old.join("debug/deps")).unwrap();
        assert_eq!(
            target_dir(&with_out(&old.join("debug/deps"))),
            Some(old.clone())
        );
        // New layout: <t>/debug/build/foo/<hash>/out with .rustc_info.json at the root.
        let new = f.root.join("new");
        write(&new.join(".rustc_info.json"), "{}");
        let nout = new.join("debug/build/foo/0123456789abcdef/out");
        fs::create_dir_all(&nout).unwrap();
        assert_eq!(target_dir(&with_out(&nout)), Some(new.clone()));
        // Cross: <t>/<triple>/debug/build/foo/<hash>/out, cargo marking <t>/<triple> too.
        let cross = |out: &Path, target: &str| {
            parse(
                &os(vec![
                    "src/lib.rs".into(),
                    "--out-dir".into(),
                    s(out),
                    "--target".into(),
                    target.into(),
                ]),
                &w,
            )
            .unwrap()
        };
        let triple = "aarch64-apple-darwin";
        write(
            &new.join(triple).join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55",
        );
        let cout = new
            .join(triple)
            .join("debug/build/foo/0123456789abcdef/out");
        fs::create_dir_all(&cout).unwrap();
        assert_eq!(target_dir(&cross(&cout, triple)), Some(new.clone()));
        assert_eq!(target_root(&cout), Some(new.clone()));
        let argv = os(vec![
            "src/lib.rs".into(),
            "--out-dir".into(),
            s(&cout),
            "--target".into(),
            triple.into(),
        ]);
        assert_eq!(target_dir_of_argv(&argv, &w), Some(new.clone()));
        // A target spec's dir is named by its file stem.
        let sout = new.join("board/debug/deps");
        write(&new.join("board/CACHEDIR.TAG"), "Signature: x");
        fs::create_dir_all(&sout).unwrap();
        assert_eq!(
            target_dir(&cross(&sout, "specs/board.json")),
            Some(new.clone())
        );
        // A target dir of the user's inside another is its own root, for a host compile and
        // for a cross one.
        let user = new.join("mine");
        write(&user.join("CACHEDIR.TAG"), "Signature: x");
        write(&user.join(".rustc_info.json"), "{}");
        let uout = user.join("debug/deps");
        fs::create_dir_all(&uout).unwrap();
        assert_eq!(target_dir(&with_out(&uout)), Some(user.clone()));
        assert_eq!(target_root(&uout), Some(user.clone()));
        let ucross = user.join(triple).join("debug/deps");
        write(&user.join(triple).join("CACHEDIR.TAG"), "Signature: x");
        fs::create_dir_all(&ucross).unwrap();
        assert_eq!(target_dir(&cross(&ucross, triple)), Some(user.clone()));
        assert_eq!(target_root(&ucross), Some(user.clone()));
        // A compile for another target into a marked dir is that dir's.
        assert_eq!(
            target_dir(&cross(&cout, "x86_64-unknown-linux-gnu")),
            Some(new.join(triple))
        );
        // The target's dir without a marked parent: the root itself.
        let lone = f.root.join("lone").join(triple);
        write(&lone.join("CACHEDIR.TAG"), "Signature: x");
        assert_eq!(target_dir(&cross(&lone, triple)), Some(lone.clone()));
        // No marker anywhere: none.
        let bare = f.root.join("bare/debug/deps");
        fs::create_dir_all(&bare).unwrap();
        assert_eq!(target_dir(&with_out(&bare)), None);
        // No --out-dir: none.
        assert_eq!(
            target_dir(&parse(&os(vec!["src/lib.rs".into()]), &w).unwrap()),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn normalize_replaces_whole_path_prefix_only() {
        let r = tr(Path::new("/t/target"));
        let n = |x: &str| r.normalize(x);
        assert_eq!(n("/t/target"), "@MMRC_TARGET@");
        assert_eq!(n("/t/target/debug/deps"), "@MMRC_TARGET@/debug/deps");
        assert_eq!(
            n("dependency=/t/target/a:/t/target/b"),
            "dependency=@MMRC_TARGET@/a:@MMRC_TARGET@/b"
        );
        assert_eq!(n("-L\x1f/t/target/x"), "-L\x1f@MMRC_TARGET@/x");
        // A sibling with the target dir as a string prefix is not the target dir.
        assert_eq!(n("/t/target2/debug"), "/t/target2/debug");
        assert_eq!(n("/t/target2"), "/t/target2");
        assert_eq!(n("/t/target.x /t/target"), "/t/target.x @MMRC_TARGET@");
        // Not preceded by a path boundary: a different, longer path.
        assert_eq!(n("/x/t/target/foo"), "/x/t/target/foo");
        assert_eq!(Roots::default().normalize("/t/target/x"), "/t/target/x");
        // On Unix, `\` is part of a name.
        if !cfg!(windows) {
            assert_eq!(n("/t/target\\x"), "/t/target\\x");
        }
    }

    /// Windows paths are split at `\` and `/` alike: two checkouts and two target dirs
    /// normalize to the same text, as Unix ones do, and read back to their own files.
    #[test]
    fn windows_roots_normalize_by_either_separator() {
        WINDOWS_PATHS.with(|w| w.set(true));
        let r = |w: &str, t: &str| Roots {
            target: Some(PathBuf::from(t)),
            src: Some(PathBuf::from(w)),
            ..Roots::default()
        };
        let a = r(r"C:\w\a", r"C:\w\a\target");
        let b = r(r"D:\b", r"D:\b\target\");
        for (x, want) in [
            (
                r"-Ldependency=C:\w\a\target\debug\deps",
                r"-Ldependency=@MMRC_TARGET@\debug\deps",
            ),
            (r"C:\w\a\src\lib.rs", r"@MMRC_SRC@\src\lib.rs"),
            (r"C:\w\a/src/lib.rs", r"@MMRC_SRC@/src/lib.rs"),
            (
                r"--remap-path-prefix=C:\w\a=/mmrc-src",
                "--remap-path-prefix=@MMRC_SRC@=/mmrc-src",
            ),
        ] {
            assert_eq!(a.normalize(x), want, "{x}");
            let other = x
                .replace(r"C:\w\a\target", r"D:\b\target")
                .replace(r"C:\w\a", r"D:\b");
            assert_eq!(b.normalize(&other), want, "{other}");
        }
        // Another path with the root as a string prefix, and a root inside another path.
        assert_eq!(a.normalize(r"C:\w\ab\x"), r"C:\w\ab\x");
        assert_eq!(a.normalize(r"E:\C:\w\a\x"), r"E:\C:\w\a\x");
        assert_eq!(
            a.lexical_tokens(r"C:\w\a\.\src".as_bytes()),
            vec![Token::Src, Token::Lit(br"\.\src".to_vec())]
        );
        assert_eq!(
            a.lexical_tokens(r"C:\w\\a\target\x".as_bytes()),
            vec![Token::Target, Token::Lit(br"\x".to_vec())]
        );
        assert_eq!(
            a.normalize_path(r"C:\w\a\target\debug\x.d"),
            r"@MMRC_TARGET@\debug\x.d"
        );
        assert_eq!(
            b.resolve(r"@MMRC_SRC@\src\lib.rs"),
            Some(Path::new(r"D:\b").join(r"src\lib.rs"))
        );
        WINDOWS_PATHS.with(|w| w.set(false));
    }

    /// A Windows root spelled with each `\` doubled (rustc's JSON messages, a string literal a
    /// build script wrote) is a root too, and is put back doubled: a hit replays the artifact
    /// lines of the leader's target dir as the replaying request's.
    #[test]
    fn escaped_windows_roots_replay_escaped() {
        WINDOWS_PATHS.with(|w| w.set(true));
        let r = |t: &str| Roots {
            target: Some(PathBuf::from(t)),
            src: Some(PathBuf::from(r"C:\w")),
            ..Roots::default()
        };
        let (a, b) = (r(r"C:\t\a"), r(r"D:\t\b"));
        let line = |t: &str| {
            format!(
                r#"{{"artifact":"{}\\debug/deps\\libx.rmeta","emit":"metadata"}} C:\w\src"#,
                t.replace('\\', r"\\")
            )
        };
        let stored = a.normalize_bytes(line(r"C:\t\a").as_bytes());
        assert_eq!(b.denormalize_bytes(&stored), line(r"D:\t\b").into_bytes());
        assert_eq!(
            a.tokens(br#""C:\\w\\src""#),
            vec![
                Token::Lit(b"\"".to_vec()),
                Token::SrcEscaped,
                Token::Lit(br#"\\src""#.to_vec())
            ]
        );
        assert_eq!(escaped(br"/t/a"), b"/t/a");
        WINDOWS_PATHS.with(|w| w.set(false));
    }

    /// Cargo's own settings, which it only inherits from the user's shell, are not part of the
    /// key; everything cargo forwards as package metadata is.
    #[test]
    fn user_only_cargo_vars_excluded_metadata_kept() {
        for name in [
            "CARGO_TERM_COLOR",
            "CARGO_TERM_VERBOSE",
            "CARGO_NET_RETRY",
            "CARGO_NET_GIT_FETCH_WITH_CLI",
            "CARGO_HTTP_TIMEOUT",
            "CARGO_REGISTRIES_CRATES_IO_PROTOCOL",
            "CARGO_REGISTRY_TOKEN",
            "CARGO_INCREMENTAL",
            "CARGO_LOG",
            "CARGO_HOME",
            "CARGO_CACHE_AUTO_CLEAN_FREQUENCY",
            "CARGO_MAKEFLAGS",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_JOBS",
            // `mmrc cargo` sets the build dir to its slot; a plain build
            // without one must share the slot's units.
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            // Cargo's configuration from the environment: where it matters, it is in argv.
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_TARGET",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
            "CARGO_PROFILE_RELEASE_LTO",
            "CARGO_ALIAS_B",
            "CARGO_UNSTABLE_BUILD_STD",
            "CARGO_SOURCE_CRATES_IO_REPLACE_WITH",
            "CARGO_FUTURE_INCOMPAT_REPORT_FREQUENCY",
            "CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS",
            "CARGO_DOC_BROWSER",
            "CARGO_INSTALL_ROOT",
            "RUSTFLAGS",
            "RUSTDOCFLAGS",
            // Other tools' own, and what cargo sets for build scripts only.
            "CARGO_MAKE_GIT_HEAD_LAST_COMMIT_HASH",
            "CARGO_MAKE_TASK",
            "CARGO_FOO",
            "HOST",
            "TARGET",
        ] {
            assert!(!env_in_key(name, &[], false), "{name} is in the key");
            assert!(!env_in_key(name, &[], true), "{name} is in the clippy key");
        }
        for name in [
            "CARGO_PKG_NAME",
            "CARGO_PKG_VERSION",
            "CARGO_CRATE_NAME",
            "CARGO_MANIFEST_DIR",
            "CARGO_MANIFEST_PATH",
            "CARGO_BIN_NAME",
            "CARGO_BIN_EXE_app",
            "CARGO_BIN_FILE_DEP_app",
            "CARGO_STATICLIB_DIR_DEP",
            "CARGO_CFG_TARGET_OS",
            "CARGO_FEATURE_STD",
            "CARGO_TARGET_TMPDIR",
            "CARGO_RUSTC_CURRENT_DIR",
            "CARGO_ENCODED_RUSTFLAGS",
        ] {
            assert!(env_in_key(name, &[], false), "{name} is not in the key");
        }
        assert!(env_in_key("CARGO_PRIMARY_PACKAGE", &[], true));
        // `env_extra` still wins.
        assert!(env_in_key(
            "CARGO_TERM_COLOR",
            &["CARGO_TERM_COLOR".into()],
            false
        ));
    }

    #[cfg(unix)]
    #[test]
    fn key_env_filters_sorts_and_normalizes() {
        let t = Path::new("/t/target");
        let env: Vec<(String, String)> = [
            ("RUSTFLAGS", "-Copt-level=1"),
            ("CARGO_MAKEFLAGS", "-j --jobserver-fds=3,4"),
            ("CARGO_HOME", "/h/.cargo"),
            ("CARGO_TARGET_DIR", "/t/target"),
            ("CARGO_BUILD_JOBS", "8"),
            ("RUSTC_WRAPPER", "mmrc"),
            ("RUSTC_WORKSPACE_WRAPPER", "clippy-driver"),
            ("RUSTC_BOOTSTRAP", "1"),
            ("OUT_DIR", "/t/target/debug/build/x/out"),
            ("CODEX_SESSION_ID", "abc"),
            ("HOME", "/h"),
            ("MY_EXTRA", "v"),
            ("CARGO_PKG_NAME", "old"),
            ("CARGO_PKG_NAME", "foo"),
            ("TARGET", "aarch64-apple-darwin"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let got = key_env(&env, &["MY_EXTRA".to_string()], &tr(t));
        let want: Vec<(String, String)> = [
            ("CARGO_PKG_NAME", "foo"),
            ("MY_EXTRA", "v"),
            ("OUT_DIR", "@MMRC_TARGET@/debug/build/x/out"),
            ("RUSTC_BOOTSTRAP", "1"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(got, want);
    }

    /// The wrapper's prefix for checkout `w` and target dir `t` (no source remaps: the test
    /// toolchain has no commit hash), as cargo's compile gets them first.
    fn remaps(w: &Path, t: &Path) -> Vec<String> {
        vec![
            format!("--remap-path-prefix={}=/mmrc-src", s(w)),
            format!("--remap-path-prefix={}=/mmrc-target", s(t)),
        ]
    }

    #[cfg(unix)]
    #[test]
    fn src_root_is_cwd_for_relative_input() {
        let a = parse(&[OsString::from("crates/a/src/lib.rs")], Path::new("/w")).unwrap();
        assert!(a.input_relative);
        assert_eq!(src_root(&a, &[]), Some(PathBuf::from("/w")));
        // An agreeing CARGO_RUSTC_CURRENT_DIR changes nothing.
        let agree = [("CARGO_RUSTC_CURRENT_DIR".to_string(), "/w".to_string())];
        assert_eq!(src_root(&a, &agree), Some(PathBuf::from("/w")));
        // Any checkout path is normalized, except the filesystem root.
        let spaced = parse(&[OsString::from("src/lib.rs")], Path::new("/my w")).unwrap();
        assert_eq!(src_root(&spaced, &[]), Some(PathBuf::from("/my w")));
        let root = parse(&[OsString::from("src/lib.rs")], Path::new("/")).unwrap();
        assert_eq!(src_root(&root, &[]), None);
    }

    #[cfg(unix)]
    #[test]
    fn src_root_none_for_absolute_input() {
        let pkg = "/h/.cargo/registry/src/i/a-1.0.0";
        let a = parse(
            &[OsString::from(format!("{pkg}/src/lib.rs"))],
            Path::new(pkg),
        )
        .unwrap();
        assert!(!a.input_relative);
        assert_eq!(src_root(&a, &[]), None);
    }

    /// A package outside the workspace is remapped to itself; one of the registry is not, its
    /// home is.
    #[cfg(unix)]
    #[test]
    fn a_package_outside_the_workspace_keeps_its_paths() {
        let of = |pkg: &str| {
            let a = parse(
                &[OsString::from(format!("{pkg}/src/lib.rs"))],
                Path::new(pkg),
            )
            .unwrap();
            let env = [("CARGO_HOME".to_string(), "/h/.cargo".to_string())];
            let roots = Roots::of(&a, &env);
            let remaps = wrapper_remaps(&a, &roots, None, None);
            (roots.package, remaps)
        };
        let to = |a: &str, b: &str| (PathBuf::from(a), b.to_string());
        let (package, remaps) = of("/repo/crates/a");
        assert_eq!(package.as_deref(), Some(Path::new("/repo/crates/a")));
        assert_eq!(
            remaps,
            [
                to("/h/.cargo", "/h/.cargo"),
                to("/repo/crates/a", "/repo/crates/a")
            ]
        );
        let (package, remaps) = of("/h/.cargo/registry/src/i/a-1.0.0");
        assert_eq!(package, None);
        assert_eq!(remaps.len(), 1);
    }

    /// In a git checkout it is all of that, but not one the `CARGO_HOME` is in (a home dir under
    /// git), whose remap would come first.
    #[cfg(unix)]
    #[test]
    fn a_package_outside_the_workspace_has_its_checkout() {
        let td = tempfile::tempdir().unwrap();
        let top = td.path().canonicalize().unwrap();
        let pkg = top.join("repo/crates/a");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        let of = |home: &Path| {
            let input = OsString::from(pkg.join("src/lib.rs"));
            let a = parse(&[input], &pkg).unwrap();
            let env = [("CARGO_HOME".to_string(), home.display().to_string())];
            Roots::of(&a, &env).package
        };
        let home = top.join("home");
        assert_eq!(of(&home), Some(pkg.clone()));
        // A worktree's `.git` is a file.
        std::fs::write(top.join("repo/.git"), "gitdir: /x\n").unwrap();
        assert_eq!(of(&home), Some(top.join("repo")));
        assert_eq!(of(&top.join("repo/home")), Some(pkg.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn src_root_none_when_rustc_current_dir_disagrees() {
        let a = parse(&[OsString::from("src/lib.rs")], Path::new("/w")).unwrap();
        let other = [(
            "CARGO_RUSTC_CURRENT_DIR".to_string(),
            "/elsewhere".to_string(),
        )];
        assert_eq!(src_root(&a, &other), None);
    }

    /// Roots become typed tokens; placeholder text stays literal; aliases merge into
    /// the surrounding text.
    #[cfg(unix)]
    #[test]
    fn tokens_split_values_at_roots() {
        let r = Roots {
            target: Some("/w/target".into()),
            src: Some("/w".into()),
            aliases: vec![("/ov/home".into(), "/h/.cargo".into())],
            ..Roots::default()
        };
        let lit = |x: &str| Token::Lit(x.as_bytes().to_vec());
        assert_eq!(
            r.tokens(b"-L/w/target/x:/w/src"),
            vec![lit("-L/w/target/x:"), Token::Src, lit("/src")]
        );
        assert_eq!(
            r.tokens(b"/w/target/d=/w"),
            vec![Token::Target, lit("/d="), Token::Src]
        );
        assert_eq!(
            r.tokens(format!("{TARGET_PLACEHOLDER}/x").as_bytes()),
            vec![lit("@MMRC_TARGET@/x")]
        );
        assert_eq!(
            r.tokens(b"/ov/home/registry"),
            vec![lit("/h/.cargo/registry")]
        );
        assert_eq!(r.tokens(b""), vec![]);
    }

    #[test]
    fn normalize_longest_root_wins() {
        let r = Roots {
            target: Some("/w/target".into()),
            src: Some("/w".into()),
            aliases: vec![],
            ..Roots::default()
        };
        assert_eq!(r.normalize("/w/target/debug/x"), "@MMRC_TARGET@/debug/x");
        assert_eq!(
            r.normalize("--remap-path-prefix=/w=/mmrc-src"),
            "--remap-path-prefix=@MMRC_SRC@=/mmrc-src"
        );
        assert_eq!(r.normalize("/wx/y"), "/wx/y");
        assert_eq!(
            r.normalize("/w/src/lib.rs /w/target/x /w"),
            "@MMRC_SRC@/src/lib.rs @MMRC_TARGET@/x @MMRC_SRC@"
        );
        // Bytes: the same rules, also for text that is not UTF-8; and back, under other roots.
        let raw = b"\xff /w/target/a /w/b /wx".to_vec();
        let norm = r.normalize_bytes(&raw);
        assert_eq!(r.denormalize_bytes(&norm), raw);
        let other = Roots {
            target: Some("/v/t".into()),
            src: Some("/v".into()),
            aliases: vec![],
            ..Roots::default()
        };
        assert_eq!(other.denormalize_bytes(&norm), b"\xff /v/t/a /v/b /wx");
        // A root unset on the way back reads as its placeholder.
        assert_eq!(
            Roots::default().denormalize_bytes(&norm),
            b"\xff @MMRC_TARGET@/a @MMRC_SRC@/b /wx"
        );
        // Aliases map to their real path, not to a placeholder.
        let al = Roots {
            aliases: vec![("/ov/home".into(), "/h/.cargo".into())],
            ..r.clone()
        };
        assert_eq!(al.normalize("/ov/home/registry"), "/h/.cargo/registry");
        // Placeholder paths resolve against the roots; unset roots don't resolve.
        assert_eq!(r.resolve("@MMRC_SRC@/a.rs"), Some("/w/a.rs".into()));
        assert_eq!(r.resolve("@MMRC_TARGET@"), Some("/w/target".into()));
        assert_eq!(r.resolve("/abs/x"), Some("/abs/x".into()));
        assert_eq!(Roots::default().resolve("@MMRC_SRC@/a.rs"), None);
    }

    /// Stored text is typed segments, so text round-trips whatever it contains, the
    /// placeholders' text included, and only real roots move to another checkout. (These roots
    /// have no alias and no other spelling, which come back as the path they read as.)
    #[test]
    fn stored_bytes_round_trip_placeholder_text() {
        let a = Roots {
            target: Some("/w/target".into()),
            src: Some("/w".into()),
            aliases: vec![],
            ..Roots::default()
        };
        let b = Roots {
            target: Some("/v/target".into()),
            src: Some("/v".into()),
            aliases: vec![],
            ..Roots::default()
        };
        let samples: Vec<Vec<u8>> = vec![
            format!("{TARGET_PLACEHOLDER}/x {SRC_PLACEHOLDER} /w/src/lib.rs").into_bytes(),
            format!("@{SRC_PLACEHOLDER}@@{TARGET_PLACEHOLDER}").into_bytes(),
            b"L\x00\x00\x00\x00\x00\x00\x00\x09TS\xff\xfe".to_vec(),
            b"@MMRC_TARG".to_vec(),
            Vec::new(),
            (0..=255u8).collect(),
        ];
        for raw in &samples {
            let norm = a.normalize_bytes(raw);
            assert_eq!(&a.denormalize_bytes(&norm), raw, "{raw:?}");
        }
        // Moved to checkout `b`: the placeholder text stays, the root follows.
        let raw = format!("{SRC_PLACEHOLDER} at /w/src/lib.rs:1 {TARGET_PLACEHOLDER}/x");
        let moved = b.denormalize_bytes(&a.normalize_bytes(raw.as_bytes()));
        let want = format!("{SRC_PLACEHOLDER} at /v/src/lib.rs:1 {TARGET_PLACEHOLDER}/x");
        assert_eq!(String::from_utf8(moved).unwrap(), want);
        // A damaged encoding comes back as it is.
        for bad in [&b"X"[..], b"L\x05", b"L\x09\x00\x00\x00\x00\x00\x00\x00ab"] {
            assert_eq!(a.denormalize_bytes(bad), bad);
        }
    }

    /// `a` with `prefix` as its first arguments (where the wrapper puts its remaps).
    fn prefixed(mut a: RustcArgs, prefix: &[String]) -> RustcArgs {
        a.argv.splice(0..0, prefix.iter().cloned());
        a
    }

    fn rm(from: &Path, to: &str) -> String {
        format!("--remap-path-prefix={}={to}", s(from))
    }

    /// The exact prefix carries the `CARGO_HOME` element (after the source remaps,
    /// before the root remaps) whenever the request has a `CARGO_HOME`; without it the prefix
    /// isn't exact, and the root remaps then bind. The element itself binds nothing.
    #[test]
    fn exact_prefix_carries_cargo_home() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&w, "target");
        let home = f.root.join("home");
        let mut e = env(&w, &t);
        set(&mut e, "HOME", &s(&home));
        let ch = home.join(".cargo");
        let elem = rm(&ch, &s(&ch));
        let roots = remaps(&w, &t);
        let with: Vec<String> = std::iter::once(elem.clone()).chain(roots.clone()).collect();
        let a = prefixed(lib_args(&w, &t, &[]), &with);
        let r = Roots::of(&a, &e);
        assert_eq!(r.cargo_home, Some((ch.clone(), ch.clone())));
        assert_eq!(wrapper_prefix_len(&a, &r, &f.tc), Some(3));
        assert!(!user_remap_overlaps(&a, &r, &f.tc));
        let without = prefixed(lib_args(&w, &t, &[]), &roots);
        assert_eq!(wrapper_prefix_len(&without, &r, &f.tc), None);
        assert!(
            user_remap_overlaps(&without, &r, &f.tc),
            "not exact: ours bind"
        );
        // Without HOME or CARGO_HOME there is no element.
        let plain = Roots::of(&without, &env(&w, &t));
        assert_eq!(plain.cargo_home, None);
        assert_eq!(wrapper_prefix_len(&without, &plain, &f.tc), Some(2));
    }

    /// A compile in a `CARGO_HOME` overlay (`CARGO_HOME=<overlay>`,
    /// `MMRC_CARGO_HOME_REAL=<real>`) reads the overlay as the real `CARGO_HOME`: its prefix
    /// remaps overlay to real, and it keys like the same compile run with the real one, from any
    /// overlay.
    #[test]
    fn overlay_alias_normalizes_to_real() {
        let f = fx();
        // Joined part by part: the paths compare as text, with the platform's separator.
        let dir = |p: &str| p.split('/').fold(f.root.clone(), |d, x| d.join(x));
        let real = dir("home/.cargo");
        let key_in = |home: &Path, overlay: bool| {
            let pkg = home.join("registry/src/idx/reg-1.0.0");
            write(&pkg.join("src/lib.rs"), "pub fn r() {}\n");
            let t = target_new(&f.root, "t");
            let os: Vec<OsString> = [
                "--crate-name".to_string(),
                "reg".into(),
                s(&pkg.join("src/lib.rs")),
                "--crate-type".into(),
                "lib".into(),
                "--emit=dep-info,metadata,link".into(),
                "--out-dir".into(),
                s(&out_dir(&t)),
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            let a = parse(&os, &pkg).unwrap();
            let mut e = vec![
                ("CARGO_HOME".to_string(), s(home)),
                ("CARGO_MANIFEST_DIR".to_string(), s(&pkg)),
            ];
            if overlay {
                e.push((REAL_CARGO_HOME_VAR.to_string(), s(&real)));
            }
            let r = Roots::of(&a, &e);
            let prefix: Vec<String> = wrapper_remaps(&a, &r, None, None)
                .into_iter()
                .map(|(from, to)| rm(&from, &to))
                .collect();
            // An overlay's: the real one to itself first, then the overlay to the real one.
            let elements = if overlay {
                vec![rm(&real, &s(&real)), rm(home, &s(&real))]
            } else {
                vec![rm(home, &s(home))]
            };
            assert_eq!(prefix[..elements.len()], elements, "to the real CARGO_HOME");
            let a = prefixed(a, &prefix);
            assert_eq!(wrapper_prefix_len(&a, &r, &f.tc), Some(prefix.len()));
            f.key(&a, &e)
        };
        let plain = key_in(&real, false);
        assert_eq!(key_in(&dir("state/cargo-home/1-2-0"), true), plain);
        assert_eq!(key_in(&dir("state/cargo-home/3-4-1"), true), plain);
        // Another real CARGO_HOME is another key.
        assert_ne!(key_in(&dir("other/.cargo"), false), plain);
    }

    /// A registry crate built with `CARGO_HOME` a link to the real one (a pool slot's) runs
    /// rustc in its package's real dir (the link resolved). The real `CARGO_HOME` is remapped
    /// to itself, before the link's element, so that dir is remapped as in a plain build (and
    /// as a peer remaps it): the remap is not keyed, and the two key alike.
    #[cfg(unix)]
    #[test]
    fn linked_cargo_home_remaps_the_real_one_to_itself() {
        let f = fx();
        let real = f.root.join("home/.cargo");
        let pkg = real.join("registry/src/idx/reg-1.0.0");
        write(&pkg.join("src/lib.rs"), "pub fn r() {}\n");
        let link = f.root.join("pool/slot-0.cargo-home");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let t = target_new(&f.root, "t");
        let key_in = |home: &Path, linked: bool| {
            let root = home.join("registry/src/idx/reg-1.0.0/src/lib.rs");
            let os: Vec<OsString> = [
                "--crate-name".to_string(),
                "reg".into(),
                s(&root),
                "--crate-type".into(),
                "lib".into(),
                "--emit=dep-info,metadata,link".into(),
                "--out-dir".into(),
                s(&out_dir(&t)),
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            let a = parse(&os, &pkg).unwrap();
            let mut e = vec![
                ("CARGO_HOME".to_string(), s(home)),
                ("CARGO_MANIFEST_DIR".to_string(), s(&pkg)),
            ];
            if linked {
                e.push((REAL_CARGO_HOME_VAR.to_string(), s(&real)));
            }
            let r = Roots::of(&a, &e);
            let prefix: Vec<String> = wrapper_remaps(&a, &r, None, None)
                .into_iter()
                .map(|(from, to)| rm(&from, &to))
                .collect();
            let a = prefixed(a, &prefix);
            assert_eq!(wrapper_prefix_len(&a, &r, &f.tc), Some(prefix.len()));
            (prefix, f.key(&a, &e))
        };
        let (plain_prefix, plain) = key_in(&real, false);
        let (prefix, linked) = key_in(&link, true);
        assert_eq!(prefix[0], rm(&real, &s(&real)), "{prefix:?}");
        assert_eq!(prefix[1], rm(&link, &s(&real)), "{prefix:?}");
        assert_eq!(prefix[1..].len(), plain_prefix.len());
        assert_eq!(linked, plain);
    }

    /// In an overlay, each user remap that covers the real `CARGO_HOME` (its FROM is
    /// it, inside it or an ancestor of it) gets a twin rewritten onto the overlay right after
    /// the `CARGO_HOME` element, so overlay sources come out as the real ones do in a plain
    /// build; the twins aren't keyed, so both key alike. A user remap that covers the overlay's
    /// own path binds instead (it would win over the twins), keying apart from a plain build.
    #[cfg(unix)]
    #[test]
    fn user_remaps_of_the_real_home_follow_into_the_overlay() {
        let f = fx();
        let real = f.root.join("home/.cargo");
        let overlay = f.root.join("state/cargo-home/1-2-0");
        let run = |home: &Path, overlaid: bool, user: &str| {
            let pkg = home.join("registry/src/idx/reg-1.0.0");
            write(&pkg.join("src/lib.rs"), "pub fn r() {}\n");
            let t = target_new(&f.root, "t");
            let os: Vec<OsString> = [
                "--crate-name".to_string(),
                "reg".into(),
                s(&pkg.join("src/lib.rs")),
                "--crate-type".into(),
                "lib".into(),
                "--emit=dep-info,metadata,link".into(),
                "--out-dir".into(),
                s(&out_dir(&t)),
                user.to_string(),
            ]
            .into_iter()
            .map(OsString::from)
            .collect();
            let a = parse(&os, &pkg).unwrap();
            let mut e = vec![
                ("CARGO_HOME".to_string(), s(home)),
                ("CARGO_MANIFEST_DIR".to_string(), s(&pkg)),
            ];
            if overlaid {
                e.push((REAL_CARGO_HOME_VAR.to_string(), s(&real)));
            }
            let r = Roots::of(&a, &e);
            let prefix: Vec<String> = wrapper_remaps(&a, &r, None, None)
                .into_iter()
                .map(|(from, to)| rm(&from, &to))
                .collect();
            let a = prefixed(a, &prefix);
            assert_eq!(
                wrapper_prefix_len(&a, &r, &f.tc),
                Some(prefix.len()),
                "{prefix:?}"
            );
            (prefix, f.key(&a, &e), user_remap_overlaps(&a, &r, &f.tc))
        };
        let home_dir = real.parent().unwrap();
        for (user, twin) in [
            (rm(&real, "/cargo"), rm(&overlay, "/cargo")),
            (
                rm(&real.join("registry/src"), "/crates"),
                rm(&overlay.join("registry/src"), "/crates"),
            ),
            (rm(home_dir, "/h"), rm(&overlay, "/h/.cargo")),
        ] {
            let (plain_prefix, plain, plain_bound) = run(&real, false, &user);
            let (prefix, over, bound) = run(&overlay, true, &user);
            assert_eq!(prefix[0], rm(&real, &s(&real)));
            assert_eq!(prefix[1], rm(&overlay, &s(&real)));
            assert_eq!(prefix[2], twin, "{user}");
            assert_eq!(prefix.len(), plain_prefix.len() + 2);
            assert!(!plain_bound && !bound, "{user}");
            assert_eq!(over, plain, "{user}: the twin is not keyed");
        }
        // Unrelated remaps get no twin.
        let unrelated = rm(&f.root.join("elsewhere"), "/e");
        let (prefix, _, _) = run(&overlay, true, &unrelated);
        assert_eq!(prefix.len(), run(&real, false, &unrelated).0.len() + 1);
        // FROM covering the overlay itself (`$HOME`-style, when the pool is under it): bound,
        // keyed apart from the plain build, where it covers nothing.
        let wide = rm(&f.root.join("state"), "/r");
        let (_, plain, plain_bound) = run(&real, false, &wide);
        let (_, over, bound) = run(&overlay, true, &wide);
        assert!(bound && !plain_bound);
        assert_ne!(over, plain);
    }

    /// A toolchain inside the checkout gets the wrapper's checkout remap for
    /// its std paths (rustc applies the last matching remap), so its place in the checkout
    /// decides them. Its rust-src dir is keyed split at the roots: two checkouts with the
    /// toolchain at the same place share; at different places they don't.
    #[cfg(unix)]
    #[test]
    fn rust_src_dir_inside_the_checkout_keyed_at_the_roots() {
        let f = fx();
        let key = |name: &str, place: &str| {
            let w = checkout(&f.root, name);
            let t = target_new(&w, "target");
            let tc = Toolchain {
                sysroot: w.join(place),
                commit: "abc123".into(),
                ..f.tc.clone()
            };
            let rust_src = tc.sysroot.join("lib/rustlib/src/rust");
            fs::create_dir_all(&rust_src).unwrap();
            let prefix = [
                rm(&rust_src, "/rustc/abc123"),
                rm(&w, "/mmrc-src"),
                rm(&t, "/mmrc-target"),
            ];
            let a = prefixed(lib_args(&w, &t, &[]), &prefix);
            assert_eq!(
                wrapper_prefix_len(&a, &Roots::of(&a, &env(&w, &t)), &tc),
                Some(3)
            );
            prekey(&tc, &a, &env(&w, &t), &[], false, &f.hc, &link()).unwrap()
        };
        assert_eq!(key("A", "tc"), key("B", "tc"));
        assert_ne!(key("C", "tc"), key("D", "tools/tc"));
    }

    /// Only an exact wrapper prefix (this toolchain's source remaps, path and hash, then
    /// the request's checkout and target dir remaps, in order) is exempt. Every other remap whose
    /// FROM is a root, an ancestor of one or inside one counts, wherever it is and whatever its
    /// text; one of an unrelated dir, a string-prefix sibling or a relative FROM never does.
    #[cfg(unix)]
    #[test]
    fn user_remap_overlaps_unless_exact_wrapper_prefix() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&w, "target");
        // A toolchain inside the checkout, with rust-src (and no rustc-src).
        let tc = Toolchain {
            sysroot: w.join("tc"),
            commit: "abc123".into(),
            ..f.tc.clone()
        };
        let rust_src = w.join("tc/lib/rustlib/src/rust");
        fs::create_dir_all(&rust_src).unwrap();
        let src = rm(&w, "/mmrc-src");
        let target = rm(&t, "/mmrc-target");
        let exact = vec![rm(&rust_src, "/rustc/abc123"), src.clone(), target.clone()];
        let overlaps = |prefix: &[String], tail: &[String]| {
            let a = prefixed(lib_args(&w, &t, tail), prefix);
            user_remap_overlaps(&a, &Roots::of(&a, &env(&w, &t)), &tc)
        };
        assert!(!overlaps(&exact, &[]), "the wrapper's own prefix");
        for no in [
            rm(&f.root.join("elsewhere"), "/x"),
            // (c) A CARGO_HOME outside both roots.
            rm(&f.root.join("cargo-home/registry/src"), "/registry"),
            rm(&f.root.join("wx"), "/x"),
            "--remap-path-prefix=w=/x".to_string(),
        ] {
            assert!(!overlaps(&exact, std::slice::from_ref(&no)), "{no}");
        }
        for yes in [
            // The same text as ours, after ours, is the user's.
            src.clone(),
            target.clone(),
            rm(&t, "/mine"),
            rm(&t.join("debug"), "/x"),
            rm(&w.join("src"), "/x"),
            rm(&f.root, "~"),
            rm(&rust_src, "/rustc/abc123"),
        ] {
            assert!(overlaps(&exact, std::slice::from_ref(&yes)), "{yes}");
        }
        for (why, prefix) in [
            // (b) Our root remaps forged in reverse order: the checkout's applies last.
            (
                "reversed",
                vec![exact[0].clone(), target.clone(), src.clone()],
            ),
            ("no source remap", vec![src.clone(), target.clone()]),
            ("no target remap", vec![exact[0].clone(), src.clone()]),
            // (d) The right path, a wrong hash.
            (
                "wrong hash",
                vec![rm(&rust_src, "/rustc/def456"), src.clone(), target.clone()],
            ),
            (
                "another sysroot's",
                vec![
                    rm(&w.join("other/lib/rustlib/src/rust"), "/rustc/abc123"),
                    src.clone(),
                    target.clone(),
                ],
            ),
        ] {
            assert!(overlaps(&prefix, &[]), "{why}");
        }
    }

    /// Through [`prekey`], with checkouts whose target dirs sit at different places
    /// inside them (`A/target`, `B/tgt`): a remap rustc applies after ours to the checkout
    /// renders `/mmrc-src/target/...` in one and `/mmrc-src/tgt/...` in the other, so
    /// the two must not share. A remap of an unrelated dir keeps sharing.
    #[test]
    fn remaps_not_in_an_exact_prefix_bind_the_prekey() {
        let f = fx();
        let (wa, wb) = (checkout(&f.root, "A"), checkout(&f.root, "B"));
        let (ta, tb) = (target_new(&wa, "target"), target_new(&wb, "tgt"));
        let key = |w: &Path, t: &Path, prefix: &[String], tail: &[String]| {
            f.key(&prefixed(lib_args(w, t, tail), prefix), &env(w, t))
        };
        let ours = |w: &Path, t: &Path| vec![rm(w, "/mmrc-src"), rm(t, "/mmrc-target")];
        assert_eq!(
            key(&wa, &ta, &ours(&wa, &ta), &[]),
            key(&wb, &tb, &ours(&wb, &tb), &[]),
            "the wrapper's prefix shares"
        );
        // (c) A user remap of an unrelated dir still shares.
        let home = [rm(&f.root.join("cargo-home"), "/cargo")];
        assert_eq!(
            key(&wa, &ta, &ours(&wa, &ta), &home),
            key(&wb, &tb, &ours(&wb, &tb), &home)
        );
        // (a) RUSTFLAGS=--remap-path-prefix=$PWD=/mmrc-src.
        assert_ne!(
            key(&wa, &ta, &ours(&wa, &ta), &[rm(&wa, "/mmrc-src")]),
            key(&wb, &tb, &ours(&wb, &tb), &[rm(&wb, "/mmrc-src")])
        );
        // (b) Our root remaps forged in reverse order.
        let reversed = |w: &Path, t: &Path| vec![rm(t, "/mmrc-target"), rm(w, "/mmrc-src")];
        assert_ne!(
            key(&wa, &ta, &reversed(&wa, &ta), &[]),
            key(&wb, &tb, &reversed(&wb, &tb), &[])
        );
        // A lone checkout remap first (no target remap after it).
        assert_ne!(
            key(&wa, &ta, &[rm(&wa, "/mmrc-src")], &[]),
            key(&wb, &tb, &[rm(&wb, "/mmrc-src")], &[])
        );
    }

    /// [`wrapper_remaps`] puts the deeper root's remap last, so that it wins for its own
    /// paths: the checkout's when the checkout is inside the target dir, else the target dir's.
    #[cfg(unix)]
    #[test]
    fn wrapper_remaps_put_the_deeper_root_last() {
        let f = fx();
        let order = |w: &Path, t: &Path| {
            let a = lib_args(w, t, &[]);
            wrapper_remaps(&a, &Roots::of(&a, &env(w, t)), None, None)
                .into_iter()
                .map(|(_, to)| to)
                .collect::<Vec<_>>()
        };
        let (src, target) = (REMAP_SRC.to_string(), REMAP_TARGET.to_string());
        let outer = target_new(&f.root, "outer");
        let inside_target = checkout(&outer, "package/foo");
        assert_eq!(
            order(&inside_target, &outer),
            [target.clone(), src.clone()],
            "checkout inside the target dir"
        );
        let w = checkout(&f.root, "w");
        let inside_checkout = target_new(&w, "target");
        assert_eq!(
            order(&w, &inside_checkout),
            [src.clone(), target.clone()],
            "target dir inside the checkout"
        );
        let disjoint = target_new(&f.root, "t");
        assert_eq!(
            order(&w, &disjoint),
            [src.clone(), target.clone()],
            "disjoint"
        );
        // A tie (the checkout is the target dir, however spelled): the target dir's is last.
        let same = checkout(&f.root, "same");
        target_new(&f.root, "same");
        for spelled in ["same", "/same", "./same", "same/"] {
            let t = PathBuf::from(format!("{}/{spelled}", s(&f.root)));
            assert_eq!(
                order(&same, &t),
                [src.clone(), target.clone()],
                "checkout == target dir, spelled {t:?}"
            );
            let a = lib_args(&same, &t, &[]);
            let froms: Vec<PathBuf> =
                wrapper_remaps(&a, &Roots::of(&a, &env(&same, &t)), None, None)
                    .into_iter()
                    .map(|(from, _)| from)
                    .collect();
            assert_eq!(
                froms.iter().map(|p| s(p)).collect::<Vec<_>>(),
                [s(&same), s(&same)]
            );
        }
    }

    /// [`Roots::of`] normalizes both roots lexically and keeps another spelling, which
    /// then reads as its root (in the key's tokens and the needles); a `..` component stays and
    /// does not bind the unit.
    #[cfg(unix)]
    #[test]
    fn roots_normalized_lexically_spellings_read_as_roots() {
        let f = fx();
        let w = checkout(&f.root, "w");
        target_new(&w, "target");
        let t = PathBuf::from(format!("{}//./target", s(&w)));
        let a = lib_args(&w, &t, &[]);
        let r = Roots::of(&a, &env(&w, &t));
        assert_eq!(r.target.as_deref().map(s), Some(s(&w.join("target"))));
        assert_eq!(r.src.as_deref().map(s), Some(s(&w)));
        assert!(!r.has_parent_dir());
        let spelled = format!("{}//./target/debug/x", s(&w));
        assert_eq!(
            r.tokens(spelled.as_bytes()),
            [Token::Target, Token::Lit(b"/debug/x".to_vec())]
        );
        assert!(r.needles().iter().any(|n| n.ends_with(b"//./target")));
        // Whatever the spelling, the same unit keys alike.
        let plain = lib_args(&w, &w.join("target"), &[]);
        assert_eq!(
            f.key(&a, &env(&w, &t)),
            f.key(&plain, &env(&w, &w.join("target")))
        );
        // `..` stays verbatim and does not bind, so the same layout in another dir
        // shares: `CARGO_TARGET_DIR=../tgt` (cargo passes `<cwd>/../tgt/...`), and `x/../target`.
        let key_dotdot = |name: &str, spelled: &str| {
            let d = f.root.join(name);
            let w = checkout(&d, "w");
            target_new(&d, "tgt");
            target_new(&w, "target");
            fs::create_dir_all(w.join("x")).unwrap();
            let t = w.join(spelled);
            let a = lib_args(&w, &t, &[]);
            let e = env(&w, &t);
            let r = Roots::of(&a, &e);
            assert!(r.has_parent_dir());
            assert_eq!(r.target.as_deref(), Some(t.as_path()), "kept verbatim");
            assert!(!bound_to_roots(&a, &r, &f.tc));
            f.key(&a, &e)
        };
        assert_eq!(key_dotdot("d1", "../tgt"), key_dotdot("d2", "../tgt"));
        assert_eq!(
            key_dotdot("d1", "x/../target"),
            key_dotdot("d2", "x/../target")
        );
        // Without `..`, those two share.
        let (d3, d4) = (checkout(&f.root, "d3"), checkout(&f.root, "d4"));
        let (t3, t4) = (target_new(&d3, "target"), target_new(&d4, "target"));
        assert_eq!(
            f.key(&lib_args(&d3, &t3, &[]), &env(&d3, &t3)),
            f.key(&lib_args(&d4, &t4, &[]), &env(&d4, &t4))
        );
    }

    /// Through [`prekey`]: checkouts inside their target dirs, at different places in
    /// them (`TA/package/foo`, `TB/x/foo`). The wrapper's prefix (target dir remap, then the
    /// checkout's) shares; the other order is not an exact prefix and binds, since rustc then
    /// prints `/mmrc-target/package/foo/...` in one and `/mmrc-target/x/foo/...` in the
    /// other.
    #[cfg(unix)]
    #[test]
    fn checkout_inside_target_dir_binds_unless_its_remap_comes_last() {
        let f = fx();
        let (ta, tb) = (target_new(&f.root, "TA"), target_new(&f.root, "TB"));
        let (wa, wb) = (checkout(&ta, "package/foo"), checkout(&tb, "x/foo"));
        let ours = |w: &Path, t: &Path| vec![rm(t, "/mmrc-target"), rm(w, "/mmrc-src")];
        let reversed = |w: &Path, t: &Path| vec![rm(w, "/mmrc-src"), rm(t, "/mmrc-target")];
        let run = |prefix: &dyn Fn(&Path, &Path) -> Vec<String>, w: &Path, t: &Path| {
            let a = prefixed(lib_args(w, t, &[]), &prefix(w, t));
            let e = env(w, t);
            let bound = user_remap_overlaps(&a, &Roots::of(&a, &e), &f.tc);
            (bound, f.key(&a, &e))
        };
        let (bound_a, ka) = run(&ours, &wa, &ta);
        let (bound_b, kb) = run(&ours, &wb, &tb);
        assert!(!bound_a && !bound_b, "the wrapper's prefix is exempt");
        assert_eq!(ka, kb, "and shares");
        let (bound_a, ka) = run(&reversed, &wa, &ta);
        let (bound_b, kb) = run(&reversed, &wb, &tb);
        assert!(
            bound_a && bound_b,
            "the reversed order is not an exact prefix"
        );
        assert_ne!(ka, kb, "and binds");
    }

    /// Leading remaps shaped like source remaps, for checkouts `A` and `B` under
    /// `<root>/p/lib/rustlib/src/rust` (each with its target dir inside). Without our root
    /// remaps after them, rustc renders `/rustc/abc/A/...` and `/rustc/abc/B/...`.
    #[cfg(unix)]
    #[test]
    fn source_remap_containing_a_checkout_binds_without_an_exact_prefix() {
        let f = fx();
        let p = f.root.join("p");
        let src_dir = p.join("lib/rustlib/src/rust");
        let (wa, wb) = (checkout(&src_dir, "A"), checkout(&src_dir, "B"));
        let (ta, tb) = (target_new(&wa, "target"), target_new(&wb, "target"));
        let remap = rm(&src_dir, "/rustc/abc");
        let first = |tc: &Toolchain, w: &Path, t: &Path| {
            let a = prefixed(lib_args(w, t, &[]), std::slice::from_ref(&remap));
            let e = env(w, t);
            let bound = user_remap_overlaps(&a, &Roots::of(&a, &e), tc);
            (
                bound,
                prekey(tc, &a, &e, &[], false, &f.hc, &link()).unwrap(),
            )
        };
        // Not this toolchain's (whose sysroot is `<root>/sysroot`).
        // And this toolchain's own (path and hash), but not followed by our root remaps.
        let own = Toolchain {
            sysroot: p.clone(),
            commit: "abc".into(),
            ..f.tc.clone()
        };
        for tc in [&f.tc, &own] {
            let (bound_a, ka) = first(tc, &wa, &ta);
            let (bound_b, kb) = first(tc, &wb, &tb);
            assert!(bound_a && bound_b);
            assert_ne!(ka, kb);
        }
    }

    /// A user remap covering the checkout keys the unit by the checkout's literal path:
    /// the same member in two checkouts (each with its target dir inside) no longer shares.
    #[test]
    fn user_remap_of_the_checkout_binds_the_prekey_to_it() {
        let f = fx();
        let (wa, wb) = (checkout(&f.root, "A"), checkout(&f.root, "B"));
        let (ta, tb) = (target_new(&wa, "target"), target_new(&wb, "target"));
        assert_eq!(
            f.key(&lib_args(&wa, &ta, &[]), &env(&wa, &ta)),
            f.key(&lib_args(&wb, &tb, &[]), &env(&wb, &tb)),
            "shared without a user remap"
        );
        // Of the checkout, and of a dir inside it.
        for sub in ["", "/src"] {
            let user = |w: &Path| vec![format!("--remap-path-prefix={}{sub}=/co", s(w))];
            let a = f.key(&lib_args(&wa, &ta, &user(&wa)), &env(&wa, &ta));
            let b = f.key(&lib_args(&wb, &tb, &user(&wb)), &env(&wb, &tb));
            assert_ne!(a, b, "{sub:?}");
        }
    }

    /// A unit whose root the user remaps is keyed to its roots: two target dirs never
    /// share it, while the same remap of a dir outside both keeps sharing.
    #[test]
    fn user_remap_of_a_root_binds_the_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        let user = |t: &Path| vec![format!("--remap-path-prefix={}=/mine", s(t))];
        let a = lib_args(&w, &ta, &user(&ta));
        let b = lib_args(&w, &tb, &user(&tb));
        assert_ne!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
        let ancestor = vec![format!("--remap-path-prefix={}=~", s(&f.root))];
        let a = lib_args(&w, &ta, &ancestor);
        let b = lib_args(&w, &tb, &ancestor);
        assert_ne!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
        let outside = vec!["--remap-path-prefix=/opt/x=/x".to_string()];
        let a = lib_args(&w, &ta, &outside);
        let b = lib_args(&w, &tb, &outside);
        assert_eq!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
    }

    #[test]
    fn replace_whole_path_rules() {
        assert_eq!(
            replace_whole_path("/a/b/c /a/bc /a/b=x /a/b", "/a/b", "Z"),
            "Z/c /a/bc Z=x Z"
        );
        // Followed by anything but `/`, `=` or the end, it is not a whole path.
        assert_eq!(replace_whole_path("/a/b /a/b", "/a/b", "Z"), "/a/b Z");
        assert_eq!(replace_whole_path("x/a/b", "/a/b", "Z"), "x/a/b");
        assert_eq!(
            replace_whole_path_bytes(b"\xfe /a/b/c", b"/a/b", b"Z"),
            b"\xfe Z/c".to_vec()
        );
    }

    #[test]
    fn same_member_in_two_checkouts_same_prekey() {
        let f = fx();
        let (wa, wb) = (checkout(&f.root, "A"), checkout(&f.root, "B"));
        let (ta, tb) = (target_new(&wa, "target"), target_new(&wb, "target"));
        let a = prefixed(lib_args(&wa, &ta, &[]), &remaps(&wa, &ta));
        let b = prefixed(lib_args(&wb, &tb, &[]), &remaps(&wb, &tb));
        assert_eq!(Roots::of(&a, &env(&wa, &ta)).src, Some(wa.clone()));
        assert_eq!(Roots::of(&a, &env(&wa, &ta)).target, Some(ta.clone()));
        assert_eq!(f.key(&a, &env(&wa, &ta)), f.key(&b, &env(&wb, &tb)));
        // Without a src root (absolute crate root) the checkout path keeps them apart.
        let abs = |w: &Path, t: &Path| {
            let mut x = prefixed(lib_args(w, t, &[]), &remaps(w, t));
            x.input_relative = false;
            x
        };
        assert_ne!(
            f.key(&abs(&wa, &ta), &env(&wa, &ta)),
            f.key(&abs(&wb, &tb), &env(&wb, &tb))
        );
    }

    #[test]
    fn member_content_change_changes_prekey() {
        let f = fx();
        let (wa, wb) = (checkout(&f.root, "A"), checkout(&f.root, "B"));
        let (ta, tb) = (target_new(&f.root, "ta"), target_new(&f.root, "tb"));
        fs::write(wb.join("src/lib.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
        let a = prefixed(lib_args(&wa, &ta, &[]), &remaps(&wa, &ta));
        let b = prefixed(lib_args(&wb, &tb, &[]), &remaps(&wb, &tb));
        assert_ne!(f.key(&a, &env(&wa, &ta)), f.key(&b, &env(&wb, &tb)));
    }

    #[test]
    fn bound_key_differs_by_src_root() {
        let k = [5u8; 32];
        let r = |src: &str| Roots {
            target: Some("/t".into()),
            src: Some(src.into()),
            aliases: vec![],
            ..Roots::default()
        };
        assert_eq!(bound_key(&k, &r("/A")), bound_key(&k, &r("/A")));
        assert_ne!(bound_key(&k, &r("/A")), bound_key(&k, &r("/B")));
        assert_ne!(bound_key(&k, &r("/A")), bound_key(&k, &tr(Path::new("/t"))));
    }

    #[cfg(unix)]
    #[test]
    fn rust_src_remap_keyed_by_hash_not_sysroot() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        let with = |sysroot: &Path, hash: &str| {
            let mut a = plain.clone();
            a.argv.insert(
                0,
                format!(
                    "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/{hash}",
                    s(sysroot)
                ),
            );
            a
        };
        let key_with =
            |tc: &Toolchain, a: &RustcArgs| prekey(tc, a, &e, &[], false, &f.hc, &link()).unwrap();
        // rust-src here and on the other machine (the toolchain has no commit hash of its own).
        for sysroot in [f.tc.sysroot.clone(), f.root.join("elsewhere/sysroot")] {
            write(
                &sysroot.join("lib/rustlib/src/rust/library/std/src/lib.rs"),
                "",
            );
        }
        let present = f.key(&with(&f.tc.sysroot, "0123abcd"), &e);
        // Remapped vs not, and the hash, change the output bytes: both are keyed.
        assert_ne!(f.key(&plain, &e), present);
        assert_ne!(present, f.key(&with(&f.tc.sysroot, "4567ef01"), &e));
        // The same toolchain at another sysroot path (another machine) keys the same.
        let moved = Toolchain {
            sysroot: f.root.join("elsewhere/sysroot"),
            ..f.tc.clone()
        };
        assert_eq!(present, key_with(&moved, &with(&moved.sysroot, "0123abcd")));
        // Another sysroot's remap is an ordinary argument.
        assert_ne!(present, f.key(&with(&f.root.join("other"), "0123abcd"), &e));
        // rustc applies the last matching remap: an overlapping remap before or after a
        // rust-src remap gives different bytes, so different keys.
        let overlapping = format!("--remap-path-prefix={}=/home", s(&f.root));
        let exact = format!(
            "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/0123abcd",
            s(&f.tc.sysroot)
        );
        let ordered = |flags: [&String; 2]| {
            let mut a = with(&f.tc.sysroot, "0123abcd");
            a.argv.extend(flags.iter().map(|x| x.to_string()));
            f.key(&a, &e)
        };
        assert_ne!(
            ordered([&overlapping, &exact]),
            ordered([&exact, &overlapping])
        );
        // Text that spells a placeholder is never a normalized token. The
        // [R, O, R, L] vs [R, O, L, L]: the last matching remap for std paths is R in one and O
        // in the other.
        let lit = "--remap-path-prefix=@RUST_SRC@=/rustc/0123abcd".to_string();
        let seq = |v: [&String; 4]| {
            let mut a = plain.clone();
            for (i, x) in v.iter().enumerate() {
                a.argv.insert(i, x.to_string());
            }
            f.key(&a, &e)
        };
        assert_ne!(
            seq([&exact, &overlapping, &exact, &lit]),
            seq([&exact, &overlapping, &lit, &lit])
        );
        let mut literal = plain.clone();
        literal.argv.insert(0, lit.clone());
        assert_ne!(present, f.key(&literal, &e));
    }

    /// Another remap whose `from` contains this toolchain's rust-src dir decides
    /// std paths by where the sysroot is, so then the sysroot path is keyed.
    #[cfg(unix)]
    #[test]
    fn rust_src_dir_keyed_when_another_remap_covers_it() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        // The `$HOME=~` case: one peer's rustup home is under `$HOME`, the other's
        // isn't.
        let home = f.root.join("home");
        let inside = Toolchain {
            sysroot: home.join(".rustup/toolchains/x/sysroot"),
            ..f.tc.clone()
        };
        let outside = Toolchain {
            sysroot: f.root.join("opt/rustup/toolchains/x/sysroot"),
            ..f.tc.clone()
        };
        let args_for = |tc: &Toolchain, tail: &[String]| {
            let mut a = plain.clone();
            a.argv.insert(
                0,
                format!(
                    "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/0123abcd",
                    s(&tc.sysroot)
                ),
            );
            a.argv.extend(tail.iter().cloned());
            a
        };
        let k = |tc: &Toolchain, tail: &[String]| {
            prekey(tc, &args_for(tc, tail), &e, &[], false, &f.hc, &link()).unwrap()
        };
        let joined = [format!("--remap-path-prefix={}=~", s(&home))];
        assert_ne!(k(&inside, &joined), k(&outside, &joined));
        // The two-argument form too.
        let split = ["--remap-path-prefix".to_string(), format!("{}=~", s(&home))];
        assert_ne!(k(&inside, &split), k(&outside, &split));
        // Both covered: the path itself decides.
        let all = [format!("--remap-path-prefix={}=/x", s(&f.root))];
        assert_ne!(k(&inside, &all), k(&outside, &all));
        // A remap that covers neither (or only a sibling) keeps the key path-free.
        assert_eq!(k(&inside, &[]), k(&outside, &[]));
        let sibling = [format!("--remap-path-prefix={}/.rustup/tool=~", s(&home))];
        assert_eq!(k(&inside, &sibling), k(&outside, &sibling));
        // A remap inside the rust-src dir overlaps it too. The same argv on both
        // machines matches every std path on one and nothing on the other.
        let sub = |tc: &Toolchain| {
            [format!(
                "--remap-path-prefix={}/lib/rustlib/src/rust/library=/lib",
                s(&tc.sysroot)
            )]
        };
        assert_ne!(k(&inside, &sub(&outside)), k(&outside, &sub(&outside)));
        assert_ne!(k(&inside, &sub(&inside)), k(&outside, &sub(&inside)));
        let split_sub = |tc: &Toolchain| {
            [
                "--remap-path-prefix".to_string(),
                format!("{}/lib/rustlib/src/rust/library=/lib", s(&tc.sysroot)),
            ]
        };
        assert_ne!(
            k(&inside, &split_sub(&outside)),
            k(&outside, &split_sub(&outside))
        );
        // Component-wise, as rustc matches: `.../rust2` is not inside `.../rust`.
        let lookalike = |tc: &Toolchain| {
            [format!(
                "--remap-path-prefix={}/lib/rustlib/src/rust2=/x",
                s(&tc.sysroot)
            )]
        };
        assert_eq!(
            k(&inside, &lookalike(&inside)),
            k(&outside, &lookalike(&inside))
        );
    }

    /// Only the first argument, where the wrapper inserts its remap, is the
    /// path-free rust-src token; the same text anywhere else is an ordinary argument.
    #[cfg(unix)]
    #[test]
    fn rust_src_remap_token_only_at_first_argument() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        let a_tc = Toolchain {
            sysroot: f.root.join("machine-a/sysroot"),
            ..f.tc.clone()
        };
        let b_tc = Toolchain {
            sysroot: f.root.join("machine-b/sysroot"),
            ..f.tc.clone()
        };
        let r = |tc: &Toolchain| {
            format!(
                "--remap-path-prefix={}/lib/rustlib/src/rust=/rustc/0123abcd",
                s(&tc.sysroot)
            )
        };
        let k = |tc: &Toolchain, first: bool, tail: &[String]| {
            let mut a = plain.clone();
            if first {
                a.argv.insert(0, r(tc));
            }
            a.argv.extend(tail.iter().cloned());
            prekey(tc, &a, &e, &[], false, &f.hc, &link()).unwrap()
        };
        // The wrapper's remap alone: shared across machines.
        assert_eq!(k(&a_tc, true, &[]), k(&b_tc, true, &[]));
        // The remap text as the value of `-A` (rustc echoes it in
        // a warning, so stderr names the sysroot).
        let flag_value = |tc: &Toolchain| ["-A".to_string(), r(tc)];
        assert_ne!(
            k(&a_tc, true, &flag_value(&a_tc)),
            k(&b_tc, true, &flag_value(&b_tc))
        );
        // A user-supplied identical remap elsewhere in argv is hashed literally, path and all.
        assert_ne!(k(&a_tc, false, &[r(&a_tc)]), k(&b_tc, false, &[r(&b_tc)]));
        assert_ne!(k(&a_tc, true, &[r(&a_tc)]), k(&b_tc, true, &[r(&b_tc)]));
        assert_ne!(k(&a_tc, false, &[r(&a_tc)]), k(&a_tc, true, &[]));
    }

    /// A toolchain like `f.tc` whose sysroot is `root/name/sysroot`, with the given dirs under
    /// it created (`lib/rustlib/src/rust`, `lib/rustlib/rustc-src/rust`).
    fn machine(root: &Path, name: &str, dirs: &[&str]) -> Toolchain {
        let tc = Toolchain {
            sysroot: root.join(name).join("sysroot"),
            ..toolchain(root)
        };
        fs::create_dir_all(tc.sysroot.join("lib/rustlib")).unwrap();
        for d in dirs {
            fs::create_dir_all(tc.sysroot.join(d)).unwrap();
        }
        tc
    }

    const RUST_SRC: &str = "lib/rustlib/src/rust";
    const RUSTC_SRC: &str = "lib/rustlib/rustc-src/rust";

    /// `--remap-path-prefix=<sysroot>/<dir>=<to><hash>`.
    fn sysroot_remap(tc: &Toolchain, dir: &str, to: &str, hash: &str) -> String {
        format!("--remap-path-prefix={}/{dir}={to}{hash}", s(&tc.sysroot))
    }

    /// The wrapper's remap of rust-src and rustc-dev's sources to the toolchain's own commit
    /// makes rustc write what it writes without them (libraries, proc macros, binaries with
    /// debuginfo, tests, warnings and errors naming std items): a machine with them keys as one
    /// without. Not remapped, remapped to another hash, or a symlinked
    /// dir, they are keyed.
    #[cfg(unix)]
    #[test]
    fn sources_the_wrapper_remaps_key_as_absent() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        let commit = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf";
        let with_commit = |tc: Toolchain| Toolchain {
            commit: commit.into(),
            ..tc
        };
        let bare = with_commit(machine(&f.root, "bare", &[]));
        let full = with_commit(machine(&f.root, "full", &[RUST_SRC, RUSTC_SRC]));
        write(
            &full.sysroot.join(RUST_SRC).join("library/std/src/lib.rs"),
            "",
        );
        write(
            &full
                .sysroot
                .join(RUSTC_SRC)
                .join("compiler/rustc/src/main.rs"),
            "",
        );
        let k = |tc: &Toolchain, remaps: &[String]| {
            let mut a = plain.clone();
            for (i, r) in remaps.iter().enumerate() {
                a.argv.insert(i, r.clone());
            }
            prekey(tc, &a, &e, &[], false, &f.hc, &link()).unwrap()
        };
        let wrapper = |tc: &Toolchain, hash: &str| {
            vec![
                sysroot_remap(tc, RUST_SRC, "/rustc/", hash),
                sysroot_remap(tc, RUSTC_SRC, "/rustc-dev/", hash),
            ]
        };
        let absent = k(&bare, &[]);
        assert_eq!(k(&full, &wrapper(&full, commit)), absent);
        assert_ne!(k(&full, &[]), absent, "present, not remapped");
        assert_ne!(
            k(&full, &wrapper(&full, "0123abcd")),
            absent,
            "remapped to another hash"
        );
        assert_ne!(
            k(&full, &wrapper(&full, commit)[..1]),
            absent,
            "rustc-dev's not remapped"
        );
        let linked = with_commit(machine(&f.root, "linked", &[]));
        fs::create_dir_all(linked.sysroot.join("lib/rustlib/src")).unwrap();
        crate::sys::fs::symlink(full.sysroot.join(RUST_SRC), linked.sysroot.join(RUST_SRC))
            .unwrap();
        assert_ne!(
            k(&linked, &wrapper(&linked, commit)[..1]),
            absent,
            "a symlinked dir"
        );
    }

    /// The first argument spells this toolchain's rust-src remap on a machine without rust-src (the
    /// wrapper inserted nothing) and on one with it. Diagnostics with std spans differ, so does
    /// the key: whether the dir exists is keyed.
    #[cfg(unix)]
    #[test]
    fn forged_first_arg_without_rust_src_keys_differently() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        let tc1 = machine(&f.root, "a", &[]);
        let tc2 = machine(&f.root, "b", &[RUST_SRC]);
        let k = |tc: &Toolchain| {
            let mut a = plain.clone();
            a.argv
                .insert(0, sysroot_remap(tc, RUST_SRC, "/rustc/", "0123abcd"));
            prekey(tc, &a, &e, &[], false, &f.hc, &link()).unwrap()
        };
        assert_ne!(k(&tc1), k(&tc2), "token given without rust-src");
        // Both with rust-src: shared.
        let tc3 = machine(&f.root, "c", &[RUST_SRC]);
        assert_eq!(k(&tc2), k(&tc3));
        // Presence counts without any remap too.
        let none = |tc: &Toolchain| prekey(tc, &plain, &e, &[], false, &f.hc, &link()).unwrap();
        assert_ne!(none(&tc1), none(&tc2));
        // rustc ignores the dir without `library/std/src/lib.rs` (measured on 1.100.1: no std
        // snippet), so a dir alone doesn't key like a usable one.
        write(
            &tc3.sysroot.join(RUST_SRC).join("library/std/src/lib.rs"),
            "",
        );
        assert_ne!(k(&tc2), k(&tc3), "confirm file");
        // A symlinked source dir: its target is keyed, a conservative superset: no rustc
        // measured (1.100.1) puts the destination in its outputs, but one that resolved the
        // link would render paths out of the remap's reach.
        let linked = |name: &str, to: &Path| {
            let tc = machine(&f.root, name, &[]);
            fs::create_dir_all(tc.sysroot.join("lib/rustlib/src")).unwrap();
            crate::sys::fs::symlink(to, tc.sysroot.join(RUST_SRC)).unwrap();
            tc
        };
        let (l1, l2) = (
            linked("l1", &tc3.sysroot.join(RUST_SRC)),
            linked("l2", &tc2.sysroot.join(RUST_SRC)),
        );
        write(
            &tc2.sysroot.join(RUST_SRC).join("library/std/src/lib.rs"),
            "",
        );
        assert_ne!(k(&l1), k(&l2), "symlink target");
        assert_eq!(k(&l1), k(&linked("l3", &tc3.sysroot.join(RUST_SRC))));
    }

    /// `lib/rustlib/rustc-src/rust` (rustc-dev) is treated exactly like rust-src:
    /// the wrapper's `=/rustc-dev/<hash>` remap is a path-free token only at its fixed position
    /// (right after the rust-src remap, or first without one); presence and hash are keyed; a
    /// remap overlapping the dir in either direction keys its path.
    #[cfg(unix)]
    #[test]
    fn rustc_src_remap_keyed_like_rust_src() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let plain = lib_args(&w, &t, &[]);
        let both = [RUST_SRC, RUSTC_SRC];
        let (a, b) = (machine(&f.root, "a", &both), machine(&f.root, "b", &both));
        let rs = |tc: &Toolchain| sysroot_remap(tc, RUST_SRC, "/rustc/", "0123abcd");
        let rc = |tc: &Toolchain, hash: &str| sysroot_remap(tc, RUSTC_SRC, "/rustc-dev/", hash);
        let k = |tc: &Toolchain, head: &[String], tail: &[String]| {
            let mut x = plain.clone();
            for (i, h) in head.iter().enumerate() {
                x.argv.insert(i, h.clone());
            }
            x.argv.extend(tail.iter().cloned());
            prekey(tc, &x, &e, &[], false, &f.hc, &link()).unwrap()
        };
        let wrapped = |tc: &Toolchain| [rs(tc), rc(tc, "0123abcd")];
        // The wrapper's two remaps at their fixed positions: shared across machines.
        assert_eq!(k(&a, &wrapped(&a), &[]), k(&b, &wrapped(&b), &[]));
        // The hash is keyed, and present vs absent.
        assert_ne!(
            k(&a, &wrapped(&a), &[]),
            k(&a, &[rs(&a), rc(&a, "4567ef01")], &[])
        );
        assert_ne!(k(&a, &wrapped(&a), &[]), k(&a, &[rs(&a)], &[]));
        // Without rust-src, the rustc-src remap comes first.
        let (ca, cb) = (
            machine(&f.root, "ca", &[RUSTC_SRC]),
            machine(&f.root, "cb", &[RUSTC_SRC]),
        );
        assert_eq!(
            k(&ca, &[rc(&ca, "0123abcd")], &[]),
            k(&cb, &[rc(&cb, "0123abcd")], &[])
        );
        // Presence of rustc-src is keyed: a machine without it, same argv shape.
        let no_dev = machine(&f.root, "nodev", &[RUST_SRC]);
        assert_ne!(k(&a, &[rs(&a)], &[]), k(&no_dev, &[rs(&no_dev)], &[]));
        assert_ne!(k(&a, &wrapped(&a), &[]), k(&no_dev, &wrapped(&no_dev), &[]));
        // Anywhere else the same text is an ordinary argument, path included.
        let late = |tc: &Toolchain| ["-A".to_string(), rc(tc, "0123abcd")];
        assert_ne!(k(&a, &[rs(&a)], &late(&a)), k(&b, &[rs(&b)], &late(&b)));
        // Overlap in either direction keys the rustc-src dir path.
        let inner = |tc: &Toolchain| {
            [format!(
                "--remap-path-prefix={}/{RUSTC_SRC}/compiler=/c",
                s(&tc.sysroot)
            )]
        };
        assert_ne!(
            k(&a, &wrapped(&a), &inner(&b)),
            k(&b, &wrapped(&b), &inner(&b))
        );
        let outer = |tc: &Toolchain| {
            [format!(
                "--remap-path-prefix={}/lib/rustlib/rustc-src=/c",
                s(&tc.sysroot)
            )]
        };
        assert_ne!(
            k(&a, &wrapped(&a), &outer(&a)),
            k(&b, &wrapped(&b), &outer(&a))
        );
    }

    /// On the token stream itself (the overlap check also catches copies of
    /// the remap, so prekey alone can't show this): only the wrapper's fixed leading positions
    /// are sysroot-remap tokens; the same text anywhere else, or out of order, is an argument.
    #[cfg(unix)]
    #[test]
    fn sysroot_remap_tokens_only_at_fixed_positions() {
        let f = fx();
        let tc = machine(&f.root, "m", &[RUST_SRC, RUSTC_SRC]);
        let rs = sysroot_remap(&tc, RUST_SRC, "/rustc/", "0123abcd");
        let rc = sysroot_remap(&tc, RUSTC_SRC, "/rustc-dev/", "0123abcd");
        let v = |a: &[&String]| a.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let a = "-A".to_string();
        use ArgField::{Arg, SysrootRemap as Remap};
        let argv = v(&[&rs, &rc, &a, &rs, &rc]);
        assert_eq!(
            argv_fields(&argv, &tc.sysroot),
            vec![
                Remap("rust-src-remap", "0123abcd"),
                Remap("rustc-src-remap", "0123abcd"),
                Arg(&a),
                Arg(&rs),
                Arg(&rc),
            ]
        );
        // rustc-src first is its fixed position only without the rust-src remap.
        let argv = v(&[&rc, &rs]);
        assert_eq!(
            argv_fields(&argv, &tc.sysroot),
            vec![Remap("rustc-src-remap", "0123abcd"), Arg(&rs)]
        );
        // Not first: an argument.
        let argv = v(&[&a, &rs]);
        assert_eq!(argv_fields(&argv, &tc.sysroot), vec![Arg(&a), Arg(&rs)]);
        // Another sysroot's remap is an argument.
        let other = machine(&f.root, "o", &[RUST_SRC]);
        let argv = v(&[&rs]);
        assert_eq!(argv_fields(&argv, &other.sysroot), vec![Arg(&rs)]);
    }

    /// A `--sysroot` override's source dirs decide std spans the same way, so their
    /// presence is keyed too (its path already is).
    #[test]
    fn sysroot_flag_source_dirs_presence_keyed() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let sr = f.root.join("custom-sysroot");
        fs::create_dir_all(sr.join("lib/rustlib")).unwrap();
        let a = lib_args(&w, &t, &[format!("--sysroot={}", s(&sr))]);
        let before = f.key(&a, &e);
        fs::create_dir_all(sr.join(RUST_SRC)).unwrap();
        let with_src = f.key(&a, &e);
        assert_ne!(before, with_src, "rust-src presence");
        fs::create_dir_all(sr.join(RUSTC_SRC)).unwrap();
        assert_ne!(with_src, f.key(&a, &e), "rustc-src presence");
    }

    #[test]
    fn extern_content_change_changes_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        assert_eq!(k1, f.key(&a, &e));
        fs::write(dep_rlib(&t, "serde"), "rlib of serde, rebuilt").unwrap();
        assert_ne!(k1, f.key(&a, &e));
        // Missing extern file is an error, not a silently weaker key.
        fs::remove_file(dep_rlib(&t, "serde")).unwrap();
        assert!(prekey(&f.tc, &a, &e, &[], false, &f.hc, &link()).is_err());
    }

    #[test]
    fn input_content_change_changes_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        fs::write(w.join("src/lib.rs"), "pub fn f() -> u32 { 2 }\n").unwrap();
        assert_ne!(k1, f.key(&a, &e));
    }

    #[test]
    fn env_allowlist_ignores_unrelated_vars() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(&mut e, "CODEX_SESSION_ID", "one");
        let k1 = f.key(&a, &e);
        set(&mut e, "CODEX_SESSION_ID", "two");
        assert_eq!(k1, f.key(&a, &e));
        // Cargo-only settings: rustc's argv says what they change.
        set(&mut e, "RUSTFLAGS", "-Ctarget-cpu=native");
        set(
            &mut e,
            "CARGO_BUILD_RUSTC_WRAPPER",
            "/home/a/.cargo/bin/mmrc",
        );
        set(&mut e, "CARGO_PROFILE_DEV_OPT_LEVEL", "1");
        assert_eq!(k1, f.key(&a, &e));
        set(&mut e, "CARGO_TARGET_TMPDIR", "/tmp/x");
        assert_ne!(k1, f.key(&a, &e));
        // Configured extras count too.
        let mut e2 = env(&w, &t);
        set(&mut e2, "MY_EXTRA", "1");
        let x1 = prekey(&f.tc, &a, &e2, &["MY_EXTRA".into()], false, &f.hc, &link()).unwrap();
        set(&mut e2, "MY_EXTRA", "2");
        let x2 = prekey(&f.tc, &a, &e2, &["MY_EXTRA".into()], false, &f.hc, &link()).unwrap();
        assert_ne!(x1, x2);
    }

    #[test]
    fn cargo_makeflags_ignored() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(
            &mut e,
            "CARGO_MAKEFLAGS",
            "-j --jobserver-fds=3,4 --jobserver-auth=3,4",
        );
        let k1 = f.key(&a, &e);
        set(
            &mut e,
            "CARGO_MAKEFLAGS",
            "-j --jobserver-fds=7,8 --jobserver-auth=7,8",
        );
        assert_eq!(k1, f.key(&a, &e));
        // Nor does the wrapper's rewrite to the daemon's FIFO jobserver, in any of
        // the make-flag variables.
        set(
            &mut e,
            "CARGO_MAKEFLAGS",
            "-j --jobserver-auth=fifo:/x/jobserver.fifo",
        );
        set(
            &mut e,
            "MAKEFLAGS",
            "-j --jobserver-auth=fifo:/x/jobserver.fifo",
        );
        set(
            &mut e,
            "MFLAGS",
            "-j --jobserver-auth=fifo:/x/jobserver.fifo",
        );
        assert_eq!(k1, f.key(&a, &e));
        set(&mut e, "CARGO_BUILD_JOBS", "3");
        set(&mut e, "CARGO_HOME", "/elsewhere");
        set(&mut e, "RUSTC_WRAPPER", "/x/mmrc");
        assert_eq!(k1, f.key(&a, &e));
        // Other CARGO_* variables are part of the key.
        set(&mut e, "CARGO_PKG_VERSION", "0.2.0");
        assert_ne!(k1, f.key(&a, &e));
    }

    #[cfg(unix)]
    #[test]
    fn full_key_changes_when_included_file_changes() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let gen_file = out_dir(&t).join("gen.rs");
        write(&gen_file, "const X: u32 = 1;");
        write(&w.join("data.txt"), "hello");
        let pk = [1u8; 32];
        let td = &tr(&t);
        let manifest = DepInfo {
            files: vec![
                w.join("src/lib.rs"),
                w.join("data.txt"),
                PathBuf::from(format!(
                    "{TARGET_PLACEHOLDER}/debug/build/foo/80744c9b2e627876/out/gen.rs"
                )),
            ],
            env: vec![("FOO_MODE".into(), Some("a".into()))],
        };
        let mut e = env(&w, &t);
        set(&mut e, "FOO_MODE", "a");
        let k1 = full_key(&pk, &manifest, &e, &f.hc, td).unwrap();
        assert_eq!(k1, full_key(&pk, &manifest, &e, &f.hc, td).unwrap());
        // The placeholder form and the real path form are the same manifest.
        let mut real = manifest.clone();
        real.files[2] = gen_file.clone();
        assert_eq!(k1, full_key(&pk, &real, &e, &f.hc, td).unwrap());

        fs::write(w.join("data.txt"), "hello!").unwrap();
        let k2 = full_key(&pk, &manifest, &e, &f.hc, td).unwrap();
        assert_ne!(k1, k2);
        fs::write(&gen_file, "const X: u32 = 2;").unwrap();
        let k3 = full_key(&pk, &manifest, &e, &f.hc, td).unwrap();
        assert_ne!(k2, k3);
        // env-dep values come from the request environment.
        set(&mut e, "FOO_MODE", "b");
        let k4 = full_key(&pk, &manifest, &e, &f.hc, td).unwrap();
        assert_ne!(k3, k4);
        e.retain(|(n, _)| n != "FOO_MODE");
        assert_ne!(k4, full_key(&pk, &manifest, &e, &f.hc, td).unwrap());
        // A file that disappeared changes the key rather than failing.
        fs::remove_file(w.join("data.txt")).unwrap();
        assert_ne!(k4, full_key(&pk, &manifest, &e, &f.hc, td).unwrap());
        // A different pre-key gives a different full key.
        assert_ne!(
            full_key(&pk, &manifest, &e, &f.hc, td).unwrap(),
            full_key(&[2; 32], &manifest, &e, &f.hc, td).unwrap()
        );
    }

    #[test]
    fn full_key_shared_across_target_dirs() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        for t in [&ta, &tb] {
            write(&out_dir(t).join("gen.rs"), "const X: u32 = 1;");
        }
        let pk = [1u8; 32];
        let m = |t: &Path| DepInfo {
            files: vec![w.join("src/lib.rs"), out_dir(t).join("gen.rs")],
            env: vec![("OUT_DIR".into(), None)],
        };
        let ka = full_key(&pk, &m(&ta), &env(&w, &ta), &f.hc, &tr(&ta)).unwrap();
        let kb = full_key(&pk, &m(&tb), &env(&w, &tb), &f.hc, &tr(&tb)).unwrap();
        assert_eq!(ka, kb);
        // Relative manifest paths cannot be resolved without a cwd: refuse.
        let rel = DepInfo {
            files: vec![PathBuf::from("src/lib.rs")],
            env: vec![],
        };
        assert!(full_key(&pk, &rel, &[], &f.hc, &tr(&ta)).is_err());
        // `absolutize` resolves them against the compile's cwd. rustc's `.d` names real paths
        // only, so a relative one spelling a placeholder is a file under the cwd, not the
        // target dir's.
        let ph = PathBuf::from(format!("{TARGET_PLACEHOLDER}/x.rs"));
        let mut rel2 = rel.clone();
        rel2.files.push(ph.clone());
        let abs = absolutize(&rel2, &w);
        assert_eq!(abs.files, vec![w.join("src/lib.rs"), w.join(&ph)]);
        let k = full_key(&pk, &abs, &[], &f.hc, &tr(&ta)).unwrap();
        let direct = |x: PathBuf| DepInfo {
            files: vec![w.join("src/lib.rs"), x],
            env: vec![],
        };
        let key = |x: PathBuf| full_key(&pk, &direct(x), &[], &f.hc, &tr(&ta)).unwrap();
        assert_eq!(k, key(w.join(&ph)));
        assert_ne!(k, key(ta.join("x.rs")));
    }

    /// A dir-bound entry's outputs carry the target dir as the request spelled it,
    /// so its bound key does too: `t` and `.//t` (one dir) never share a bound entry.
    #[test]
    fn bound_key_differs_by_root_spelling() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let spelled = PathBuf::from(format!("{}/.//t", s(t.parent().unwrap())));
        let roots = |t: &Path| Roots::of(&lib_args(&w, t, &[]), &env(&w, t));
        let (plain, dotted) = (roots(&t), roots(&spelled));
        assert_eq!(plain.target, dotted.target, "one dir, normalized alike");
        let k = [5u8; 32];
        assert_eq!(bound_key(&k, &plain), bound_key(&k, &roots(&t)));
        assert_ne!(bound_key(&k, &plain), bound_key(&k, &dotted));
    }

    /// A hit replays each root as the request spelled it, whatever spelling the
    /// stored text had.
    #[test]
    fn denormalize_replays_the_request_spelling() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let spelled = PathBuf::from(format!("{}/.//t", s(&f.root)));
        let roots = |t: &Path| Roots::of(&lib_args(&w, t, &[]), &env(&w, t));
        let stored = roots(&t).normalize_bytes(format!("{}/gen {}/src", s(&t), s(&w)).as_bytes());
        assert_eq!(
            roots(&spelled).denormalize_bytes(&stored),
            format!("{}/gen {}/src", s(&spelled), s(&w)).into_bytes()
        );
        assert_eq!(roots(&spelled).target_as_spelled(), Some(spelled.as_path()));
        assert_eq!(roots(&t).target_as_spelled(), Some(t.as_path()));
    }

    #[test]
    fn bound_key_depends_on_target_dir() {
        let k = [5u8; 32];
        let a = bound_key(&k, &tr(Path::new("/t/a")));
        assert_eq!(a, bound_key(&k, &tr(Path::new("/t/a"))));
        assert_ne!(a, bound_key(&k, &tr(Path::new("/t/b"))));
        assert_ne!(a, k);
        assert_ne!(a, bound_key(&[6; 32], &tr(Path::new("/t/a"))));
    }

    #[test]
    fn literal_placeholder_in_argv_is_not_confused_with_target_dir() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        let a = lib_args(&w, &ta, &[format!("--cfg=x=\"{}/z\"", s(&ta))]);
        let b = lib_args(&w, &tb, &[format!("--cfg=x=\"{TARGET_PLACEHOLDER}/z\"")]);
        assert_ne!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
        // Same roots, one real target-dir argument vs one literal placeholder, with
        // another literal placeholder present in both.
        let e = env(&w, &ta);
        let lit = format!("--cfg=y=\"{TARGET_PLACEHOLDER}\"");
        let real = lib_args(&w, &ta, &[format!("-Cmetadata={}/m", s(&ta)), lit.clone()]);
        let fake = lib_args(
            &w,
            &ta,
            &[format!("-Cmetadata={TARGET_PLACEHOLDER}/m"), lit],
        );
        assert_ne!(f.key(&real, &e), f.key(&fake, &e));
        // Key env values the same way.
        let mut e = e;
        e.push(("CARGO_PKG_DESCRIPTION".into(), TARGET_PLACEHOLDER.into()));
        let mut e2 = e.clone();
        e2.push(("CARGO_PKG_NAME".into(), format!("{}/n", s(&ta))));
        let mut e3 = e.clone();
        e3.push(("CARGO_PKG_NAME".into(), format!("{TARGET_PLACEHOLDER}/n")));
        let plain = lib_args(&w, &ta, &[]);
        assert_ne!(f.key(&plain, &e2), f.key(&plain, &e3));
    }

    #[test]
    fn cross_target_std_listing_changes_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let tgt = ["--target".to_string(), "aarch64-apple-darwin".to_string()];
        let a = lib_args(&w, &t, &tgt);
        let e = env(&w, &t);
        let missing = f.key(&a, &e);
        let lib = f.tc.sysroot.join("lib/rustlib/aarch64-apple-darwin/lib");
        write(&lib.join("libstd-abc.rlib"), "std v1");
        let k1 = f.key(&a, &e);
        assert_ne!(missing, k1);
        write(&lib.join("libstd-abc.rlib"), "std v2 longer");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        // --target equal to the host is covered by the toolchain fingerprint only.
        let host = ["--target".to_string(), f.tc.host.clone()];
        let h = lib_args(&w, &t, &host);
        let hk = f.key(&h, &e);
        write(
            &f.tc
                .sysroot
                .join(format!("lib/rustlib/{}/lib/libstd.rlib", f.tc.host)),
            "host std",
        );
        assert_eq!(hk, f.key(&h, &e));
    }

    /// A std dir is keyed by every file's content, in subdirectories too: a
    /// same-size edit with the old mtime changes the prekey, and so does one in a subdir; a
    /// touch that changes nothing else does not.
    #[test]
    fn std_listing_keyed_by_content_recursively() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let tgt = ["--target".to_string(), "aarch64-apple-darwin".to_string()];
        let a = lib_args(&w, &t, &tgt);
        let e = env(&w, &t);
        let lib = f.tc.sysroot.join("lib/rustlib/aarch64-apple-darwin/lib");
        let std = lib.join("libstd-abc.rlib");
        let crt = lib.join("self-contained/crt1.o");
        write(&std, "std v1");
        write(&crt, "crt v1");
        let k1 = f.key(&a, &e);
        let mtime = |p: &Path| fs::metadata(p).unwrap().modified().unwrap();
        let rewrite = |p: &Path, text: &str| {
            let old = mtime(p);
            fs::write(p, text).unwrap();
            fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
            assert_eq!(mtime(p), old);
        };
        rewrite(&std, "std v2");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2, "same size, same mtime, other content");
        rewrite(&crt, "crt v2");
        let k3 = f.key(&a, &e);
        assert_ne!(k2, k3, "a file in a subdir");
        let later = mtime(&std) + std::time::Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&std)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_eq!(k3, f.key(&a, &e), "a touch alone");
    }

    /// A fake `bin/rustc` in `tc`'s sysroot answering `--print cfg --print target-cpus -C
    /// target-cpu=native` with the CPU `cpu` and its features (logging each run to
    /// `<sysroot>/runs`), or failing for `cpu` "fail".
    #[cfg(unix)]
    fn fake_native_rustc(tc: &Toolchain, cpu: &str, features: &[&str]) {
        use crate::sys::fs::PermissionsExt;
        let bin = tc.sysroot.join("bin/rustc");
        let cfg: String = features
            .iter()
            .map(|f| format!("echo 'target_feature=\"{f}\"'\n"))
            .collect();
        let body = if cpu == "fail" {
            "exit 1\n".to_string()
        } else {
            format!(
                "{cfg}echo 'Available CPUs for this target:'\n\
                 echo '    native - Select the CPU of the current host (currently {cpu}).'\n"
            )
        };
        write(
            &bin,
            &format!(
                "#!/bin/sh\necho \"$*\" >> {}\n{body}",
                tc.sysroot.join("runs").display()
            ),
        );
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Argv's `-C`, `-Z` and `--sysroot` values as rustc reads them, not by their text: a
    /// `-C` at the end of a short cluster counts (rustc 1.100.1 compiles `-gCtarget-cpu=native`
    /// for this CPU), and another flag's value that spells one does not.
    #[test]
    fn flag_values_read_as_rustc_reads_them() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(wants_native_cpu(&v(&["x.rs", "-gCtarget-cpu=native"])));
        assert!(wants_native_cpu(&v(&["x.rs", "-Ctarget_cpu=native"])));
        assert!(wants_native_cpu(&v(&["x.rs", "-Ztune-cpu=native"])));
        assert_eq!(
            link_arg_values(&v(&["x.rs", "-Clink_arg=/l/a_b.o"])),
            ["/l/a_b.o"]
        );
        let wasm = "--target=wasm32-unknown-unknown";
        assert!(argv_links_with_own_lld(&v(&["x.rs", wasm]), "h"));
        assert!(!argv_links_with_own_lld(
            &v(&["x.rs", wasm, "-Clinker_flavor=gcc"]),
            "h"
        ));
        assert!(!wants_native_cpu(&v(&[
            "x.rs",
            "-L",
            "-Ctarget-cpu=native"
        ])));
        assert_eq!(
            link_arg_values(&v(&[
                "x.rs",
                "-gClink-arg=/l/a.o",
                "-Z",
                "pre-link-arg=/l/b.o"
            ])),
            ["/l/a.o", "/l/b.o"]
        );
        assert!(link_arg_values(&v(&["x.rs", "--crate-name", "-Clink-arg=/x"])).is_empty());
        assert_eq!(
            sysroot_flags(&v(&["x.rs", "-L", "--sysroot=/s", "--sysroot", "/t"])),
            ["/t"]
        );
    }

    /// `-C target-cpu=native` (from RUSTFLAGS, argv or config, all argv to rustc,
    /// in any spelling) is keyed by the CPU rustc resolves it to and its features, asked of the
    /// toolchain's rustc once: two machines with one toolchain but different CPU models key
    /// apart, identical ones alike; without it the CPU is not keyed. A rustc that
    /// can't say leaves the unit unkeyable (it compiles uncached).
    #[cfg(unix)]
    #[test]
    fn native_cpu_keyed_by_resolved_features() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let machine = |name: &str, cpu: &str, features: &[&str]| {
            let tc = toolchain(&f.root.join(name));
            fake_native_rustc(&tc, cpu, features);
            tc
        };
        let m5 = machine("m5", "apple-m5", &["neon", "sme2"]);
        let m4 = machine("m4", "apple-m4", &["neon"]);
        let m5b = machine("m5b", "apple-m5", &["neon", "sme2"]);
        let key = |tc: &Toolchain, extra: &[&str]| {
            let extra: Vec<String> = extra.iter().map(|x| x.to_string()).collect();
            prekey(
                tc,
                &lib_args(&w, &t, &extra),
                &e,
                &[],
                false,
                &f.hc,
                &link(),
            )
        };
        assert_eq!(key(&m5, &[]).unwrap(), key(&m4, &[]).unwrap());
        for native in [
            &["-C", "target-cpu=native"][..],
            &["-Ctarget-cpu=native"],
            &["--codegen", "target-cpu=native"],
            &["--codegen=target-cpu=native"],
            &["-C", "opt-level=3", "-C", "target-cpu=native"],
        ] {
            assert_ne!(
                key(&m5, native).unwrap(),
                key(&m4, native).unwrap(),
                "{native:?}"
            );
            assert_eq!(
                key(&m5, native).unwrap(),
                key(&m5b, native).unwrap(),
                "{native:?}"
            );
        }
        let generic = &["-C", "target-cpu=apple-m4"][..];
        assert_eq!(key(&m5, generic).unwrap(), key(&m4, generic).unwrap());
        // Memoized per toolchain: one run of each fake rustc.
        let runs = fs::read_to_string(m5.sysroot.join("runs")).unwrap();
        assert_eq!(runs.lines().count(), 1, "{runs}");
        assert!(runs.contains("--print cfg"), "{runs}");
        assert!(runs.contains("-C target-cpu=native"), "{runs}");
        let broken = machine("broken", "fail", &[]);
        assert!(key(&broken, &["-Ctarget-cpu=native"]).is_err());
        assert!(key(&broken, &[]).is_ok());
    }

    /// A target spec whose `"cpu"` is `"native"` stands for this machine's CPU, like
    /// `-C target-cpu=native`: keyed by the CPU rustc resolves; another CPU in the spec isn't.
    #[cfg(unix)]
    #[test]
    fn spec_cpu_native_keyed_by_resolved_cpu() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let machine = |name: &str, cpu: &str| {
            let tc = toolchain(&f.root.join(name));
            fake_native_rustc(&tc, cpu, &["neon"]);
            tc
        };
        let (m5, m4) = (machine("m5", "apple-m5"), machine("m4", "apple-m4"));
        let key = |tc: &Toolchain, cpu: &str| {
            let spec = w.join(format!("board-{cpu}.json"));
            write(
                &spec,
                &format!("{{\"llvm-target\": \"aarch64\", \"cpu\": \"{cpu}\"}}"),
            );
            let extra = ["--target".to_string(), s(&spec)];
            prekey(
                tc,
                &lib_args(&w, &t, &extra),
                &e,
                &[],
                false,
                &f.hc,
                &link(),
            )
        };
        assert_ne!(key(&m5, "native").unwrap(), key(&m4, "native").unwrap());
        assert_eq!(key(&m5, "generic").unwrap(), key(&m4, "generic").unwrap());
    }

    /// An overlay's link is a needle (as given and canonicalized), so outputs that
    /// bake it in are bound; and a bound entry is keyed by the effective `CARGO_HOME`, so one
    /// bound in an overlay never replays outside it, in the same target dir.
    #[cfg(unix)]
    #[test]
    fn overlay_link_is_a_needle_and_binds_apart() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let real = f.root.join("home/.cargo");
        let overlay = f.root.join("state/cargo-home/1-2-0");
        let link = f.root.join("pools/ck/slot-0.cargo-home");
        fs::create_dir_all(&overlay).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        crate::sys::fs::symlink(&overlay, &link).unwrap();
        let roots = |home: &Path, overlaid: bool| {
            let mut e = env(&w, &t);
            set(&mut e, "CARGO_HOME", &s(home));
            if overlaid {
                set(&mut e, REAL_CARGO_HOME_VAR, &s(&real));
            }
            Roots::of(&lib_args(&w, &t, &[]), &e)
        };
        let (plain, overlaid) = (roots(&real, false), roots(&link, true));
        let needles = overlaid.needles();
        for want in [&link, &overlay.canonicalize().unwrap()] {
            assert!(
                needles.contains(&want.as_os_str().as_encoded_bytes().to_vec()),
                "{}",
                want.display()
            );
        }
        assert!(
            !plain.needles().contains(&s(&real).into_bytes()),
            "no alias, no needle"
        );
        // Without an overlay the link leads to the real home, which every registry crate names:
        // that is no needle.
        fs::create_dir_all(&real).unwrap();
        fs::remove_file(&link).unwrap();
        crate::sys::fs::symlink(&real, &link).unwrap();
        let back = roots(&link, true).needles();
        assert!(back.contains(&s(&link).into_bytes()));
        let home = real.canonicalize().unwrap();
        assert!(!back.contains(&home.as_os_str().as_encoded_bytes().to_vec()));
        let k = [7u8; 32];
        assert_ne!(bound_key(&k, &plain), bound_key(&k, &overlaid));
        assert_eq!(bound_key(&k, &overlaid), bound_key(&k, &roots(&link, true)));
    }

    #[test]
    fn native_static_lib_content_changes_prekey_for_rlib() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let native = dep_dir(&t, "foo-sys");
        write(&native.join("libfoo.a"), "archive v1");
        let extra = [
            "-L".to_string(),
            format!("native={}", s(&native)),
            "-l".to_string(),
            "static=foo".to_string(),
            "-l".to_string(),
            "unresolvedlib".to_string(),
        ];
        let a = lib_args(&w, &t, &extra);
        assert!(!a.links_executable());
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&native.join("libfoo.a"), "archive v2");
        assert_ne!(k1, f.key(&a, &e));
    }

    /// A static library a Windows toolchain wrote (`foo.lib`, MSVC's name) and an import
    /// library (`libbar.dll.a`, a mingw one) are keyed by content like `libfoo.a`.
    #[test]
    fn windows_named_native_libs_change_prekey_for_rlib() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let native = dep_dir(&t, "foo-sys");
        write(&native.join("foo.lib"), "msvc lib v1");
        write(&native.join("libbar.dll.a"), "import lib v1");
        let extra = [
            "-L".to_string(),
            format!("native={}", s(&native)),
            "-l".to_string(),
            "static=foo".to_string(),
            "-l".to_string(),
            "dylib=bar".to_string(),
        ];
        let a = lib_args(&w, &t, &extra);
        assert!(!a.links_executable());
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&native.join("foo.lib"), "msvc lib v2");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        write(&native.join("libbar.dll.a"), "import lib v2");
        assert_ne!(k2, f.key(&a, &e));
    }

    #[cfg(unix)]
    #[test]
    fn linker_identity_and_host_info_in_prekey_for_binaries() {
        use crate::sys::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let linker = f.root.join("bin/mycc");
        write(&linker, "#!/bin/sh\necho mycc 1.0\n");
        fs::set_permissions(&linker, fs::Permissions::from_mode(0o755)).unwrap();
        let extra = [
            "--crate-type".to_string(),
            "bin".to_string(),
            format!("-Clinker={}", s(&linker)),
        ];
        let a = lib_args(&w, &t, &extra);
        assert!(a.links_executable());
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        assert_eq!(k1, f.key(&a, &e));
        let other = LinkMemo::fixed(HostLinkInfo {
            sdk_version: "16.0".into(),
            os_build: "24A1".into(),
        });
        assert_ne!(
            k1,
            prekey(&f.tc, &a, &e, &[], false, &f.hc, &other).unwrap()
        );
        write(&linker, "#!/bin/sh\necho mycc 2.0\n");
        assert_ne!(k1, f.key(&a, &e));
    }

    #[test]
    fn clippy_config_in_prekey_for_clippy() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(&mut e, "CLIPPY_ARGS", "");
        let none = f.clippy_key(&a, &e);
        let plain = f.key(&a, &e);
        write(&f.root.join("clippy.toml"), "msrv = \"1.70\"");
        let k1 = f.clippy_key(&a, &e);
        assert_ne!(none, k1);
        write(&f.root.join("clippy.toml"), "msrv = \"1.80\"");
        let k2 = f.clippy_key(&a, &e);
        assert_ne!(k1, k2);
        // A nearer `.clippy.toml` wins.
        write(&w.join(".clippy.toml"), "msrv = \"1.60\"");
        assert_ne!(k2, f.clippy_key(&a, &e));
        // Plain rustc reads no clippy config.
        assert_eq!(plain, f.key(&a, &e));
        // Clippy's lint flags are its key's.
        set(&mut e, "CLIPPY_ARGS", "-D__CLIPPY_HACKERY__warnings");
        assert_ne!(f.clippy_key(&a, &e), k2);
    }

    /// Clippy reads `CLIPPY_DISABLE_DOCS_LINKS` (dropping each lint's "for further information
    /// visit" line) and its `.d` records no `# env-dep:` for it, so a clippy run's key has it;
    /// plain rustc never reads it.
    #[test]
    fn clippy_disable_docs_links_in_clippy_key_only() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(&mut e, "CLIPPY_ARGS", "");
        let (clippy, plain) = (f.clippy_key(&a, &e), f.key(&a, &e));
        set(&mut e, "CLIPPY_DISABLE_DOCS_LINKS", "1");
        assert_ne!(clippy, f.clippy_key(&a, &e));
        assert_eq!(plain, f.key(&a, &e));
        assert!(in_key_env("CLIPPY_DISABLE_DOCS_LINKS", &e));
    }

    /// The OS build is the platform's own answer, not a placeholder ([`tool_text`]
    /// never returns an empty string, so emptiness proves nothing).
    #[cfg(unix)]
    #[test]
    fn host_link_info_is_populated() {
        let (prog, arg) = if cfg!(target_os = "macos") {
            ("sw_vers", "-buildVersion")
        } else {
            ("uname", "-r")
        };
        let (direct, _) = command_output(prog, &[arg], &[]).unwrap();
        assert!(!direct.is_empty(), "{prog} {arg} printed nothing");
        let h = host_link_info(&[]);
        assert_eq!(h.os_build, direct);
        let m = LinkMemo::new().host_link_info(&[]);
        assert_eq!(m.os_build, direct);
    }

    /// Off macOS the memoized libc (`ldd --version`, keyed for every linking unit) is asked
    /// again once the libc is replaced (a package upgrade writes new files), not kept for
    /// the daemon's life; unchanged, it is not asked again.
    #[cfg(unix)]
    #[test]
    fn libc_upgrade_seen_by_host_memo() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (ldd, runs) = (d.path().join("ldd"), d.path().join("runs"));
        // A new file renamed over the old, as a package manager installs one.
        let install = |v: &str| {
            let new = d.path().join("ldd.new");
            let script = format!(
                "#!/bin/sh\necho x >> '{}'\necho 'ldd (fake libc) {v}'\n",
                s(&runs)
            );
            write(&new, &script);
            fs::set_permissions(&new, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&new, &ldd).unwrap();
        };
        let ran = || {
            fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
        };
        install("2.39");
        let env = [("PATH".to_string(), format!("{}:/usr/bin:/bin", s(d.path())))];
        let m = LinkMemo::new();
        assert_eq!(
            m.host_link_info_on(&env, false).sdk_version,
            "ldd (fake libc) 2.39"
        );
        assert_eq!(
            m.host_link_info_on(&env, false).sdk_version,
            "ldd (fake libc) 2.39"
        );
        assert_eq!(ran(), 1, "memoized while the libc is unchanged");
        install("2.40");
        assert_eq!(
            m.host_link_info_on(&env, false).sdk_version,
            "ldd (fake libc) 2.40"
        );
        assert_eq!(ran(), 2);
    }

    /// The SDK path is asked of `xcrun` once per `DEVELOPER_DIR`, `SDKROOT` and `xcrun` file:
    /// asked again when `SDKROOT` changes or `xcrun` is replaced, and when it could not run.
    #[cfg(unix)]
    #[test]
    fn sdk_path_memoized_on_its_inputs() {
        let d = tempfile::tempdir().unwrap();
        let xcrun = d.path().join("xcrun");
        write(&xcrun, "1");
        let m = LinkMemo::new();
        let asked = std::cell::Cell::new(0);
        let ask = || {
            asked.set(asked.get() + 1);
            Some(format!("/sdk/{}", asked.get()))
        };
        let mut env = vec![("PATH".to_string(), "/nowhere".to_string())];
        let path = |env: &[(String, String)], ask: &dyn Fn() -> Option<String>| {
            m.sdk_path(&xcrun, env, &link_env(env), ask)
        };
        assert_eq!(path(&env, &ask).as_deref(), Some("/sdk/1"));
        assert_eq!(path(&env, &ask).as_deref(), Some("/sdk/1"));
        assert_eq!(asked.get(), 1);
        set(&mut env, "SDKROOT", "/other.sdk");
        assert_eq!(path(&env, &ask).as_deref(), Some("/sdk/2"));
        std::fs::remove_file(&xcrun).unwrap();
        write(&xcrun, "22");
        assert_eq!(path(&env, &ask).as_deref(), Some("/sdk/3"));
        assert_eq!(path(&env, &|| None), Some("/sdk/3".to_string()));
        set(&mut env, "DEVELOPER_DIR", "/dev");
        assert_eq!(path(&env, &|| None), None);
        assert_eq!(path(&env, &ask).as_deref(), Some("/sdk/4"));
    }

    #[cfg(unix)]
    #[test]
    fn libc_found_in_maps() {
        let maps = "\
5581a000-5581b000 r--p 00000000 08:01 1 /usr/bin/mmrc
7f00a000-7f00b000 r--p 00000000 08:01 2 /usr/lib/x86_64-linux-gnu/libm.so.6
7f00c000-7f00d000 r--p 00000000 08:01 3 /usr/lib/x86_64-linux-gnu/libc.so.6 (deleted)
7f00e000-7f00f000 r--p 00000000 08:01 4 /usr/lib/x86_64-linux-gnu/libc.so.6
7ffd0000-7ffd1000 rw-p 00000000 00:00 0 [stack]
";
        assert_eq!(
            libc_in_maps(maps),
            Some(PathBuf::from("/usr/lib/x86_64-linux-gnu/libc.so.6"))
        );
        let old = "7f00c000-7f00d000 r-xp 00000000 08:01 3 /lib/x86_64-linux-gnu/libc-2.31.so\n";
        assert_eq!(
            libc_in_maps(old),
            Some(PathBuf::from("/lib/x86_64-linux-gnu/libc-2.31.so"))
        );
        let musl = "7f00c000-7f00d000 r-xp 00000000 08:01 3 /lib/ld-musl-x86_64.so.1\n";
        assert_eq!(
            libc_in_maps(musl),
            Some(PathBuf::from("/lib/ld-musl-x86_64.so.1"))
        );
        assert_eq!(
            libc_in_maps("5581a000-5581b000 r--p 0 08:01 1 /usr/bin/rf\n"),
            None
        );
        assert_eq!(libc_in_maps(""), None);
    }

    /// The SDK version follows the request's `DEVELOPER_DIR` (a fake `xcrun` on the
    /// request's PATH answers per dir), memoized per dir.
    #[cfg(target_os = "macos")]
    #[test]
    fn link_info_per_developer_dir() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let bin = td.path().join("bin");
        write(
            &bin.join("xcrun"),
            "#!/bin/sh\necho run >> \"$DEVELOPER_DIR/runs\"\ncase \"$1\" in\n\
             --show-sdk-path) echo \"$DEVELOPER_DIR/SDK\";;\n\
             --show-sdk-version) cat \"$DEVELOPER_DIR/version\";;\nesac\n",
        );
        fs::set_permissions(bin.join("xcrun"), fs::Permissions::from_mode(0o755)).unwrap();
        let dev = |name: &str, version: &str| {
            let d = td.path().join(name);
            fs::create_dir_all(d.join("SDK")).unwrap();
            write(&d.join("version"), version);
            vec![
                ("PATH".to_string(), format!("{}:/usr/bin:/bin", s(&bin))),
                ("DEVELOPER_DIR".to_string(), s(&d)),
            ]
        };
        let (a, b) = (dev("a", "15.0"), dev("b", "26.1"));
        let memo = LinkMemo::new();
        let ha = memo.host_link_info(&a);
        assert_eq!(ha.sdk_version, "15.0");
        assert_eq!(memo.host_link_info(&b).sdk_version, "26.1");
        assert!(Arc::ptr_eq(&ha, &memo.host_link_info(&a)), "not memoized");
        // An SDK update (its dir's mtime) is a new key.
        write(&td.path().join("a/version"), "15.1");
        let sdk = td.path().join("a/SDK");
        let later =
            fs::metadata(&sdk).unwrap().modified().unwrap() + std::time::Duration::from_secs(5);
        fs::File::open(&sdk).unwrap().set_modified(later).unwrap();
        assert_eq!(memo.host_link_info(&a).sdk_version, "15.1");
    }

    /// Linker versions live in a bounded memo, not a process-global map.
    #[test]
    fn linker_memo_bounded() {
        let td = tempfile::tempdir().unwrap();
        let memo = LinkMemo::new();
        for i in 0..100 {
            // Not executable: the version is the spawn error, memoized all the same.
            let l = td.path().join(format!("ld{i}"));
            write(&l, "not a linker");
            assert!(memo.linker_version(&l, &[]).is_some());
        }
        assert_eq!(memo.linkers.lock().unwrap().map.len(), LINK_MEMO_CAP);
        assert_eq!(LINK_MEMO_CAP, 64);
        assert_eq!(memo.linker_version(&td.path().join("missing"), &[]), None);
    }

    /// On macOS the linker is the `/usr/bin/cc` shim, whose file a Command Line Tools or
    /// Xcode update leaves alone; the version is asked again once the developer dir's tools
    /// change.
    #[cfg(target_os = "macos")]
    #[test]
    fn linker_version_follows_the_developer_dir() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let dev = td.path().join("dev");
        let clang = dev.join("usr/bin/clang");
        fs::create_dir_all(clang.parent().unwrap()).unwrap();
        write(&clang, "clang 1");
        // A shim: what it says comes from the developer dir's clang.
        let shim = td.path().join("cc");
        write(&shim, "#!/bin/sh\ncat \"$DEVELOPER_DIR/usr/bin/clang\"\n");
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let env = [
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            ("DEVELOPER_DIR".to_string(), dev.display().to_string()),
        ];
        let memo = LinkMemo::new();
        assert!(
            memo.linker_version(&shim, &env)
                .unwrap()
                .contains("clang 1")
        );
        // An update installs a new clang; the shim stays as it was.
        let new = dev.join("usr/bin/clang.new");
        write(&new, "clang 2");
        fs::rename(&new, &clang).unwrap();
        assert!(
            memo.linker_version(&shim, &env)
                .unwrap()
                .contains("clang 2")
        );
    }

    /// Host tools run with the given extra environment (a peer's `DEVELOPER_DIR`, say).
    #[cfg(unix)]
    #[test]
    fn command_output_passes_extra_env() {
        let env = [("RF_PROBE".to_string(), "from-env".to_string())];
        let (out, _) = command_output("sh", &["-c", "echo \"$RF_PROBE\""], &env).unwrap();
        assert_eq!(out, "from-env");
        let (out, _) = command_output("sh", &["-c", "echo \"x$RF_PROBE\""], &[]).unwrap();
        assert_eq!(out, "x");
    }

    /// Extra args making `lib_args` a linked binary, with a fake linker (no `cc --version`).
    #[cfg(unix)]
    fn bin_extra(root: &Path) -> Vec<String> {
        use crate::sys::fs::PermissionsExt;
        let linker = root.join("bin/mycc");
        if !linker.exists() {
            write(&linker, "#!/bin/sh\necho mycc 1.0\n");
            fs::set_permissions(&linker, fs::Permissions::from_mode(0o755)).unwrap();
        }
        vec![
            "--crate-type".to_string(),
            "bin".to_string(),
            format!("-Clinker={}", s(&linker)),
        ]
    }

    /// The toolchain's linker pieces ([`Toolchain::link_tools`]) key a compile that links, and
    /// no other.
    #[cfg(unix)]
    #[test]
    fn link_tools_keyed_by_linking_units_only() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let other = Toolchain {
            link_tools: [9; 32],
            ..f.tc.clone()
        };
        let key = |tc: &Toolchain, extra: &[String]| {
            prekey(
                tc,
                &lib_args(&w, &t, extra),
                &env(&w, &t),
                &[],
                false,
                &f.hc,
                &link(),
            )
            .unwrap()
        };
        assert_eq!(key(&f.tc, &[]), key(&other, &[]), "an rlib");
        let bin = bin_extra(&f.root);
        assert_ne!(key(&f.tc, &bin), key(&other, &bin), "a binary");
        let mac = |tc: &Toolchain| Toolchain {
            host: "aarch64-apple-darwin".into(),
            ..tc.clone()
        };
        let bin = ["--crate-type".to_string(), "bin".to_string()];
        let strip = [&bin[..], &["-Cstrip=debuginfo".to_string()]].concat();
        assert_eq!(key(&mac(&f.tc), &bin), key(&mac(&other), &bin), "Apple");
        assert_ne!(
            key(&mac(&f.tc), &strip),
            key(&mac(&other), &strip),
            "Apple, stripped"
        );
    }

    /// A link runs the toolchain's own pieces unless it is an Apple one that strips nothing
    /// and chooses no linker; such a unit's key leaves them out.
    #[test]
    fn apple_links_that_strip_nothing_run_no_link_tools() {
        let mac = "aarch64-apple-darwin";
        let runs = |argv: &[&str], host: &str| {
            let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
            runs_link_tools(&argv, host)
        };
        for argv in [
            &["--crate-type", "bin"][..],
            &["-Cstrip=none"],
            &["-C", "link-arg=-Wl,-dead_strip", "-C", "link-dead-code"],
            &["--target", "aarch64-apple-ios"],
        ] {
            assert!(!runs(argv, mac), "{argv:?}");
        }
        for argv in [
            &["-Cstrip=debuginfo"][..],
            &["-C", "strip=symbols"],
            &["--codegen=strip=debuginfo", "-Cstrip=none"],
            &["-Zstrip=symbols"],
            &["-Clinker=/x/cc"],
            &["-C", "linker_flavor=ld64.lld"],
            &["-Clink-self-contained=yes"],
            &["-C", "link-arg=-fuse-ld=lld"],
            &["--target", "x86_64-unknown-linux-gnu"],
            &["--target", "x/y-apple-z.json"],
        ] {
            assert!(runs(argv, mac), "{argv:?}");
        }
        assert!(runs(&[], "x86_64-unknown-linux-gnu"));
        assert!(!runs(&["--target", mac], "x86_64-unknown-linux-gnu"));
    }

    /// Link-only options (`-C link-arg(s)`, `-C linker`, `-C linker-flavor`, `-C
    /// link-self-contained`, `-Z pre-link-arg(s)`), in every spelling, leave an rlib's key as it
    /// is and change a linking unit's; any other option changes both.
    #[cfg(unix)]
    #[test]
    fn link_only_flags_key_linking_units_only() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let key = |extra: &[&str]| {
            let extra: Vec<String> = extra.iter().map(|s| s.to_string()).collect();
            prekey(
                &f.tc,
                &lib_args(&w, &t, &extra),
                &env(&w, &t),
                &[],
                false,
                &f.hc,
                &link(),
            )
            .unwrap()
        };
        let plain = key(&[]);
        for flags in [
            &["-C", "link-arg=-fuse-ld=mold"][..],
            &["-Clink-arg=-fuse-ld=mold"],
            &["--codegen", "link-args=-Wl,-z,now -s"],
            &["--codegen=linker=/usr/bin/clang"],
            &["-C", "linker-flavor=gcc", "-C", "link_self_contained=no"],
            &["-Z", "pre-link-arg=-v", "-Zpre-link-args=-a -b"],
        ] {
            assert_eq!(key(flags), plain, "{flags:?} changed an rlib's key");
        }
        assert_ne!(key(&["-C", "opt-level=1"]), plain);
        assert_ne!(key(&["-C", "link-dead-code"]), plain);
        // A link-only option clustered after another flag is keyed as written.
        assert_ne!(key(&["-gClink-arg=-v"]), key(&["-g"]));

        let bin = bin_extra(&f.root);
        let bin_key = |extra: &[&str]| {
            let mut all = bin.clone();
            all.extend(extra.iter().map(|s| s.to_string()));
            prekey(
                &f.tc,
                &lib_args(&w, &t, &all),
                &env(&w, &t),
                &[],
                false,
                &f.hc,
                &link(),
            )
            .unwrap()
        };
        assert_ne!(
            bin_key(&["-C", "link-arg=-Wl,-v"]),
            bin_key(&[]),
            "a binary's link args"
        );
    }

    /// The terminal's width, which cargo passes to every rustc when it has one, changes only how
    /// diagnostics wrap: builds in a terminal, a pipe and a window of another width share.
    #[cfg(unix)]
    #[test]
    fn diagnostic_width_is_not_keyed() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        for base in [vec![], bin_extra(&f.root)] {
            let key = |width: &[&str]| {
                let mut extra = base.clone();
                extra.extend(width.iter().map(|s| s.to_string()));
                f.key(&lib_args(&w, &t, &extra), &env(&w, &t))
            };
            assert_eq!(key(&["--diagnostic-width=80"]), key(&[]));
            assert_eq!(key(&["--diagnostic-width", "200"]), key(&[]));
            assert_ne!(key(&["--cfg", "--diagnostic-width=80"]), key(&[]));
        }
    }

    #[test]
    fn link_only_positions_cover_each_spelling() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let argv = v(&[
            "--crate-name",
            "a",
            "-C",
            "link-arg=x",
            "-Copt-level=1",
            "-Clinker=cc",
            "--codegen",
            "linker-flavor=gcc",
            "-Z",
            "pre-link-args=a b",
            "src/lib.rs",
            "--",
            "-C",
            "linker=y",
        ]);
        assert_eq!(
            crate::args::link_only_positions(&argv),
            vec![2, 3, 5, 6, 7, 8, 9]
        );
    }

    #[test]
    fn normalize_handles_target_dir_after_equals_in_remap() {
        let r = tr(Path::new("/t/target"));
        assert_eq!(
            r.normalize("--remap-path-prefix=/t/target=/mmrc-target"),
            "--remap-path-prefix=@MMRC_TARGET@=/mmrc-target"
        );
        assert_eq!(
            r.normalize("/t/target=/mmrc-target"),
            "@MMRC_TARGET@=/mmrc-target"
        );
        assert_eq!(
            r.normalize("--remap-path-prefix=/t/target2=/x"),
            "--remap-path-prefix=/t/target2=/x"
        );
    }

    #[test]
    fn remap_path_prefix_flag_keeps_sharing_across_target_dirs() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        // The wrapper's prefix.
        let ours = |t: &Path| [rm(&w, "/mmrc-src"), rm(t, "/mmrc-target")];
        let a = prefixed(lib_args(&w, &ta, &[]), &ours(&ta));
        let b = prefixed(lib_args(&w, &tb, &[]), &ours(&tb));
        assert_eq!(f.key(&a, &env(&w, &ta)), f.key(&b, &env(&w, &tb)));
    }

    #[test]
    fn sysroot_flag_contents_change_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let sys = f.root.join("mysys");
        let host_lib = sys.join(format!("lib/rustlib/{}/lib/libstd-x.rlib", f.tc.host));
        write(&host_lib, "std v1");
        let e = env(&w, &t);
        for extra in [
            vec!["--sysroot".to_string(), s(&sys)],
            vec![format!("--sysroot={}", s(&sys))],
        ] {
            let a = lib_args(&w, &t, &extra);
            write(&host_lib, "std v1");
            let k1 = f.key(&a, &e);
            write(&host_lib, "std v2, rebuilt");
            assert_ne!(k1, f.key(&a, &e), "{extra:?}");
        }
        // With --target, the target's lib dir under that sysroot is listed.
        let mut extra = vec![format!("--sysroot={}", s(&sys))];
        extra.extend(["--target".to_string(), "thumbv7em-none-eabihf".to_string()]);
        let a = lib_args(&w, &t, &extra);
        let k1 = f.key(&a, &e);
        write(
            &sys.join("lib/rustlib/thumbv7em-none-eabihf/lib/libcore-y.rlib"),
            "core",
        );
        assert_ne!(k1, f.key(&a, &e));
    }

    #[cfg(unix)]
    #[test]
    fn link_search_dir_files_change_prekey_for_binaries() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let ta = target_new(&f.root, "ta");
        let tb = target_new(&f.root, "tb");
        let extra = |t: &Path| {
            let mut v = bin_extra(&f.root);
            v.push("-L".into());
            v.push(format!("native={}", s(&dep_dir(t, "cortex-m-rt"))));
            v.push("-C".into());
            v.push("link-arg=-Tlink.x".into());
            v
        };
        for t in [&ta, &tb] {
            write(
                &dep_dir(t, "cortex-m-rt").join("link.x"),
                "INCLUDE memory.x",
            );
            write(
                &dep_dir(t, "cortex-m-rt").join("memory.x"),
                "FLASH : ORIGIN = 0",
            );
        }
        let a = lib_args(&w, &ta, &extra(&ta));
        let b = lib_args(&w, &tb, &extra(&tb));
        assert!(a.links_executable());
        let ka = f.key(&a, &env(&w, &ta));
        // Same contents in another target dir: still shared.
        assert_eq!(ka, f.key(&b, &env(&w, &tb)));
        // Editing a linker script that is no `-l` library changes the key.
        write(
            &dep_dir(&ta, "cortex-m-rt").join("memory.x"),
            "FLASH : ORIGIN = 8",
        );
        assert_ne!(ka, f.key(&a, &env(&w, &ta)));
    }

    #[cfg(unix)]
    #[test]
    fn link_arg_file_operands_change_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let lib = f.root.join("ext/libfoo.a");
        let map = f.root.join("ext/v.map");
        let obj = w.join("extra.o");
        write(&lib, "archive v1");
        write(&map, "{ global: *; };");
        write(&obj, "obj v1");
        let mut extra = bin_extra(&f.root);
        extra.push(format!("-Clink-arg={}", s(&lib)));
        extra.push("-C".into());
        extra.push(format!(
            "link-args=-Wl,--version-script={} extra.o -lm",
            s(&map)
        ));
        let a = lib_args(&w, &t, &extra);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&lib, "archive v2");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        write(&map, "{ global: f; local: *; };");
        let k3 = f.key(&a, &e);
        assert_ne!(k2, k3);
        write(&obj, "obj v2");
        assert_ne!(k3, f.key(&a, &e));
    }

    /// A `link-arg` is one linker argument, spaces and commas included: the file it names is
    /// keyed. `link-args` splits at whitespace, and a `-Wl,` list at commas.
    #[cfg(unix)]
    #[test]
    fn link_arg_paths_with_spaces_and_commas_change_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let script = f.root.join("ext dir/layout.ld");
        let obj = f.root.join("ext,dir/extra.o");
        let listed = f.root.join("ext/listed.ld");
        write(&script, "SECTIONS {}");
        write(&obj, "obj v1");
        write(&listed, "v1");
        let mut extra = bin_extra(&f.root);
        extra.push(format!("-Clink-arg=-T{}", s(&script)));
        extra.push(format!("-Clink-arg={}", s(&obj)));
        extra.push(format!("-Clink-args=-x -Wl,-T,{}", s(&listed)));
        let a = lib_args(&w, &t, &extra);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&script, "SECTIONS { .text : {} }");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        write(&obj, "obj v2");
        let k3 = f.key(&a, &e);
        assert_ne!(k2, k3);
        write(&listed, "v2");
        assert_ne!(k3, f.key(&a, &e));

        // A response file, whose contents are arguments.
        let rsp = f.root.join("ext/args.rsp");
        for arg in [format!("@{}", s(&rsp)), format!("-Wl,@{}", s(&rsp))] {
            write(&rsp, "-v");
            let mut extra = bin_extra(&f.root);
            extra.push(format!("-Clink-arg={arg}"));
            let a = lib_args(&w, &t, &extra);
            let k1 = f.key(&a, &e);
            write(&rsp, "-v -s");
            assert_ne!(k1, f.key(&a, &e), "{arg}");
        }
    }

    /// A library a link arg asks for (`-lfoo`, `-l foo`, `-l:file`, `-lqux` as `qux.lib`) is
    /// keyed by the contents of its candidates in the search dirs, outside the target dir and
    /// checkout too; one that is nowhere is no error.
    #[cfg(unix)]
    #[test]
    fn link_arg_libraries_change_prekey() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let dir = f.root.join("ext/lib");
        let other = f.root.join("ext/other");
        let foo = dir.join("libfoo.a");
        let bar = other.join("libbar.so");
        let baz = dir.join("baz.o");
        let qux = other.join("qux.lib");
        write(&foo, "foo v1");
        write(&bar, "bar v1");
        write(&baz, "baz v1");
        write(&qux, "qux v1");
        let mut extra = bin_extra(&f.root);
        extra.push("-L".into());
        extra.push(format!("native={}", s(&dir)));
        extra.push("-Clink-arg=-lfoo".into());
        extra.push(format!(
            "-Clink-args=-L{} -l bar -lsystemonly -lqux",
            s(&other)
        ));
        extra.push("-Clink-arg=-Wl,-l:baz.o".into());
        let a = lib_args(&w, &t, &extra);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&foo, "foo v2");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        write(&bar, "bar v2");
        let k3 = f.key(&a, &e);
        assert_ne!(k2, k3);
        write(&baz, "baz v2");
        let k4 = f.key(&a, &e);
        assert_ne!(k3, k4);
        write(&qux, "qux v2");
        assert_ne!(k4, f.key(&a, &e));
    }

    /// A library that a `-l` flag or link arg names and only the compiler driver's own dirs hold
    /// is keyed by its contents, wherever those dirs are, and such a unit links here only; one
    /// that nothing names, or that a `-L` dir serves, is not looked for there.
    #[cfg(unix)]
    #[test]
    fn libraries_in_the_drivers_own_dirs_change_prekey() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let memo = link();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let drv = f.root.join("bin/drv");
        let asked = f.root.join("asked");
        write(
            &drv,
            "#!/bin/sh\ncase \"$*\" in\n*-print-search-dirs) echo >>\"$ASKED\"\n\
             echo install: /x\necho \"libraries: =/nowhere:$COMPILER_PATH\" ;;\n\
             *) echo drv 1.0 ;;\nesac\n",
        );
        fs::set_permissions(&drv, fs::Permissions::from_mode(0o755)).unwrap();
        let (own, twin) = (f.root.join("own"), f.root.join("twin"));
        for d in [&own, &twin] {
            write(&d.join("libmmrcfoo.a"), "foo v1");
            write(&d.join("libmmrcbar.so"), "bar v1");
        }
        let unit = |extra: &[&str]| {
            let mut v = vec!["--crate-type".into(), "bin".into()];
            v.push(format!("-Clinker={}", s(&drv)));
            v.extend(extra.iter().map(|x| x.to_string()));
            lib_args(&w, &t, &v)
        };
        // `COMPILER_PATH` keys by its text: the dirs' place is told from it alone.
        let e = |dir: &Path| {
            let mut e = env(&w, &t);
            set(&mut e, "COMPILER_PATH", &s(dir));
            set(&mut e, "ASKED", &s(&asked));
            e
        };
        let here = |a: &RustcArgs| links_default_libs(a, &e(&own), &f.tc, &memo);
        let key = |a: &RustcArgs| prekey(&f.tc, a, &e(&own), &[], false, &f.hc, &memo).unwrap();
        for (extra, lib) in [
            (&["-l", "static=mmrcfoo"][..], "libmmrcfoo.a"),
            (&["-l", "mmrcbar"], "libmmrcbar.so"),
            (&["-Clink-arg=-Wl,-lmmrcfoo"], "libmmrcfoo.a"),
        ] {
            let a = unit(extra);
            assert!(here(&a), "{extra:?}");
            let k1 = key(&a);
            assert_eq!(k1, key(&a));
            write(&own.join(lib), &format!("after {extra:?}"));
            assert_ne!(k1, key(&a), "{extra:?}");
        }
        let times = fs::read_to_string(&asked).unwrap().lines().count();
        assert_eq!(times, 1, "asked once for all units");

        let files = |dir: &Path| {
            let a = unit(&["-l", "mmrcfoo"]);
            default_libs(&drv, &a, "x86_64-unknown-linux-gnu", &[], &e(dir), &memo)
        };
        assert_eq!(files(&own).len(), 1);
        assert_eq!(files(&own)[0].0, files(&twin)[0].0);

        // Named by nothing, or served by a `-L` dir.
        let plain = unit(&[]);
        let served = format!("native={}", s(&twin));
        let served = unit(&["-l", "mmrcbar", "-L", &served]);
        for a in [&plain, &served] {
            assert!(!here(a));
            let k = key(a);
            write(&own.join("libmmrcbar.so"), &format!("bar {k:?}"));
            assert_eq!(k, key(a));
        }
        // Its shared library serves no `static` one.
        fs::remove_file(twin.join("libmmrcfoo.a")).unwrap();
        write(&twin.join("libmmrcfoo.so"), "shared");
        let native = format!("native={}", s(&twin));
        assert!(here(&unit(&["-l", "static=mmrcfoo", "-L", &native])));
    }

    /// The `/usr/local/lib` twins of a driver's `/usr/lib` dirs, which GNU `ld` adds, are looked
    /// in too, and the driver is asked with the args that change its dirs.
    #[cfg(unix)]
    #[test]
    fn a_drivers_dirs_asked_for_as_it_links() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let memo = link();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let drv = f.root.join("bin/drv");
        write(
            &drv,
            "#!/bin/sh\nd=/usr/lib/gcc/t/13/../../../t\n[ \"$1\" = -m32 ] && d=/usr/lib32\n\
             echo \"libraries: =$d:/lib:/opt/$*\"\n",
        );
        fs::set_permissions(&drv, fs::Permissions::from_mode(0o755)).unwrap();
        let a = lib_args(&w, &t, &["-Clink-args=-O1 --sysroot=/s -lfoo".into()]);
        let e = env(&w, &t);
        let dirs = |target: &str| -> Vec<String> {
            (default_lib_dirs(&drv, &a, target, &[], &e, &memo).iter())
                .map(|d| s(d))
                .collect()
        };
        assert_eq!(
            dirs("x86_64-unknown-linux-gnu"),
            [
                "/usr/lib/gcc/t/13/../../../t",
                "/usr/local/lib/t",
                "/lib",
                "/opt/--sysroot=/s -print-search-dirs"
            ]
        );
        assert_eq!(
            dirs("i686-unknown-linux-gnu"),
            [
                "/usr/lib32",
                "/usr/local/lib32",
                "/lib",
                "/opt/-m32 --sysroot=/s -print-search-dirs"
            ]
        );
        assert!(dirs("aarch64-apple-darwin").contains(&"/usr/local/lib".to_string()));
    }

    #[test]
    fn link_arg_pieces_read_as_rustc_passes_them() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            link_arg_pieces(&v(&[
                "x.rs",
                "-Clink-arg=-T/a b/c.ld",
                "-Clink-args=-x  -Wl,-L,/d",
                "-Zpre-link-arg=/e,f.o",
            ])),
            [
                "-T/a b/c.ld",
                "-x",
                "-Wl,-L,/d",
                "-Wl",
                "-L",
                "/d",
                "/e,f.o",
                "/e",
                "f.o"
            ]
        );
    }

    /// Rustc reads every Apple OS's deployment target (it sets the objects' minimum
    /// OS) and records none of them as `# env-dep:`.
    #[test]
    fn apple_deployment_targets_in_key() {
        for name in [
            "MACOSX_DEPLOYMENT_TARGET",
            "IPHONEOS_DEPLOYMENT_TARGET",
            "TVOS_DEPLOYMENT_TARGET",
            "WATCHOS_DEPLOYMENT_TARGET",
            "XROS_DEPLOYMENT_TARGET",
        ] {
            assert!(env_in_key(name, &[], false), "{name} is not in the key");
        }
    }

    /// Cargo-clippy sets `CLIPPY_ARGS` and `RUSTC_WORKSPACE_WRAPPER` for every rustc it spawns,
    /// but clippy-driver runs only workspace members. A dependency compiled by plain rustc under
    /// `cargo clippy` keys as under `cargo check`: its clippy variables and `CARGO` (a
    /// home-specific path) are not part of its key, nor clippy's config.
    #[test]
    fn plain_rustc_under_cargo_clippy_keys_as_under_check() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut check = env(&w, &t);
        check.retain(|(n, _)| n != "CARGO_PRIMARY_PACKAGE");
        set(&mut check, "CARGO", "/home/alice/.cargo/bin/cargo");
        let mut clippy = check.clone();
        set(&mut clippy, "CLIPPY_ARGS", "-D__CLIPPY_HACKERY__warnings");
        set(&mut clippy, "CLIPPY_CONF_DIR", s(&w).as_str());
        set(&mut clippy, "RUSTC_WORKSPACE_WRAPPER", "/x/clippy-driver");
        set(&mut clippy, "CARGO", "/home/bob/.cargo/bin/cargo");
        write(&f.root.join("clippy.toml"), "msrv = \"1.70\"");
        assert_eq!(f.key(&a, &check), f.key(&a, &clippy));
    }

    #[test]
    fn primary_package_ignored_for_rustc_kept_for_clippy() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(&mut e, "CARGO", "/a/cargo");
        let k1 = f.key(&a, &e);
        e.retain(|(n, _)| n != "CARGO_PRIMARY_PACKAGE");
        set(&mut e, "CARGO", "/b/cargo");
        assert_eq!(k1, f.key(&a, &e));
        assert!(
            key_env(&env(&w, &t), &[], &Roots::default())
                .iter()
                .all(|(k, _)| k != "CARGO_PRIMARY_PACKAGE")
        );
        // Clippy: both are part of the key.
        let mut c = env(&w, &t);
        set(&mut c, "CLIPPY_ARGS", "");
        set(&mut c, "CARGO", "/a/cargo");
        let c1 = f.clippy_key(&a, &c);
        set(&mut c, "CARGO", "/b/cargo");
        let c2 = f.clippy_key(&a, &c);
        assert_ne!(c1, c2);
        c.retain(|(n, _)| n != "CARGO_PRIMARY_PACKAGE");
        assert_ne!(c2, f.clippy_key(&a, &c));
    }

    #[cfg(unix)]
    #[test]
    fn library_path_and_rust_target_path_in_key() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(&mut e, "LIBRARY_PATH", "/opt/a/lib");
        let k1 = f.key(&a, &e);
        set(&mut e, "LIBRARY_PATH", "/opt/b/lib");
        assert_ne!(k1, f.key(&a, &e));

        let specs = f.root.join("specs");
        write(&specs.join("mytarget.json"), "{\"arch\": \"arm\"}");
        let tgt = ["--target".to_string(), "mytarget".to_string()];
        let b = lib_args(&w, &t, &tgt);
        let mut e = env(&w, &t);
        set(
            &mut e,
            "RUST_TARGET_PATH",
            &format!("/nonexistent:{}", s(&specs)),
        );
        let k1 = f.key(&b, &e);
        write(&specs.join("mytarget.json"), "{\"arch\": \"armv7\"}");
        assert_ne!(k1, f.key(&b, &e));
    }

    /// Without `RUST_TARGET_PATH`, rustc finds a target given by name as `<cwd>/<name>.json`
    /// (it searches `""`), so that spec's contents are keyed too (the daemon now asks about
    /// such a target, so the unit is cached).
    #[test]
    fn target_spec_in_the_cwd_in_key() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        write(&w.join("mytarget.json"), "{\"arch\": \"arm\"}");
        let tgt = ["--target".to_string(), "mytarget".to_string()];
        let b = lib_args(&w, &t, &tgt);
        let e = env(&w, &t);
        let k1 = f.key(&b, &e);
        write(&w.join("mytarget.json"), "{\"arch\": \"armv7\"}");
        assert_ne!(k1, f.key(&b, &e));
    }

    #[cfg(unix)]
    #[test]
    fn system_lib_dir_files_not_hashed_unless_resolved() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        // Outside both the target dir and the checkout, like /opt/homebrew/lib.
        let sys = f.root.join("opt/homebrew/lib");
        write(&sys.join("libunrelated.dylib"), "unrelated v1");
        write(&sys.join("libavcodec.dylib"), "avcodec v1");
        let mut extra = bin_extra(&f.root);
        extra.extend([
            "-L".to_string(),
            format!("native={}", s(&sys)),
            "-l".to_string(),
            "avcodec".to_string(),
        ]);
        let a = lib_args(&w, &t, &extra);
        assert!(a.links_executable());
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&sys.join("libunrelated.dylib"), "unrelated v2, longer");
        write(&sys.join("libnew.dylib"), "new");
        assert_eq!(k1, f.key(&a, &e));
        write(&sys.join("libavcodec.dylib"), "avcodec v2");
        assert_ne!(k1, f.key(&a, &e));
        // Dirs inside the checkout are still hashed whole.
        let local = w.join("ld");
        write(&local.join("memory.x"), "v1");
        let mut extra2 = bin_extra(&f.root);
        extra2.extend(["-L".to_string(), s(&local)]);
        let b = lib_args(&w, &t, &extra2);
        let k2 = f.key(&b, &e);
        write(&local.join("memory.x"), "v2");
        assert_ne!(k2, f.key(&b, &e));
    }

    /// A static library named only by the crate's source (`#[link(kind = "static")]`) is bundled
    /// into its rlib with no `-l` flag and no dep-info line: the archives in the crate's own
    /// `OUT_DIR`, and in dirs outside the target dir, are keyed. A dependent, which gets the
    /// same `-L` but another `OUT_DIR`, is not.
    #[test]
    fn rlib_keys_the_archives_a_link_attribute_can_name() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let outside = f.root.join("opt/lib");
        for (dir, own) in [
            (out_dir(&t), true),
            (outside, true),
            (dep_dir(&t, "libc"), false),
        ] {
            write(&dir.join("libbar.a"), "v1");
            let extra = ["-L".to_string(), format!("native={}", s(&dir))];
            let a = lib_args(&w, &t, &extra);
            assert!(!a.links_executable());
            let e = env(&w, &t);
            let k1 = f.key(&a, &e);
            write(&dir.join("build.log"), "not an archive");
            assert_eq!(k1, f.key(&a, &e), "{}", dir.display());
            write(&dir.join("libbar.a"), "v2, longer");
            assert_eq!(k1 != f.key(&a, &e), own, "{}", dir.display());
        }
    }

    /// A staticlib takes in the archives its transitive dependencies bundled, whose rlibs are not
    /// on its command line: those in their search dirs are keyed, with a build script of its own
    /// or without.
    #[test]
    fn a_staticlib_keys_the_archives_of_its_dependencies() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let mut no_script = env(&w, &t);
        no_script.retain(|(n, _)| n != "OUT_DIR");
        for dir in [dep_dir(&t, "foo-sys"), f.root.join("opt/lib")] {
            for (kind, e, keyed) in [
                ("staticlib", env(&w, &t), true),
                ("staticlib", no_script.clone(), true),
                ("rlib", no_script.clone(), false),
            ] {
                write(&dir.join("libbar.a"), "v1");
                let extra = [
                    "--crate-type".to_string(),
                    kind.to_string(),
                    "-L".to_string(),
                    format!("native={}", s(&dir)),
                ];
                let a = lib_args(&w, &t, &extra);
                assert!(!a.links_executable());
                let k = f.key(&a, &e);
                write(&dir.join("libbar.a"), "v2, longer");
                assert_eq!(k != f.key(&a, &e), keyed, "{kind} {}", dir.display());
            }
        }
    }

    /// A binary gets the search dirs of its transitive dependencies but not their `-l` flags:
    /// the static archives there, which those crates bundle, are keyed wherever the dir is.
    #[cfg(unix)]
    #[test]
    fn outside_archives_key_a_linking_unit() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let dir = f.root.join("opt/lib");
        write(&dir.join("libfoo.a"), "v1");
        let mut extra = bin_extra(&f.root);
        extra.extend(["-L".to_string(), format!("native={}", s(&dir))]);
        let a = lib_args(&w, &t, &extra);
        let e = env(&w, &t);
        let k1 = f.key(&a, &e);
        write(&dir.join("libfoo.a"), "v2, longer");
        assert_ne!(k1, f.key(&a, &e));
    }

    /// The kernel release (`uname -r`, Linux's `os_build`) does not change what a link
    /// writes, so it is not keyed; macOS's OS build stays, as the pre-key names it.
    #[cfg(unix)]
    #[test]
    fn os_build_keyed_only_on_macos() {
        assert!(os_build_keyed("macos"));
        assert!(!os_build_keyed("linux"));
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &bin_extra(&f.root));
        assert!(a.links_executable());
        let e = env(&w, &t);
        let other = LinkMemo::fixed(HostLinkInfo {
            sdk_version: "15.0".into(),
            os_build: "6.12.1-other".into(),
        });
        let same = f.key(&a, &e) == prekey(&f.tc, &a, &e, &[], false, &f.hc, &other).unwrap();
        assert_eq!(same, !os_build_keyed(std::env::consts::OS));
    }

    /// What the linker reads from the environment (`LD_RUN_PATH`, written as `DT_RUNPATH` by GNU
    /// ld; `COMPILER_PATH`/`GCC_EXEC_PREFIX`, which pick the `ld` gcc runs) is keyed for linking
    /// units only. A peer gets `LD_RUN_PATH` (its link must write the same runpath), not the two
    /// tool paths (it links with its own tools, whose identity must match).
    #[cfg(unix)]
    #[test]
    fn linker_env_keyed_for_linking_units() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let bin = lib_args(&w, &t, &bin_extra(&f.root));
        let lib = lib_args(&w, &t, &[]);
        for var in [
            "LD_RUN_PATH",
            "COMPILER_PATH",
            "GCC_EXEC_PREFIX",
            "NIX_LDFLAGS",
            "NIX_LDFLAGS_AFTER",
            "NIX_CFLAGS_LINK",
            "NIX_HARDENING_ENABLE",
            "GNUTARGET",
        ] {
            let mut e = env(&w, &t);
            let (b0, l0) = (f.key(&bin, &e), f.key(&lib, &e));
            set(&mut e, var, "/opt/a");
            let b1 = f.key(&bin, &e);
            assert_ne!(b0, b1, "{var} set");
            set(&mut e, var, "/opt/b");
            assert_ne!(b1, f.key(&bin, &e), "{var} changed");
            assert_eq!(l0, f.key(&lib, &e), "{var} keyed for an rlib");
        }
        assert!(in_key_env("LD_RUN_PATH", &[]));
        assert!(!in_key_env("COMPILER_PATH", &[]));
        assert!(!in_key_env("GCC_EXEC_PREFIX", &[]));
    }

    /// With `COMPILER_PATH` or `GCC_EXEC_PREFIX` set, the `ld` the driver says it runs
    /// (`-print-prog-name=ld`) is keyed by its contents, not its path.
    #[cfg(unix)]
    #[test]
    fn driver_selected_ld_keyed_by_content() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let drv = f.root.join("bin/drv");
        write(
            &drv,
            "#!/bin/sh\ncase \"$1\" in\n-print-prog-name=ld) echo \"${LD_FOR_TEST:-ld}\" ;;\n\
             *) echo drv 1.0 ;;\nesac\n",
        );
        fs::set_permissions(&drv, fs::Permissions::from_mode(0o755)).unwrap();
        let (lda, ldb) = (f.root.join("a/ld"), f.root.join("b/ld"));
        write(&lda, "ld v1");
        write(&ldb, "ld v1");
        let a = lib_args(
            &w,
            &t,
            &[
                "--crate-type".into(),
                "bin".into(),
                format!("-Clinker={}", s(&drv)),
            ],
        );
        for var in ["COMPILER_PATH", "GCC_EXEC_PREFIX"] {
            let with = |ld: &Path| {
                let mut e = env(&w, &t);
                set(&mut e, var, "/opt/tools/");
                set(&mut e, "LD_FOR_TEST", &s(ld));
                e
            };
            let k1 = f.key(&a, &with(&lda));
            assert_eq!(k1, f.key(&a, &with(&ldb)), "{var}: same ld elsewhere");
            write(&lda, "ld v2");
            assert_ne!(k1, f.key(&a, &with(&lda)), "{var}: ld replaced");
            write(&lda, "ld v1");
        }
        // Neither set: the driver is not asked.
        let mut e = env(&w, &t);
        set(&mut e, "LD_FOR_TEST", &s(&lda));
        let k1 = f.key(&a, &e);
        write(&lda, "ld v3");
        assert_eq!(k1, f.key(&a, &e));
    }

    /// The `ld` first on `PATH`, which a distribution's gcc runs, is in the key by its contents.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn an_ld_on_path_keyed_by_content() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &["--crate-type", "bin"].map(String::from));
        let with = |dir: &str, text: &str| {
            let ld = f.root.join(dir).join("ld");
            write(&ld, text);
            fs::set_permissions(&ld, fs::Permissions::from_mode(0o755)).unwrap();
            let mut e = env(&w, &t);
            let path = format!("{}:/usr/bin:/bin", s(&f.root.join(dir)));
            set(&mut e, "PATH", &path);
            f.key(&a, &e)
        };
        let k = with("a", "ld v1");
        assert_eq!(k, with("b", "ld v1"), "the same elsewhere");
        assert_ne!(k, with("c", "ld v2"));
    }

    /// Some targets' default linker is a cross compiler with a name of its own, not `cc`.
    #[cfg(unix)]
    #[test]
    fn cross_targets_default_linker_keyed() {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(target_linker("x86_64-unknown-linux-gnu"), None);
        assert_eq!(target_linker("aarch64-apple-darwin"), None);
        assert_eq!(
            target_linker("xtensa-esp32-none-elf").as_deref(),
            Some("xtensa-esp32-elf-gcc")
        );
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let gcc = f.root.join("bin/x86_64-w64-mingw32-gcc");
        let args = ["--crate-type", "bin", "--target", "x86_64-pc-windows-gnu"];
        let a = lib_args(&w, &t, &args.map(String::from));
        let mut e = env(&w, &t);
        set(
            &mut e,
            "PATH",
            &format!("{}:/usr/bin:/bin", s(&f.root.join("bin"))),
        );
        let key = |version: &str| {
            write(&gcc, &format!("#!/bin/sh\necho gcc {version}\n"));
            fs::set_permissions(&gcc, fs::Permissions::from_mode(0o755)).unwrap();
            f.key(&a, &e)
        };
        assert_ne!(key("14.1"), key("14.2.0"));
    }

    /// An MSVC target's default linker is `link.exe`, keyed by its contents (off Windows, the
    /// one on `PATH`); `cc` is not.
    #[cfg(unix)]
    #[test]
    fn msvc_targets_key_link_exe_not_cc() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let dir = f.root.join("tools");
        write(&dir.join("link.exe"), "link v1");
        write(&dir.join("cc"), "cc v1");
        let mut e = env(&w, &t);
        set(&mut e, "PATH", &s(&dir));
        let a = lib_args(
            &w,
            &t,
            &["--crate-type", "bin", "--target", "x86_64-pc-windows-msvc"].map(String::from),
        );
        let k1 = f.key(&a, &e);
        write(&dir.join("cc"), "cc v2");
        assert_eq!(k1, f.key(&a, &e), "cc is not an MSVC target's linker");
        write(&dir.join("link.exe"), "link v2");
        assert_ne!(k1, f.key(&a, &e), "link.exe is");
    }

    /// What an MSVC linker reads from the environment (its options in `LINK`, its libraries'
    /// dirs in `LIB`) is keyed whichever linker runs, for linking units of MSVC targets only.
    #[cfg(unix)]
    #[test]
    fn msvc_environment_keyed_for_any_linker() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let bin = bin_extra(&f.root);
        let msvc = ["--target", "x86_64-pc-windows-msvc"].map(String::from);
        let own = lib_args(&w, &t, &[&bin[..2], &msvc[..]].concat());
        let given = lib_args(&w, &t, &[&bin[..], &msvc[..]].concat());
        let lib = lib_args(&w, &t, &msvc);
        let gnu = lib_args(&w, &t, &bin);
        for var in ["LINK", "_LINK_", "LIB"] {
            let e = env(&w, &t);
            let mut with = e.clone();
            set(&mut with, var, "/opt/x");
            for (a, keyed) in [(&own, true), (&given, true), (&lib, false), (&gnu, false)] {
                assert_eq!(f.key(a, &e) != f.key(a, &with), keyed, "{var}");
            }
        }
    }

    /// `link.exe`'s spelling of link args: the files its options name and the dirs it searches.
    #[cfg(unix)]
    #[test]
    fn msvc_link_args_key_the_files_they_name() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let dir = f.root.join("ext");
        for (file, arg) in [
            ("a.def", format!("/DEF:{}", s(&dir.join("a.def")))),
            ("a.txt", format!("/ORDER:@{}", s(&dir.join("a.txt")))),
            ("foo.lib", format!("/LIBPATH:{}", s(&dir))),
            ("libfoo.a", format!("-L{}", s(&dir))),
        ] {
            write(&dir.join(file), "v1");
            let mut extra = bin_extra(&f.root);
            extra.push(format!("-Clink-arg={arg}"));
            let a = lib_args(&w, &t, &extra);
            let k = f.key(&a, &e);
            write(&dir.join(file), "v2, longer");
            assert_ne!(k, f.key(&a, &e), "{arg}");
        }
        let extra = [
            "-Clink-args=-L a -Lb /LIBPATH:c -libpath:d --library-path=e",
            "-Clink-arg=-Wl,-L,f",
        ]
        .map(String::from);
        assert_eq!(
            link_arg_dirs(&lib_args(&w, &t, &extra)),
            ["a", "b", "c", "d", "e", "f"].map(|d| w.join(d))
        );
    }

    /// A `-l` library found only in `LIBRARY_PATH`, where the compiler driver looks too, is
    /// keyed by its contents for a unit that links.
    #[cfg(unix)]
    #[test]
    fn library_path_libraries_keyed_by_content() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let dir = f.root.join("opt/lib");
        write(&dir.join("libfoo.so"), "v1");
        let mut e = env(&w, &t);
        set(&mut e, "LIBRARY_PATH", &s(&dir));
        let mut extra = bin_extra(&f.root);
        extra.extend(["-l".to_string(), "foo".to_string()]);
        let a = lib_args(&w, &t, &extra);
        let k = f.key(&a, &e);
        write(&dir.join("libfoo.so"), "v2, longer");
        assert_ne!(k, f.key(&a, &e));
    }

    /// An upgraded shared library that a transitive dependency links (no `-l` here) changes the
    /// name the output records: where its link leads is keyed.
    #[cfg(unix)]
    #[test]
    fn shared_library_links_outside_key_a_linking_unit() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let dir = f.root.join("opt/lib");
        write(&dir.join("libfoo.so.1"), "v1");
        write(&dir.join("libfoo.so.2"), "v2");
        let link = dir.join("libfoo.so");
        std::os::unix::fs::symlink("libfoo.so.1", &link).unwrap();
        let mut extra = bin_extra(&f.root);
        extra.extend(["-L".to_string(), format!("native={}", s(&dir))]);
        let a = lib_args(&w, &t, &extra);
        let k = f.key(&a, &e);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("libfoo.so.2", &link).unwrap();
        assert_ne!(k, f.key(&a, &e));
    }

    /// `cc` as a link to a program that runs the next `cc` on `PATH` (ccache's): the compiler
    /// behind it is keyed.
    #[cfg(unix)]
    #[test]
    fn a_compiler_behind_a_masquerading_cc_is_keyed() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let tool = |p: &Path, text: &str| {
            write(p, text);
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let (masq, real) = (f.root.join("masq"), f.root.join("real"));
        tool(&f.root.join("bin/ccache"), "#!/bin/sh\necho ccache 4\n");
        fs::create_dir_all(&masq).unwrap();
        std::os::unix::fs::symlink("../bin/ccache", masq.join("cc")).unwrap();
        tool(&real.join("cc"), "#!/bin/sh\necho cc 13\n");
        let mut e = env(&w, &t);
        let path = format!("{}:{}:/usr/bin:/bin", s(&masq), s(&real));
        set(&mut e, "PATH", &path);
        let a = lib_args(&w, &t, &["--crate-type", "bin"].map(String::from));
        let k = f.key(&a, &e);
        assert_eq!(k, f.key(&a, &e));
        tool(&real.join("cc"), "#!/bin/sh\necho cc 14.1\n");
        assert_ne!(k, f.key(&a, &e));
    }

    /// A target spec's own linker is the one keyed, and so are the files its link args name.
    #[cfg(unix)]
    #[test]
    fn a_target_specs_linker_and_link_files_keyed() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let dir = f.root.join("tools");
        let (linker, script) = (dir.join("my-ld"), w.join("kernel.ld"));
        write(&linker, "ld v1");
        write(&script, "SECTIONS {}");
        write(
            &w.join("board.json"),
            "{\"linker\": \"my-ld\", \"pre-link-args\": {\"gnu\": [\"--script=kernel.ld\"]}}",
        );
        let mut e = env(&w, &t);
        set(&mut e, "PATH", &format!("{}:/usr/bin:/bin", s(&dir)));
        let args = ["--crate-type", "bin", "--target", "board.json"];
        let a = lib_args(&w, &t, &args.map(String::from));
        let k1 = f.key(&a, &e);
        write(&linker, "ld v2, longer");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2, "the linker");
        write(&script, "SECTIONS { .text : {} }");
        assert_ne!(k2, f.key(&a, &e), "the script");
    }

    /// What a target spec's link args and flavor bring into a link is keyed as the command
    /// line's is: the libraries and dirs its `-l` and `-L` name, and the linker they choose.
    #[cfg(unix)]
    #[test]
    fn a_target_specs_libraries_and_linker_choice_keyed() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let (ext, bdir, path) = (f.root.join("ext"), f.root.join("b"), f.root.join("path"));
        let drv = path.join("drv");
        write(
            &drv,
            "#!/bin/sh\nb=; p=\nfor a; do case \"$a\" in -B*) b=\"${a#-B}\" ;; \
             -print-prog-name=*) p=\"${a#-print-prog-name=}\" ;; esac; done\n\
             if [ -n \"$b\" ] && [ -f \"$b/$p\" ]; then echo \"$b/$p\"; else echo \"$p\"; fi\n",
        );
        fs::set_permissions(&drv, fs::Permissions::from_mode(0o755)).unwrap();
        let mut e = env(&w, &t);
        set(&mut e, "PATH", &format!("{}:/usr/bin:/bin", s(&path)));
        let (ext_l, b) = (format!("-L{}", s(&ext)), format!("-B{}", s(&bdir)));
        for (flavor, link_args, extra, file) in [
            (
                "gnu-cc",
                vec![&*ext_l, "-lfoo"],
                None,
                ext.join("libfoo.so"),
            ),
            ("gnu-cc", vec![&*ext_l], None, ext.join("libdep.a")),
            (
                "gnu-cc",
                vec![&*ext_l],
                Some("-lown"),
                ext.join("libown.so"),
            ),
            ("gnu-cc", vec!["-B", &b[2..]], None, bdir.join("ld")),
            ("gnu-cc", vec!["-fuse-ld=mold"], None, path.join("ld.mold")),
            ("gnu-lld-cc", vec![], None, path.join("ld.lld")),
        ] {
            let spec = serde_json::json!({
                "linker": "drv", "linker-flavor": flavor, "pre-link-args": {flavor: link_args},
            });
            write(&w.join("board.json"), &spec.to_string());
            let args = ["--crate-type", "bin", "--target", "board.json"];
            let args: Vec<String> = args.into_iter().chain(extra).map(String::from).collect();
            let a = lib_args(&w, &t, &args);
            write(&file, "v1");
            let k = f.key(&a, &e);
            write(&file, "v2, longer");
            assert_ne!(k, f.key(&a, &e), "{spec} {extra:?}");
            write(&file, "v1");
            assert_eq!(k, f.key(&a, &e), "{spec} {extra:?}");
        }
    }

    /// A linker script's `INCLUDE` looks in the working directory, which no `-L` names.
    #[cfg(unix)]
    #[test]
    fn scripts_in_the_cwd_key_a_link_with_a_script() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        for (arg, keyed) in [("-Clink-arg=-Tlink.x", true), ("-Clink-arg=-v", false)] {
            write(&w.join("memory.x"), "v1");
            let mut extra = bin_extra(&f.root);
            extra.push(arg.to_string());
            let a = lib_args(&w, &t, &extra);
            let k = f.key(&a, &e);
            write(&w.join("memory.x"), "v2, longer");
            assert_eq!(k != f.key(&a, &e), keyed, "{arg}");
        }
    }

    /// Rustc's linker without `-C linker`: the flavor's, the spec's, the target's own.
    #[cfg(unix)]
    #[test]
    fn default_linkers_follow_flavor_spec_and_target() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let qcc = f.root.join("bin/qcc");
        write(&qcc, "");
        let mut e = env(&w, &t);
        set(&mut e, "PATH", &s(&f.root.join("bin")));
        let spec = [serde_json::json!({"linker": "my-ld"})];
        let flavor = [serde_json::json!({"linker-flavor": "gnu-lld"})];
        let linker = |extra: &[&str], target: &str, specs: &[serde_json::Value]| {
            let extra: Vec<String> = extra.iter().map(|x| x.to_string()).collect();
            default_linker(&lib_args(&w, &t, &extra), target, specs, &e)
        };
        let linux = "x86_64-unknown-linux-gnu";
        assert_eq!(linker(&[], linux, &[]), "cc");
        assert_eq!(linker(&[], "x86_64-pc-windows-msvc", &[]), "link.exe");
        assert_eq!(linker(&["-Clinker-flavor=ld"], linux, &spec), "ld");
        assert_eq!(linker(&["-Clinker_flavor=ld.lld"], linux, &[]), "lld");
        assert_eq!(linker(&[], "board.json", &spec), "my-ld");
        assert_eq!(linker(&[], "board.json", &flavor), "lld");
        assert_eq!(linker(&[], "aarch64-unknown-nto-qnx710", &[]), "qcc");
        // Not installed.
        assert_eq!(linker(&[], "x86_64-unknown-helenos", &[]), "cc");
        for (target, want) in [
            ("x86_64-unknown-helenos", "amd64-helenos-gcc"),
            ("riscv64-oe-linux-gnu", "riscv64-oe-linux-gcc"),
            ("armv7-oe-linux-gnueabihf", "arm-oe-linux-gnueabi-gcc"),
            ("i686-uwp-windows-gnu", "gcc"),
            ("i686-pc-windows-gnu", "i686-w64-mingw32-gcc"),
            ("bpfel-unknown-none", "bpf-linker"),
        ] {
            assert_eq!(target_linker(target).as_deref(), Some(want), "{target}");
        }
    }

    /// The system's lld that rustc has the driver run counts as a linker of the user's choosing.
    #[test]
    fn lld_asked_for_by_codegen_options_is_a_linker_choice() {
        let chosen = |v: &str| !linker_choice_args(&["x.rs".to_string(), v.to_string()]).is_empty();
        for on in [
            "-Clinker-features=+lld",
            "-Clinker-flavor=gnu-lld-cc",
            "-Clink-self-contained=-linker",
            "-Clink-self-contained=no",
        ] {
            assert!(chosen(on), "{on}");
        }
        for off in [
            "-Clinker-features=-lld",
            "-Clinker-flavor=gcc",
            "-Clink-self-contained=+linker",
        ] {
            assert!(!chosen(off), "{off}");
        }
    }

    /// Files named by `-C` and `-Z` options are keyed by content for any unit.
    #[test]
    fn files_named_by_options_keyed_by_content() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let list = f.root.join("ext/list.txt");
        for flag in [
            format!("-Zsanitizer-ignorelist={}", s(&list)),
            format!("-Zsanitizer_dataflow_abilist=none.txt,{}", s(&list)),
            format!("-Cllvm-args=-x -profile={}", s(&list)),
            format!("-Zoffload=Host={}", s(&list)),
        ] {
            write(&list, "v1");
            let a = lib_args(&w, &t, std::slice::from_ref(&flag));
            let k = f.key(&a, &e);
            write(&list, "v2, longer");
            assert_ne!(k, f.key(&a, &e), "{flag}");
        }
    }

    /// `-Z remap-cwd-prefix` rewrites the checkout's paths, whatever the wrapper's own remaps.
    #[test]
    fn remap_cwd_prefix_binds_to_the_roots() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        for (flag, binds) in [
            ("-Zremap-cwd-prefix=.", true),
            ("-Zremap_cwd_prefix=", true),
            ("-Zremap-path-scope=object", false),
        ] {
            let a = lib_args(&w, &t, &[flag.to_string()]);
            let roots = Roots::of(&a, &env(&w, &t));
            assert_eq!(user_remap_overlaps(&a, &roots, &f.tc), binds, "{flag}");
        }
    }

    /// Windows reads a variable's name in any case, so any spelling of a keyed one counts there.
    #[test]
    fn keyed_env_names_in_any_case_on_windows() {
        let extra = ["My_Var".to_string()];
        for (name, windows, unix) in [
            ("rustc_bootstrap", true, false),
            ("Out_Dir", true, false),
            ("MY_VAR", true, false),
            ("my_var", true, false),
            ("My_Var", true, true),
            ("CARGO_BIN_EXE_my-tool", true, true),
            ("path", false, false),
        ] {
            assert_eq!(env_in_key_as(name, &extra, false, true), windows, "{name}");
            assert_eq!(env_in_key_as(name, &extra, false, false), unix, "{name}");
        }
    }

    /// A linker chosen by link args (`-B<dir>`, `-B <dir>`, `-fuse-ld=<path>`,
    /// `-fuse-ld=<name>`, `--ld-path=<path>`) is keyed by the contents of the file the driver
    /// would run, not only by the argument's text: replacing it in place changes the key, and
    /// one of the same contents elsewhere on `PATH` does not.
    #[cfg(unix)]
    #[test]
    fn linker_chosen_by_link_args_keyed_by_content() {
        use std::os::unix::fs::PermissionsExt;
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let drv = f.root.join("bin/drv");
        write(
            &drv,
            "#!/bin/sh\nb=; p=\nfor a; do case \"$a\" in -B*) b=\"${a#-B}\" ;; \
             -print-prog-name=*) p=\"${a#-print-prog-name=}\" ;; esac; done\n\
             if [ -z \"$p\" ]; then echo drv 1.0; exit 0; fi\n\
             if [ -n \"$b\" ] && [ -f \"$b/$p\" ]; then echo \"$b/$p\"; else echo \"$p\"; fi\n",
        );
        fs::set_permissions(&drv, fs::Permissions::from_mode(0o755)).unwrap();
        let bdir = f.root.join("tools");
        let named = f.root.join("named/myld");
        let (pa, pb) = (f.root.join("pa"), f.root.join("pb"));
        for file in [
            bdir.join("ld"),
            named.clone(),
            pa.join("ld.mold"),
            pb.join("ld.mold"),
        ] {
            write(&file, "linker v1");
        }
        let args = |extra: &[String]| {
            let mut x = vec![
                "--crate-type".to_string(),
                "bin".into(),
                format!("-Clinker={}", s(&drv)),
            ];
            x.extend(extra.iter().cloned());
            lib_args(&w, &t, &x)
        };
        let with_path = |dir: &Path| {
            let mut e = env(&w, &t);
            set(&mut e, "PATH", &format!("{}:/usr/bin:/bin", s(dir)));
            e
        };
        let cases: Vec<(Vec<String>, PathBuf)> = vec![
            (vec![format!("-Clink-arg=-B{}", s(&bdir))], bdir.join("ld")),
            (
                vec![format!("-Clink-args=-B {}", s(&bdir))],
                bdir.join("ld"),
            ),
            (
                vec![format!("-Clink-arg=-fuse-ld={}", s(&named))],
                named.clone(),
            ),
            (
                vec![format!("-Clink-arg=--ld-path={}", s(&named))],
                named.clone(),
            ),
            (
                vec!["-Clink-arg=-fuse-ld=mold".to_string()],
                pa.join("ld.mold"),
            ),
        ];
        for (extra, file) in &cases {
            let a = args(extra);
            assert!(!linker_choice_args(&a.argv).is_empty(), "{extra:?}");
            let k1 = f.key(&a, &with_path(&pa));
            write(file, "linker v2");
            assert_ne!(
                k1,
                f.key(&a, &with_path(&pa)),
                "{extra:?}: replaced in place"
            );
            write(file, "linker v1");
            assert_eq!(k1, f.key(&a, &with_path(&pa)), "{extra:?}");
        }
        // The same contents found elsewhere on PATH: the same key.
        let mold = args(&["-Clink-arg=-fuse-ld=mold".to_string()]);
        assert_eq!(f.key(&mold, &with_path(&pa)), f.key(&mold, &with_path(&pb)));
        write(&pb.join("ld.mold"), "linker v3");
        assert_ne!(f.key(&mold, &with_path(&pa)), f.key(&mold, &with_path(&pb)));
        assert!(linker_choice_args(&args(&[]).argv).is_empty());
    }

    /// A custom target named on the command line may be read from
    /// `<sysroot>/lib/rustlib/<name>/target.json` (rustc's last fallback); its contents are
    /// keyed, not its path (the sysroot's path differs between machines). With `--sysroot`,
    /// rustc looks in that sysroot instead.
    #[test]
    fn sysroot_target_spec_keyed_by_content() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let e = env(&w, &t);
        let tgt = ["--target".to_string(), "my-board".to_string()];
        let a = lib_args(&w, &t, &tgt);
        let spec = |sysroot: &Path, text: &str| {
            write(&sysroot.join("lib/rustlib/my-board/target.json"), text);
        };
        spec(&f.tc.sysroot, "{\"arch\": \"arm\"}");
        let k1 = f.key(&a, &e);
        spec(&f.tc.sysroot, "{\"arch\": \"armv7\"}");
        let k2 = f.key(&a, &e);
        assert_ne!(k1, k2);
        // The same toolchain and spec elsewhere: the same key.
        let other = toolchain(&f.root.join("elsewhere"));
        spec(&other.sysroot, "{\"arch\": \"armv7\"}");
        assert_eq!(
            k2,
            prekey(&other, &a, &e, &[], false, &f.hc, &link()).unwrap()
        );
        // `--sysroot`: that sysroot's spec, not the toolchain's.
        let own = f.root.join("own-sysroot");
        spec(&own, "{\"arch\": \"arm\"}");
        let tgt2 = [tgt[0].clone(), tgt[1].clone(), "--sysroot".into(), s(&own)];
        let b = lib_args(&w, &t, &tgt2);
        let k3 = f.key(&b, &e);
        spec(&f.tc.sysroot, "{\"arch\": \"thumb\"}");
        assert_eq!(k3, f.key(&b, &e));
        spec(&own, "{\"arch\": \"armv8\"}");
        assert_ne!(k3, f.key(&b, &e));
    }

    /// `RUSTUP_TOOLCHAIN` names the toolchain rustup runs, which the fingerprint
    /// already identifies by content; rustc never reads it.
    #[test]
    fn rustup_toolchain_name_not_keyed() {
        let f = fx();
        let w = checkout(&f.root, "w");
        let t = target_new(&f.root, "t");
        let a = lib_args(&w, &t, &[]);
        let mut e = env(&w, &t);
        set(
            &mut e,
            "RUSTUP_TOOLCHAIN",
            "stable-x86_64-unknown-linux-gnu",
        );
        let k1 = f.key(&a, &e);
        set(
            &mut e,
            "RUSTUP_TOOLCHAIN",
            "1.100.0-x86_64-unknown-linux-gnu",
        );
        assert_eq!(k1, f.key(&a, &e));
        assert!(!in_key_env("RUSTUP_TOOLCHAIN", &e));
    }
}
