//! Build-script runs as stored results: which runs are stored, what keys them, and what of
//! their output is kept.
//!
//! Only runs of registry and git packages are stored ([`place`]): their sources sit under
//! `CARGO_HOME` and never change. A run is keyed in two levels, as a compile is. The pre-key
//! ([`prekey`]) is the script binary, the environment cargo gives it ([`keyed_var`]) with its
//! `OUT_DIR` and target dir taken out, the rustc it names, and the host's C toolchain. The
//! manifest is what the run declared ([`directives`]): its `rerun-if-changed` paths and
//! `rerun-if-env-changed` names; the full key ([`full_key`]) adds those files' contents and
//! those variables' values, and the contents of what other build scripts built and handed to it
//! ([`handed`]).
//!
//! A stored run is an [`Entry`]: the files of its `OUT_DIR` (text that names the `OUT_DIR` or the
//! target dir normalized by [`Roots`]), its stdout normalized, and its [`Meta`] in the entry's
//! stderr. It is kept under one of three keys of its full key: [`candidate_key`] (a first run),
//! [`trusted_key`] (a run in another `OUT_DIR` gave the same result: served from then on) and
//! [`refused_key`] (a run differed, or could not be stored: that key runs from then on).

use crate::Digest;
use crate::depinfo::DepInfo;
use crate::envutil::lookup;
use crate::hashcache::HashCache;
use crate::key::{self, Roots, Token, lexical};
use crate::store::Entry;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Where a build script runs: its package, its `OUT_DIR` and the target dir holding that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub manifest_dir: PathBuf,
    pub out_dir: PathBuf,
    pub target: PathBuf,
    /// `CARGO_HOME`'s package sources: `registry/src` and `git/checkouts`, of the effective
    /// and the real `CARGO_HOME` ([`key::cargo_home`]).
    pub sources: Vec<PathBuf>,
}

/// The dirs under `CARGO_HOME` that hold registry and git packages.
const SOURCE_DIRS: [&str; 2] = ["registry/src", "git/checkouts"];

/// The [`Place`] of a build script run with `env` if its package is a registry or git one
/// (its `CARGO_MANIFEST_DIR` under `CARGO_HOME`'s [`SOURCE_DIRS`]) and its `OUT_DIR` is in a
/// target dir; `None` otherwise, and when another package's build script handed it a path
/// ([`handed`]) that is in neither: what is there (a system library, a checkout) can change
/// while its path stays.
pub fn place(env: &[(String, String)]) -> Option<Place> {
    let abs = |k: &str| {
        let p = lexical(Path::new(lookup(env, k)?));
        p.is_absolute().then_some(p)
    };
    let manifest_dir = abs("CARGO_MANIFEST_DIR")?;
    let out_dir = abs("OUT_DIR")?;
    let (effective, real) = key::cargo_home(env)?;
    let mut sources: Vec<PathBuf> = Vec::new();
    for home in [&effective, &real] {
        for d in SOURCE_DIRS {
            let s = home.join(d);
            if !sources.contains(&s) {
                sources.push(s);
            }
        }
    }
    let from_home = sources
        .iter()
        .any(|s| manifest_dir.starts_with(s) && manifest_dir != *s);
    if !from_home {
        return None;
    }
    let target = lexical(&key::target_root(&out_dir)?);
    if !out_dir.starts_with(&target) || out_dir == target {
        return None;
    }
    let p = Place {
        manifest_dir,
        out_dir,
        target,
        sources,
    };
    let own = |h: &PathBuf| h.starts_with(&p.target) || p.sources.iter().any(|s| h.starts_with(s));
    if !handed(env, &p.target).iter().all(own) {
        return None;
    }
    Some(p)
}

/// The absolute paths the build scripts of a run's dependencies handed to it (`cargo:KEY=VALUE`,
/// which cargo gives it as `DEP_<links>_KEY`): `DEP_Z_INCLUDE`, say, the headers it compiles
/// against. Cargo runs it again when the script that made them ran again, whose variables and
/// files are not this run's. A value under `target` is one path; another is split where lists
/// of paths and flags are. One with a `..` in it is given as `/`, which is no one's.
fn handed(env: &[(String, String)], target: &Path) -> BTreeSet<PathBuf> {
    let mut v = BTreeSet::new();
    let mut add = |t: &str| {
        let p = lexical(Path::new(t));
        if p.components().any(|c| c == Component::ParentDir) {
            v.insert(PathBuf::from("/"));
        } else {
            v.insert(p);
        }
    };
    for (_, value) in env.iter().filter(|(k, _)| k.starts_with("DEP_")) {
        if !value.contains(['=', ';', ',', '\n'])
            && (cfg!(windows) || !value.contains(':'))
            && !value.contains(" -")
            && lexical(Path::new(value)).starts_with(target)
        {
            add(value);
            continue;
        }
        let ends = |c: char| {
            c.is_whitespace()
                || matches!(c, '=' | ';' | ',' | '"' | '\'')
                || (c == ':' && !cfg!(windows))
        };
        for tok in value.split(ends) {
            let tok = ["-L", "-I", "-isystem", "-F"]
                .iter()
                .find_map(|f| tok.strip_prefix(f))
                .unwrap_or(tok);
            // `//host/path` of a URL is none.
            if looks_absolute(tok) && !(tok.starts_with("//") && value.contains("://")) {
                add(tok);
            }
        }
    }
    v
}

/// The roots a run's paths are normalized against: its `OUT_DIR` (as [`Roots::target`]) and its
/// target dir (as [`Roots::src`]), with `CARGO_HOME`'s overlay alias when it has one.
pub fn roots(p: &Place, env: &[(String, String)]) -> Roots {
    let cargo_home = key::cargo_home(env);
    let aliases = cargo_home
        .iter()
        .filter(|(effective, real)| effective != real)
        .cloned()
        .collect();
    let spelled = lookup(env, "OUT_DIR")
        .map(PathBuf::from)
        .filter(|s| s.as_os_str() != p.out_dir.as_os_str());
    Roots {
        target: Some(p.out_dir.clone()),
        src: Some(p.target.clone()),
        aliases,
        target_spelling: spelled,
        src_spelling: None,
        cargo_home,
        package: None,
    }
}

/// The variables of the C toolchain family, each also with a `_<target>` suffix and a `HOST_`
/// or `TARGET_` prefix (as the `cc` crate reads them).
const TOOL_VARS: &[&str] = &[
    "CC",
    "CXX",
    "AR",
    "RANLIB",
    "CFLAGS",
    "CXXFLAGS",
    "CPPFLAGS",
    "ARFLAGS",
    "LDFLAGS",
    "CCFLAGS",
    "CXXSTDLIB",
];

/// Variables keyed by name.
const KEYED: &[&str] = &[
    "TARGET",
    "HOST",
    "PROFILE",
    "OPT_LEVEL",
    "DEBUG",
    "OUT_DIR",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_MANIFEST_LINKS",
    "CARGO_PRIMARY_PACKAGE",
    "RUSTC_LINKER",
    "RUSTC_BOOTSTRAP",
    "SDKROOT",
    "DEVELOPER_DIR",
    "LIBCLANG_PATH",
    "CLANG_PATH",
    "LLVM_CONFIG_PATH",
    "CRATE_CC_NO_DEFAULTS",
    "CROSS_COMPILE",
    // Where C compilers and linkers look for headers and libraries.
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "OBJC_INCLUDE_PATH",
    "LIBRARY_PATH",
    "INCLUDE",
    "LIB",
];

/// Prefixes of variables keyed.
const KEYED_PREFIXES: &[&str] = &[
    "CARGO_PKG_",
    "CARGO_CFG_",
    "CARGO_FEATURE_",
    "DEP_",
    "CMAKE",
    "PKG_CONFIG",
    "BINDGEN_",
    "PROTOC",
    "NVCC",
    "CUDA_",
    // Where CMake and the scripts of C packages find the NDK, and other SDKs.
    "ANDROID_",
    "NDK_",
    "WASI_",
    "EMSDK",
    "EM_",
    "EMCC_",
    // What Nix's compiler wrappers add to every command: in a Nix shell, the headers and
    // libraries of every dependency.
    "NIX_CFLAGS",
    "NIX_CXXSTDLIB",
    "NIX_LDFLAGS",
    "NIX_CC",
    "NIX_BINTOOLS",
    "NIX_HARDENING",
];

/// Whether the variable `k` of a build script's environment is in its pre-key: what cargo
/// sets for it ([`KEYED`], [`KEYED_PREFIXES`]), the C toolchain's ([`TOOL_VARS`]) and
/// `*_DEPLOYMENT_TARGET`. `RUSTC` is keyed by the toolchain it names, not by its value.
pub fn keyed_var(k: &str) -> bool {
    if KEYED.contains(&k) || KEYED_PREFIXES.iter().any(|p| k.starts_with(p)) {
        return true;
    }
    if k.ends_with("_DEPLOYMENT_TARGET") {
        return true;
    }
    tool_var(k)
}

/// Whether `k` is one of [`TOOL_VARS`], with its prefixes and suffixes.
pub fn tool_var(k: &str) -> bool {
    let base = k
        .strip_prefix("HOST_")
        .or_else(|| k.strip_prefix("TARGET_"))
        .unwrap_or(k);
    TOOL_VARS
        .iter()
        .any(|v| base == *v || base.strip_prefix(v).is_some_and(|r| r.starts_with('_')))
}

/// The programs a build script may run to build C, looked for on `PATH` for the pre-key.
pub const HOST_TOOLS: &[&str] = &[
    "cc",
    "c++",
    "gcc",
    "g++",
    "clang",
    "clang++",
    "ar",
    "ranlib",
    "ld",
    "cmake",
    "make",
    "gmake",
    "ninja",
    "pkg-config",
    "pkgconf",
    "nasm",
    "yasm",
    "perl",
    "go",
    "cl",
    "clang-cl",
    "link",
    "lib",
    "ml64",
    "armasm64",
    "bindgen",
    "protoc",
    "python3",
    "nvcc",
    "xcrun",
];

/// Of [`HOST_TOOLS`], the compilers: their `--version` is keyed too.
pub const COMPILERS: &[&str] = &["cc", "c++", "gcc", "g++", "clang", "clang++"];

/// How the C tools for another platform end, after the platform's name (`aarch64-linux-gnu-gcc`,
/// `aarch64-linux-android21-clang`, `musl-gcc`).
const CROSS_ENDS: [&str; 9] = [
    "-gcc", "-g++", "-clang", "-clang++", "-cc", "-c++", "-ar", "-ranlib", "-ld",
];

/// The C tools of a platform that go by names of their own: what its target triple holds, and
/// they.
const CROSS_NAMES: [(&str, &[&str]); 4] = [
    ("emscripten", &["emcc", "em++", "emar", "emranlib"]),
    ("-nto-", &["qcc", "q++"]),
    ("-qnx", &["qcc", "q++"]),
    ("-vxworks", &["wr-cc", "wr-c++", "wr-ar", "wr-ranlib"]),
];

/// The target a script run with `env` builds for, if C tools of its own may build for it: not
/// this machine's platform, and not one Apple platform on another (Xcode's tools build for all).
pub fn cross_target(env: &[(String, String)]) -> Option<&str> {
    let (target, host) = (lookup(env, "TARGET")?, lookup(env, "HOST")?);
    let apple = |t: &str| t.contains("-apple-");
    (target != host && !(apple(target) && apple(host))).then_some(target)
}

/// Whether `name` is a [`cross_tool`] of some target.
pub fn may_be_cross_tool(name: &str) -> bool {
    CROSS_ENDS.iter().any(|e| name.ends_with(e))
        || CROSS_NAMES.iter().any(|(_, names)| names.contains(&name))
}

/// Whether a program named `name` (without `.exe`) may be a C tool that builds for `target`: a
/// script that is told of no compiler looks for one by such a name (the `cc` crate and CMake
/// know dozens for each kind of CPU), and says nothing of which it ran. One for another platform
/// of the same CPU counts too: a miss too many, never a stale result.
pub fn cross_tool(name: &str, target: &str) -> bool {
    if (CROSS_NAMES.iter()).any(|(t, names)| target.contains(t) && names.contains(&name)) {
        return true;
    }
    let Some(platform) = CROSS_ENDS.iter().find_map(|e| name.strip_suffix(e)) else {
        return false;
    };
    let first = |s: &str| s.split('-').next().unwrap_or_default().to_ascii_lowercase();
    let of = first(platform);
    // QNX's: `ntoaarch64-ar`.
    let of = of.strip_prefix("nto").unwrap_or(&of);
    cpu(of) == cpu(&first(target)) || (of == "musl" && target.contains("musl"))
}

/// The kind of CPU that `arch`, as a target triple or a compiler's name writes it, is one of.
fn cpu(arch: &str) -> &str {
    const KINDS: [(&str, &str); 14] = [
        ("aarch64", "arm64"),
        ("arm64", "arm64"),
        ("arm", "arm"),
        ("thumb", "arm"),
        ("x86", "x86"),
        ("amd64", "x86"),
        ("i386", "x86"),
        ("i486", "x86"),
        ("i586", "x86"),
        ("i686", "x86"),
        ("riscv", "riscv"),
        ("powerpc", "ppc"),
        ("ppc", "ppc"),
        ("mips", "mips"),
    ];
    let kind = KINDS.iter().find(|(p, _)| arch.starts_with(p));
    kind.map_or(arch, |(_, k)| k)
}

/// The compilers and archivers whose names a script builds from a prefix the environment gives
/// it, as the `cc` crate does: `CROSS_COMPILE`, else `RUSTC_LINKER` without its `-gcc`.
pub fn prefixed_tools(env: &[(String, String)]) -> Vec<String> {
    let cross = lookup(env, "CROSS_COMPILE").map(|p| p.trim_end_matches('-'));
    let linker = lookup(env, "RUSTC_LINKER").and_then(|l| l.strip_suffix("-gcc"));
    (cross.into_iter().chain(linker))
        .filter(|p| !p.is_empty())
        .flat_map(|p| {
            ["gcc", "g++", "clang", "clang++", "ar", "ranlib"].map(|t| format!("{p}-{t}"))
        })
        .collect()
}

/// Files that tell the version of an SDK whose dir the environment names: its tools can be other
/// ones in the same place.
pub fn sdk_marks(env: &[(String, String)]) -> Vec<PathBuf> {
    const DIRS: [&str; 6] = [
        "ANDROID_NDK_HOME",
        "ANDROID_NDK_ROOT",
        "ANDROID_NDK",
        "NDK_HOME",
        "WASI_SDK_PATH",
        "EMSDK",
    ];
    const MARKS: [&str; 4] = [
        "source.properties",
        "VERSION",
        "bin/clang",
        "upstream/.emsdk_version",
    ];
    (DIRS.iter())
        .filter_map(|k| lookup(env, k).filter(|d| !d.is_empty()))
        .flat_map(|d| MARKS.map(|m| Path::new(d).join(m)))
        .collect()
}

/// What the `cargo:` lines of a run's stdout say about its inputs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Directives {
    /// `rerun-if-changed` paths, as printed.
    pub files: Vec<String>,
    /// `rerun-if-env-changed` names.
    pub env: Vec<String>,
    /// The first absolute path another line names outside the package, the target dir and
    /// `CARGO_HOME`'s package sources (a system library found, say).
    pub outside: Option<String>,
}

/// The directives in a build script's `stdout`: lines `cargo:KEY=VALUE` and
/// `cargo::KEY=VALUE`. Paths in values other than `rerun-if-changed`'s are checked against
/// `allowed`.
pub fn directives(stdout: &[u8], allowed: &[PathBuf]) -> Directives {
    let text = String::from_utf8_lossy(stdout);
    let mut d = Directives::default();
    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(rest) = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"))
        else {
            continue;
        };
        let (k, v) = rest.split_once('=').unwrap_or((rest, ""));
        match k {
            "rerun-if-changed" => d.files.push(v.to_string()),
            "rerun-if-env-changed" => d.env.push(v.to_string()),
            _ => {
                if d.outside.is_none() {
                    d.outside = outside_path(v, allowed);
                }
            }
        }
    }
    d
}

/// Whether `t` reads as an absolute path here or on Windows.
fn looks_absolute(t: &str) -> bool {
    let b = t.as_bytes();
    t.starts_with('/')
        || t.starts_with('\\')
        || (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'/' | b'\\'))
}

/// The first absolute path in `value` (split at white space, `=` and what stands between the
/// paths of a list, a leading `-L`, `-I`, `-isystem` or `-F` dropped) under none of `allowed`.
fn outside_path(value: &str, allowed: &[PathBuf]) -> Option<String> {
    let between = |c: char| {
        (c == ';' || (c == ':' && !cfg!(windows)))
            // Part of a dir's own name.
            && !allowed.iter().any(|a| a.to_string_lossy().contains(c))
    };
    for tok in value.split(|c: char| c.is_whitespace() || c == '=' || between(c)) {
        let tok = ["-L", "-I", "-isystem", "-F"]
            .iter()
            .find_map(|f| tok.strip_prefix(f))
            .unwrap_or(tok);
        // `//host/path` of a URL is none.
        if !looks_absolute(tok) || (tok.starts_with("//") && value.contains("://")) {
            continue;
        }
        let p = lexical(Path::new(tok));
        if !allowed.iter().any(|a| p.starts_with(a)) {
            return Some(tok.to_string());
        }
    }
    None
}

/// The dirs a run's printed paths may name: its package, its target dir (its `OUT_DIR` in it)
/// and `CARGO_HOME`'s package sources.
pub fn allowed(p: &Place) -> Vec<PathBuf> {
    let mut v = vec![p.manifest_dir.clone(), p.target.clone()];
    v.extend(p.sources.iter().cloned());
    v
}

/// The manifest of a run that printed `d`: its `rerun-if-changed` paths made absolute
/// (relative ones are the package's) and normalized, and its `rerun-if-env-changed` names.
pub fn manifest(d: &Directives, p: &Place, roots: &Roots) -> DepInfo {
    let mut files = BTreeSet::new();
    for f in &d.files {
        let abs = lexical(&p.manifest_dir.join(f));
        files.insert(PathBuf::from(roots.normalize_path(&abs.to_string_lossy())));
    }
    let names: BTreeSet<&String> = d.env.iter().collect();
    DepInfo {
        files: files.into_iter().collect(),
        env: names.into_iter().map(|n| (n.clone(), None)).collect(),
    }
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

    fn count(&mut self, tag: &str, n: usize) {
        self.bytes(tag, &(n as u64).to_le_bytes());
    }

    fn tag(&mut self, tag: &str) {
        self.bytes(tag, &[]);
    }

    /// `s` split at `roots` ([`Roots::tokens`]).
    fn norm(&mut self, tag: &str, s: &str, roots: &Roots) {
        let tokens = roots.tokens(s.as_bytes());
        self.count(tag, tokens.len());
        for t in tokens {
            match t {
                Token::Lit(b) => self.bytes("lit", &b),
                Token::Target => self.tag("root-out-dir"),
                Token::Src => self.tag("root-target"),
                Token::TargetEscaped => self.tag("root-out-dir-escaped"),
                Token::SrcEscaped => self.tag("root-target-escaped"),
            }
        }
    }

    fn finish(&self) -> Digest {
        *self.0.finalize().as_bytes()
    }
}

/// What a run's pre-key is made of ([`prekey`]).
pub struct PrekeyInputs<'a> {
    /// The script binary's digest.
    pub script: Digest,
    pub env: &'a [(String, String)],
    /// More variables to key, by name (the config's `env_extra`).
    pub env_extra: &'a [String],
    pub roots: &'a Roots,
    /// The identity of the rustc `RUSTC` names (or why it has none).
    pub rustc: String,
    /// The CPU features of this machine ([`crate::toolchain::host_features`]): some scripts
    /// build C for the CPU they run on.
    pub cpu_features: &'a str,
    /// (name, identity) of each host tool ([`HOST_TOOLS`], and the programs the
    /// [`TOOL_VARS`] name).
    pub tools: &'a [(String, String)],
    /// The host's SDK version and OS build ([`key::HostLinkInfo`]).
    pub sdk_version: &'a str,
    pub os_build: &'a str,
}

/// A run's pre-key.
pub fn prekey(i: &PrekeyInputs<'_>) -> Digest {
    let mut h = Feed::new("mmrc.script.pre.v1");
    h.bytes("script", &i.script);
    let vars: BTreeMap<&str, &str> = i
        .env
        .iter()
        .filter(|(k, _)| keyed_var(k) || i.env_extra.contains(k))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    h.count("env", vars.len());
    for (k, v) in vars {
        h.str("env-name", k);
        h.norm("env-value", v, i.roots);
    }
    h.str("rustc", &i.rustc);
    h.str("cpu-features", i.cpu_features);
    h.count("tools", i.tools.len());
    for (name, id) in i.tools {
        h.str("tool", name);
        h.str("tool-id", id);
    }
    h.str("sdk", i.sdk_version);
    h.str("os", i.os_build);
    h.finish()
}

/// Most files a `rerun-if-changed` directory may hold.
const MAX_DIR_FILES: usize = 20_000;

/// A run's full key: `prekey` plus the contents of its manifest's files (a directory: its
/// files' names and contents, recursively), the values of its variables, and the contents of
/// what is in the target dir of the paths [`handed`] to it. A missing file is keyed as missing;
/// a path that can't be resolved or read is an error.
pub fn full_key(
    prekey: &Digest,
    m: &DepInfo,
    env: &[(String, String)],
    hc: &HashCache,
    roots: &Roots,
) -> io::Result<Digest> {
    let mut h = Feed::new("mmrc.script.full.v2");
    h.bytes("prekey", prekey);
    h.count("files", m.files.len());
    for f in &m.files {
        let s = f
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 path"))?;
        let real = roots
            .resolve(s)
            .filter(|r| r.is_absolute())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, s.to_string()))?;
        h.str("file", s);
        hash_input(&mut h, &real, hc, None)?;
    }
    let names: BTreeSet<&str> = m.env.iter().map(|(k, _)| k.as_str()).collect();
    h.count("env", names.len());
    for n in names {
        h.str("env-name", n);
        match lookup(env, n) {
            Some(v) => h.norm("env-value", v, roots),
            None => h.tag("env-unset"),
        }
    }
    if let Some(target) = &roots.src {
        for p in handed(env, target).iter().filter(|p| p.starts_with(target)) {
            h.norm("handed", &p.to_string_lossy(), roots);
            hash_input(&mut h, p, hc, Some(roots))?;
        }
    }
    Ok(h.finish())
}

/// Largest file of another script's looked at for paths to normalize.
const MAX_BUILT_TEXT: u64 = 4 << 20;

/// The digest of the file at `p`; with `roots`, a text file's by its text with the target dir
/// taken out ([`Roots::normalize_text_bytes`]), as in a `.pc` file that names where it is.
fn hash_contents(p: &Path, hc: &HashCache, roots: Option<&Roots>) -> io::Result<Digest> {
    if let Some(roots) = roots
        && std::fs::metadata(p)?.len() <= MAX_BUILT_TEXT
    {
        let b = std::fs::read(p)?;
        if is_text(&b) {
            let mut h = Feed::new("mmrc.script.built-text.v1");
            h.bytes("text", &roots.normalize_text_bytes(&b));
            return Ok(h.finish());
        }
    }
    hc.hash_file(p)
}

/// Feed the file or directory at `p` into `h`, its files as [`hash_contents`] has them.
fn hash_input(h: &mut Feed, p: &Path, hc: &HashCache, roots: Option<&Roots>) -> io::Result<()> {
    let m = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            h.tag("missing");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if !m.is_dir() {
        h.bytes("file-hash", &hash_contents(p, hc, roots)?);
        return Ok(());
    }
    h.tag("dir");
    let mut stack = vec![p.to_path_buf()];
    let mut files = BTreeMap::new();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let path = e.path();
            let rel = path
                .strip_prefix(p)
                .map_err(io::Error::other)?
                .to_str()
                // Two such names could read alike.
                .ok_or_else(|| io::Error::other("a file name that is not UTF-8"))?
                .to_owned();
            if std::fs::metadata(&path)?.is_dir() {
                if e.file_type()?.is_symlink() && links_above(&path, p)? {
                    return Err(io::Error::other("a link to a directory it is in"));
                }
                files.insert(rel, None);
                stack.push(path);
            } else {
                files.insert(rel, Some(path));
            }
            if files.len() > MAX_DIR_FILES {
                return Err(io::Error::other("directory too large"));
            }
        }
    }
    h.count("entries", files.len());
    for (rel, path) in files {
        h.str("entry", &rel);
        match path {
            Some(path) => h.bytes("entry-hash", &hash_contents(&path, hc, roots)?),
            None => h.tag("entry-dir"),
        }
    }
    Ok(())
}

/// Whether the dir that the link `link` names is one the walk from `top` came through to it: it
/// would go round until [`MAX_DIR_FILES`].
pub(crate) fn links_above(link: &Path, top: &Path) -> io::Result<bool> {
    let to = link.canonicalize()?;
    for d in link.ancestors().skip(1).take_while(|d| d.starts_with(top)) {
        if d.canonicalize()? == to {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The key a run is stored under in state `kind` of full key `fk`.
fn state_key(kind: &str, fk: &Digest) -> Digest {
    let mut h = Feed::new("mmrc.script.state.v1");
    h.str("kind", kind);
    h.bytes("full", fk);
    h.finish()
}

/// Where the first run of full key `fk` is stored.
pub fn candidate_key(fk: &Digest) -> Digest {
    state_key("candidate", fk)
}

/// Where a verified run of full key `fk` is stored: what lookups restore.
pub fn trusted_key(fk: &Digest) -> Digest {
    state_key("trusted", fk)
}

/// Where full key `fk` is marked to run from then on (an entry without outputs).
pub fn refused_key(fk: &Digest) -> Digest {
    state_key("refused", fk)
}

/// The digest of the `OUT_DIR` a run was made in.
pub fn made_in(out_dir: &Path) -> Digest {
    let mut h = Feed::new("mmrc.script.out-dir.v1");
    h.bytes("path", out_dir.as_os_str().as_encoded_bytes());
    h.finish()
}

/// What a stored run keeps beside its outputs, in its entry's stderr ([`encode_meta`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// The outputs stored normalized ([`Roots::normalize_bytes`]), by stored path.
    pub text: Vec<String>,
    /// Every directory under the `OUT_DIR`, by stored path.
    pub dirs: Vec<String>,
    /// [`made_in`] of the run's `OUT_DIR`.
    pub made_in: Digest,
    /// `<name> <version>` of the package.
    pub package: String,
    /// For a refused key: why it runs.
    pub why: Option<String>,
}

/// First byte of an encoded [`Meta`].
const META_FORMAT: u8 = 0xb5;

/// `m` as an entry's stderr.
pub fn encode_meta(m: &Meta) -> Vec<u8> {
    let mut v = vec![META_FORMAT];
    v.extend(postcard::to_allocvec(m).unwrap_or_default());
    v
}

/// The [`Meta`] in an entry's stderr; `None` for an entry that is not a stored run.
pub fn decode_meta(b: &[u8]) -> Option<Meta> {
    let (&f, rest) = b.split_first()?;
    if f != META_FORMAT {
        return None;
    }
    postcard::from_bytes(rest).ok()
}

/// What two runs must share to be the same result: every output (path, contents, mode), the
/// stdout, which outputs are normalized and the directories.
pub fn fingerprint(e: &Entry, m: &Meta) -> Digest {
    let mut h = Feed::new("mmrc.script.result.v1");
    let outputs: BTreeMap<&str, (&Digest, bool)> = e
        .outputs
        .iter()
        .map(|o| (o.path.as_str(), (&o.digest, o.exec)))
        .collect();
    h.count("outputs", outputs.len());
    for (p, (d, exec)) in outputs {
        h.str("path", p);
        h.bytes("digest", d);
        h.bytes("exec", &[exec as u8]);
    }
    h.bytes("stdout", &e.stdout);
    let text: BTreeSet<&String> = m.text.iter().collect();
    h.count("text", text.len());
    for t in text {
        h.str("text", t);
    }
    let dirs: BTreeSet<&String> = m.dirs.iter().collect();
    h.count("dirs", dirs.len());
    for d in dirs {
        h.str("dir", d);
    }
    h.finish()
}

/// Whether text `b` still names one of `needles` outside the roots [`Roots::text_tokens`] takes
/// out of it.
pub fn names_root(b: &[u8], roots: &Roots, needles: &[Vec<u8>]) -> bool {
    roots.text_tokens(b).iter().any(|t| match t {
        Token::Lit(l) => needles
            .iter()
            .any(|n| !n.is_empty() && l.windows(n.len()).any(|w| w == n.as_slice())),
        _ => false,
    })
}

/// Whether `b` is text that can be normalized: UTF-8 without NUL bytes.
pub fn is_text(b: &[u8]) -> bool {
    !b.contains(&0) && std::str::from_utf8(b).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A target dir with an `OUT_DIR` in it, and an environment naming a package `dir`.
    fn world(dir: &Path) -> (tempfile::TempDir, Vec<(String, String)>) {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("target");
        let out = target.join("debug/build/p-0123/out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(target.join("CACHEDIR.TAG"), b"").unwrap();
        let home = t.path().join("home");
        let e = env(&[
            ("HOME", &home.to_string_lossy()),
            ("CARGO_HOME", &t.path().join("ch").to_string_lossy()),
            (
                "CARGO_MANIFEST_DIR",
                &t.path().join("ch").join(dir).to_string_lossy(),
            ),
            ("OUT_DIR", &out.to_string_lossy()),
        ]);
        (t, e)
    }

    #[test]
    fn registry_and_git_packages_only() {
        let (t, e) = world(Path::new("registry/src/index.crates.io-1/p-1.0.0"));
        let p = place(&e).unwrap();
        assert_eq!(p.target, t.path().join("target"));
        assert_eq!(p.out_dir, t.path().join("target/debug/build/p-0123/out"));
        assert!(place(&world(Path::new("git/checkouts/p-1/abc")).1).is_some());
        // A path package, and the sources dir itself.
        assert!(place(&world(Path::new("work/p")).1).is_none());
        assert!(place(&world(Path::new("registry/src")).1).is_none());
        // No target dir around the `OUT_DIR`.
        let mut e = e.clone();
        e.push((
            "OUT_DIR".into(),
            t.path().join("elsewhere").display().to_string(),
        ));
        assert!(place(&e).is_none());
    }

    /// The names the `cc` crate gives the compiler of a target are found among others.
    #[test]
    fn c_tools_for_another_platform_are_known_by_name() {
        for (target, name) in [
            ("aarch64-unknown-linux-gnu", "aarch64-linux-gnu-gcc"),
            ("aarch64-unknown-linux-gnu", "aarch64-linux-gnu-g++"),
            ("aarch64-unknown-linux-gnu", "aarch64-linux-gnu-ar"),
            ("aarch64-linux-android", "aarch64-linux-android21-clang"),
            (
                "armv7-linux-androideabi",
                "armv7a-linux-androideabi16-clang++",
            ),
            ("thumbv7em-none-eabihf", "arm-none-eabi-gcc"),
            ("i686-unknown-linux-gnu", "x86_64-linux-gnu-gcc"),
            ("i686-unknown-netbsd", "i486--netbsdelf-gcc"),
            ("x86_64-pc-windows-gnu", "x86_64-w64-mingw32-gcc"),
            ("x86_64-unknown-helenos", "amd64-helenos-gcc"),
            ("x86_64-unknown-linux-musl", "musl-gcc"),
            ("riscv32imc-unknown-none-elf", "riscv64-unknown-elf-gcc"),
            ("powerpc-unknown-helenos", "ppc-helenos-gcc"),
            ("s390x-unknown-linux-gnu", "s390x-linux-gnu-gcc"),
            ("aarch64-unknown-nto-qnx710", "ntoaarch64-ar"),
            ("aarch64-unknown-nto-qnx710", "qcc"),
            ("wasm32-unknown-emscripten", "emcc"),
        ] {
            assert!(cross_tool(name, target), "{name} for {target}");
        }
        for (target, name) in [
            ("aarch64-unknown-linux-gnu", "x86_64-linux-gnu-gcc"),
            ("aarch64-unknown-linux-gnu", "arm-none-eabi-gcc"),
            ("aarch64-unknown-linux-gnu", "musl-gcc"),
            ("aarch64-unknown-linux-gnu", "gcc"),
            ("aarch64-unknown-linux-gnu", "gcc-ar"),
            ("aarch64-unknown-linux-gnu", "aarch64-linux-gnu-objdump"),
            ("x86_64-unknown-linux-gnu", "emcc"),
        ] {
            assert!(!cross_tool(name, target), "{name} for {target}");
        }
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            (pairs.iter())
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let (mac, ios) = ("aarch64-apple-darwin", "aarch64-apple-ios");
        let linux = "aarch64-unknown-linux-gnu";
        let of = |t: &str, h: &str| cross_target(&env(&[("TARGET", t), ("HOST", h)])).is_some();
        assert!(of(linux, mac) && !of(linux, linux) && !of(ios, mac));
        let named = prefixed_tools(&env(&[
            ("CROSS_COMPILE", "arm-x-"),
            ("RUSTC_LINKER", "/opt/t/bin/arm-y-gcc"),
        ]));
        for t in ["arm-x-gcc", "arm-x-ar", "/opt/t/bin/arm-y-g++"] {
            assert!(named.iter().any(|n| n == t), "{t}: {named:?}");
        }
        assert!(prefixed_tools(&env(&[("RUSTC_LINKER", "rust-lld")])).is_empty());
    }

    #[test]
    fn keyed_variables() {
        for k in [
            "TARGET",
            "CARGO_CFG_TARGET_OS",
            "CARGO_FEATURE_STD",
            "DEP_Z_INCLUDE",
            "CC",
            "CC_aarch64-apple-darwin",
            "CC_aarch64_apple_darwin",
            "HOST_CFLAGS",
            "TARGET_AR",
            "CXXFLAGS_x86_64-unknown-linux-gnu",
            "MACOSX_DEPLOYMENT_TARGET",
            "CMAKE_GENERATOR",
            "PKG_CONFIG_PATH",
            "PROTOC",
            "CUDA_PATH",
            "ANDROID_NDK_ROOT",
            "WASI_SDK_PATH",
            "CROSS_COMPILE",
            "CPATH",
            "C_INCLUDE_PATH",
            "CPLUS_INCLUDE_PATH",
            "OBJC_INCLUDE_PATH",
            "LIBRARY_PATH",
            "INCLUDE",
            "LIB",
            "NIX_CFLAGS_COMPILE",
            "NIX_LDFLAGS",
        ] {
            assert!(keyed_var(k), "{k}");
        }
        for k in [
            "NUM_JOBS",
            "MAKEFLAGS",
            "CARGO_MAKEFLAGS",
            "MMRC_GRANT",
            "PATH",
            "HOME",
            "RUSTC",
            "CARGO_TARGET_DIR",
            "CCACHE_DIR",
            "LD_LIBRARY_PATH",
            "TERM",
            "NIX_BUILD_TOP",
            "NIX_BUILD_CORES",
            "NIX_LOG_FD",
        ] {
            assert!(!keyed_var(k), "{k}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn directives_read_both_syntaxes() {
        let allowed = vec![PathBuf::from("/t"), PathBuf::from("/pkg")];
        let d = directives(
            b"cargo:rerun-if-changed=build.rs\ncargo::rerun-if-env-changed=FOO\r\n\
              noise\ncargo:rustc-link-search=native=/t/debug/build/p/out\n\
              cargo:rustc-link-lib=static=z\ncargo::metadata=include=/pkg/inc\n",
            &allowed,
        );
        assert_eq!(d.files, ["build.rs"]);
        assert_eq!(d.env, ["FOO"]);
        assert_eq!(d.outside, None);
        for line in [
            "cargo:rustc-link-search=native=/opt/lib",
            "cargo:rustc-flags=-L/usr/local/lib",
            "cargo:include=/usr/include",
            "cargo::rustc-env=X=/etc/x",
            "cargo:rustc-link-search=C:\\libs",
            "cargo:include=/t/debug/build/p/out;/usr/include",
            "cargo:include=/pkg/inc:/usr/include",
            "cargo:cflags=-isystem/usr/include -F/Library/Frameworks",
        ] {
            let d = directives(line.as_bytes(), &allowed);
            assert!(d.outside.is_some(), "{line}");
        }
        let inside = "cargo:include=/t/a;/pkg/b\ncargo:rustc-env=HOME_PAGE=https://example.com/a\n";
        assert_eq!(directives(inside.as_bytes(), &allowed).outside, None);
        // A checkout with such a character in its name.
        let odd = [PathBuf::from("/w/a;b")];
        assert_eq!(directives(b"cargo:root=/w/a;b/t", &odd).outside, None);
        // A `rerun-if-changed` path anywhere is an input, not a reason to refuse.
        assert_eq!(
            directives(b"cargo:rerun-if-changed=/usr/include/z.h", &allowed).outside,
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_paths_absolute_and_normalized() {
        let (t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let p = place(&e).unwrap();
        let r = roots(&p, &e);
        let d = Directives {
            files: vec![
                "build.rs".into(),
                format!("{}/gen.h", p.out_dir.display()),
                "build.rs".into(),
            ],
            env: vec!["B".into(), "A".into(), "B".into()],
            outside: None,
        };
        let m = manifest(&d, &p, &r);
        let pkg = t.path().join("ch/registry/src/i/p-1.0.0/build.rs");
        let mut want = vec![
            PathBuf::from(format!("{}/gen.h", key::TARGET_PLACEHOLDER)),
            pkg,
        ];
        want.sort();
        assert_eq!(m.files, want);
        assert_eq!(m.env, [("A".into(), None), ("B".into(), None)]);
    }

    /// The pre-key leaves out the `OUT_DIR` and target dir paths and unkeyed variables, and
    /// changes with a keyed one.
    #[test]
    fn prekey_moves_with_the_target_dir() {
        let (_t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let (_u, f) = world(Path::new("registry/src/i/p-1.0.0"));
        let key_on = |e: &[(String, String)], cpu_features: &str, extra: &[String]| {
            let p = place(e).unwrap();
            let r = roots(&p, e);
            prekey(&PrekeyInputs {
                script: [1; 32],
                env: e,
                env_extra: extra,
                roots: &r,
                rustc: "1.0".into(),
                cpu_features,
                tools: &[],
                sdk_version: "",
                os_build: "",
            })
        };
        let key_of = |e: &[(String, String)]| key_on(e, "adx", &[]);
        let with = |e: &[(String, String)], k: &str, v: &str| {
            let mut e = e.to_vec();
            e.push((k.into(), v.into()));
            e
        };
        // Same package path (one CARGO_HOME), another target dir.
        let mut f = f.clone();
        f.retain(|(k, _)| k == "OUT_DIR");
        let mut g = e.clone();
        g.retain(|(k, _)| k != "OUT_DIR");
        g.extend(f);
        assert_eq!(key_of(&e), key_of(&g));
        assert_eq!(key_of(&e), key_of(&with(&e, "NUM_JOBS", "9")));
        assert_ne!(key_of(&e), key_of(&with(&e, "CARGO_FEATURE_X", "1")));
        // A machine whose CPU lacks a feature, and a variable of the config's.
        assert_ne!(key_of(&e), key_on(&e, "", &[]));
        let (extra, mine) = (["MINE".to_string()], with(&e, "MINE", "1"));
        assert_eq!(key_of(&e), key_of(&mine));
        assert_ne!(key_on(&e, "adx", &extra), key_on(&mine, "adx", &extra));
        let dep = |e: &[(String, String)]| {
            let out = lookup(e, "OUT_DIR").unwrap().to_string();
            let t = key::target_root(Path::new(&out)).unwrap();
            with(
                e,
                "DEP_Z_ROOT",
                &format!("{}/debug/build/z/out", t.display()),
            )
        };
        assert_eq!(key_of(&dep(&e)), key_of(&dep(&g)));
    }

    #[test]
    fn full_key_reads_files_dirs_and_env() {
        let (t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let p = place(&e).unwrap();
        let r = roots(&p, &e);
        let pkg = &p.manifest_dir;
        std::fs::create_dir_all(pkg.join("inc/sub")).unwrap();
        std::fs::write(pkg.join("inc/sub/a.h"), "a").unwrap();
        let d = Directives {
            files: vec!["inc".into(), "missing.h".into()],
            env: vec!["V".into()],
            outside: None,
        };
        let m = manifest(&d, &p, &r);
        let hc = HashCache::new();
        let fk = |e: &[(String, String)]| full_key(&[0; 32], &m, e, &hc, &r).unwrap();
        let a = fk(&e);
        let mut e2 = e.clone();
        e2.push(("V".into(), "1".into()));
        assert_ne!(a, fk(&e2));
        std::fs::write(pkg.join("inc/sub/b.h"), "b").unwrap();
        let b = fk(&e);
        assert_ne!(a, b);
        std::fs::write(pkg.join("missing.h"), "").unwrap();
        assert_ne!(b, fk(&e));
        drop(t);
    }

    /// What another package's build script built and handed over is keyed by its contents, alike in
    /// two target dirs; a run handed a path outside the target dir and `CARGO_HOME` is not stored.
    #[test]
    fn what_other_scripts_hand_over_is_keyed() {
        let (t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let (u, _) = world(Path::new("registry/src/i/p-1.0.0"));
        let none = DepInfo::default();
        // The run `e` in the target dir of `w`, whose `z` built its headers there.
        let run_in = |w: &tempfile::TempDir, value: &dyn Fn(&str) -> String| {
            let target = w.path().join("target");
            let inc = target.join("debug/build/z-1/out/include");
            std::fs::create_dir_all(&inc).unwrap();
            std::fs::write(inc.join("z.pc"), format!("prefix={}\n", target.display())).unwrap();
            let mut e = e.clone();
            e.retain(|(k, _)| k != "OUT_DIR");
            let out = target.join("debug/build/p-0123/out");
            e.push(("OUT_DIR".into(), out.display().to_string()));
            e.push(("DEP_Z_INCLUDE".into(), value(&inc.display().to_string())));
            (inc, e)
        };
        let key = |e: &[(String, String)]| {
            let p = place(e)?;
            Some(full_key(&[0; 32], &none, e, &HashCache::new(), &roots(&p, e)).unwrap())
        };
        for value in [|i: &str| i.to_string(), |i: &str| format!("-DX=1 -I{i}")] {
            let (inc, a) = run_in(&t, &value);
            let (other, b) = run_in(&u, &value);
            for i in [&inc, &other] {
                std::fs::write(i.join("z.h"), "#define FOO 1\n").unwrap();
            }
            let first = key(&a).unwrap();
            assert_eq!(first, key(&b).unwrap());
            std::fs::write(inc.join("z.h"), "#define FOO 22\n").unwrap();
            assert_ne!(key(&a).unwrap(), first);
        }
        let given = |v: &str| {
            let mut e = e.clone();
            e.push(("DEP_Z_X".into(), v.into()));
            place(&e).is_some()
        };
        let pkg = lookup(&e, "CARGO_MANIFEST_DIR").unwrap();
        assert!(given("1.3.1") && given("https://example.com/z") && given(pkg));
        for v in ["/usr/include", "-lz -L/opt/z/lib", "/usr/include;/opt/z"] {
            assert!(!given(v), "{v}");
        }
        assert!(!given(&format!(
            "{}/../z",
            t.path().join("target").display()
        )));
    }

    /// A dir with links to dirs around it has no key, told at the first such link; one with a
    /// link to another dir has.
    #[cfg(unix)]
    #[test]
    fn a_dir_that_links_to_itself_is_not_walked_round() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("top");
        for s in ["a", "b"] {
            std::fs::create_dir_all(top.join(s)).unwrap();
        }
        std::fs::write(top.join("b/x.h"), "x").unwrap();
        let key = || {
            let mut h = Feed::new("test");
            hash_input(&mut h, &top, &HashCache::new(), None)
                .map(|()| h.finish())
                .map_err(|e| e.to_string())
        };
        let plain = key().unwrap();
        symlink("../b", top.join("a/b")).unwrap();
        assert_ne!(key().unwrap(), plain);
        let round = Err("a link to a directory it is in".to_string());
        // Two that lead to each other, then two to the dir above the one walked.
        symlink("../a", top.join("b/a")).unwrap();
        assert_eq!(key(), round);
        std::fs::remove_file(top.join("b/a")).unwrap();
        for l in ["a/up", "b/up"] {
            symlink(d.path(), top.join(l)).unwrap();
        }
        assert_eq!(key(), round);
    }

    #[test]
    fn meta_round_trips_and_marks_its_entries() {
        let m = Meta {
            text: vec!["@MMRC_TARGET@/a.rs".into()],
            dirs: vec!["@MMRC_TARGET@/d".into()],
            made_in: [3; 32],
            package: "p 1.0.0".into(),
            why: None,
        };
        assert_eq!(decode_meta(&encode_meta(&m)), Some(m));
        assert_eq!(decode_meta(b""), None);
        assert_eq!(decode_meta(b"warning: x"), None);
        let keys = [
            candidate_key(&[1; 32]),
            trusted_key(&[1; 32]),
            refused_key(&[1; 32]),
        ];
        assert_ne!(keys[0], keys[1]);
        assert_ne!(keys[1], keys[2]);
    }

    #[cfg(unix)]
    #[test]
    fn text_names_root_only_outside_the_roots() {
        let (_t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let p = place(&e).unwrap();
        let r = roots(&p, &e);
        let needles = r.needles();
        let ok = format!("include!(\"{}/x.rs\");", p.out_dir.display());
        assert!(!names_root(ok.as_bytes(), &r, &needles));
        let bad = format!("file://{}/x.rs", p.out_dir.display());
        assert!(names_root(bad.as_bytes(), &r, &needles));
        assert!(is_text(b"fn main() {}\n"));
        assert!(!is_text(b"\x7fELF\0"));
    }

    /// A line ending in the `OUT_DIR` (as `cc` prints its link search path) replays as the
    /// `OUT_DIR` of the run it is restored into, also one beside it in the same target dir.
    #[test]
    fn out_dir_at_line_end_replays_as_the_new_out_dir() {
        let (_t, e) = world(Path::new("registry/src/i/p-1.0.0"));
        let p = place(&e).unwrap();
        let r = roots(&p, &e);
        let o = p.out_dir.display();
        let printed = format!(
            "cargo:rustc-link-lib=static=x\ncargo:rustc-link-search=native={o}\nsrc \"{o}\" {o}"
        );
        assert!(!names_root(printed.as_bytes(), &r, &r.needles()));
        let stored = r.normalize_text_bytes(printed.as_bytes());
        let other = p.target.join("debug/build/p-4567/out");
        let replay = Roots {
            target: Some(other.clone()),
            target_spelling: None,
            ..r.clone()
        };
        let n = other.display();
        assert_eq!(
            String::from_utf8(replay.denormalize_bytes(&stored)).unwrap(),
            format!(
                "cargo:rustc-link-lib=static=x\ncargo:rustc-link-search=native={n}\nsrc \"{n}\" {n}"
            ),
        );
        // A longer name that starts with the `OUT_DIR` is another path.
        let longer = format!("{o}2\n");
        assert!(!r.text_tokens(longer.as_bytes()).contains(&Token::Target));
    }
}
