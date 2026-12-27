//! Fetch only when needed, build offline: before a pooled
//! `mmrc cargo` build, cargo's own offline resolution ([`resolves_offline`]) says whether
//! everything the build needs is already downloaded. If not, `cargo fetch --locked` runs under a
//! mmrc-wide lock. Either way the build then runs with `--offline` inserted after the
//! subcommand (an argument, so nested cargo runs never inherit it). A failed fetch (say, a
//! manifest edit that needs a lock update) means the build runs online: never-break
//! beats speed. It is remembered for a while ([`FETCH_FAILED_FOR`]), so runs right after it
//! build online at once. The pre-check and the fetch take the run's toolchain, `--config` and
//! `-Z` options and start dir, so they resolve as the build will. The build runs exactly once,
//! and every decision is an exit status.
//!
//! A pooled run whose [`Net`] is offline gets its own `CARGO_HOME` overlay
//! ([`overlay`]) when everything its `Cargo.lock` names is already extracted, so concurrent
//! builds never wait on one another's package-cache lock. The overlay links the real
//! `CARGO_HOME`'s index, crate files, git dir and config, and each locked package's extracted
//! dir, but has its own `registry/src` dirs and lock files: a cargo that decided to extract
//! again would replace a link in the overlay, never the shared tree. Fail-closed: any doubt (a
//! cargo version not tested, a package not extracted, an unreadable lock file) means
//! the real `CARGO_HOME`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use toml::Table;

/// Build-like cargo subcommands (with their aliases): only these fetch and go offline.
const BUILD_LIKE: &[&str] = &[
    "build", "b", "check", "c", "test", "t", "bench", "run", "r", "clippy", "doc", "d", "rustc",
    "rustdoc", "fix",
];

/// Cargo's global options that take a separate value (`-C dir build`).
pub(crate) const GLOBAL_WITH_VALUE: &[&str] = &[
    "-C",
    "--directory",
    "--config",
    "-Z",
    "--color",
    "--explain",
];

/// How a pooled cargo run reaches the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Net {
    /// Not build-like, the user chose online (or left `net.offline` to cargo), cargo can't
    /// resolve offline even after a fetch, or the run builds std, whose dependencies the
    /// pre-check does not see: cargo runs as the user asked.
    Online,
    /// The user chose offline (`--offline`, `--frozen`, `--config net.offline=true`,
    /// `CARGO_NET_OFFLINE=true`); mmrc adds nothing.
    UserOffline,
    /// Cargo resolves offline (after a fetch, if one was needed): the run gets `--offline` after
    /// the subcommand.
    Fetched,
}

impl Net {
    /// Whether the run builds offline (these runs use the `CARGO_HOME` overlay).
    pub fn offline(self) -> bool {
        self != Net::Online
    }
}

/// The process environment, for the `getenv` parameters.
pub fn env(k: &str) -> Option<OsString> {
    std::env::var_os(k)
}

/// The `CARGO_HOME` cargo uses: `$CARGO_HOME` (relative to the cwd if relative), else
/// `$HOME/.cargo`.
pub fn real_cargo_home(getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    real_cargo_home_in(&std::env::current_dir().unwrap_or_default(), getenv)
}

/// [`real_cargo_home`] of a cargo that runs in `dir` ([`crate::pool::run_dir`]): with `-C dir`,
/// cargo reads a relative `$CARGO_HOME` there.
pub(crate) fn real_cargo_home_in(dir: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    match getenv("CARGO_HOME").filter(|v| !v.is_empty()) {
        Some(h) => dir.join(h),
        None => (crate::fsutil::cargos_home(getenv).unwrap_or_default()).join(".cargo"),
    }
}

/// Decide how a pooled run reaches the network, fetching if needed. `ws_root` is only computed
/// for build-like runs where the user made no choice.
pub fn net(
    args: &[OsString],
    getenv: &dyn Fn(&str) -> Option<OsString>,
    ws_root: impl FnOnce() -> PathBuf,
    cargo: &OsStr,
    state_dir: &Path,
) -> Net {
    if !build_like(args) {
        return Net::Online;
    }
    match user_net(args, getenv) {
        Some(true) => Net::UserOffline,
        Some(false) => Net::Online,
        None if builds_std(args, getenv) => Net::Online,
        None => ensure_fetched(&ws_root(), cargo, state_dir, args),
    }
}

/// Whether the run `args` builds the standard library ([`crate::cargo_config::builds_std`]).
fn builds_std(args: &[OsString], getenv: &dyn Fn(&str) -> Option<OsString>) -> bool {
    crate::cargo_config::builds_std(args, &crate::pool::run_dir(args), getenv)
}

/// The cargo subcommand and its index: the first argument that is not an option (or an
/// option's value, or a `+toolchain`).
pub(crate) fn subcommand(args: &[OsString]) -> Option<(usize, &str)> {
    let mut i = 0;
    while i < args.len() {
        let s = args[i].to_str()?;
        if s == "--" {
            return None;
        }
        if s.starts_with('+') {
        } else if s.starts_with('-') {
            if GLOBAL_WITH_VALUE.contains(&s) {
                i += 1;
            }
        } else {
            return Some((i, s));
        }
        i += 1;
    }
    None
}

/// Whether the `cargo run` option `s` takes the argument after it as its value (`-p app`, and
/// `-qp app`; not `-papp` or `--bin=app`).
fn run_takes_next(s: &str) -> bool {
    const LONG: &[&str] = &[
        "--artifact-dir",
        "--bin",
        "--color",
        "--config",
        "--example",
        "--features",
        "--jobs",
        "--lockfile-path",
        "--manifest-path",
        "--message-format",
        "--package",
        "--profile",
        "--target",
        "--target-dir",
    ];
    if s.starts_with("--") {
        return LONG.contains(&s);
    }
    let short = &s[1..];
    short.find(['F', 'Z', 'j', 'm', 'p']) == Some(short.len().wrapping_sub(1))
}

/// The arguments of `args` that are cargo's own: those before a `--`, and of `cargo run` those
/// before the first that is no option, which with all behind it is the program's
/// (`cargo run serve --target x`).
pub(crate) fn own(args: &[OsString]) -> &[OsString] {
    let args = &args[..args.iter().position(|a| a == "--").unwrap_or(args.len())];
    let Some((sub, "run" | "r")) = subcommand(args) else {
        return args;
    };
    let option = |a: &OsString| a.as_encoded_bytes().starts_with(b"-");
    let mut i = sub + 1;
    while i < args.len() && option(&args[i]) {
        let value = args[i].to_str().is_some_and(run_takes_next)
            && args.get(i + 1).is_some_and(|v| !option(v));
        i += 1 + usize::from(value);
    }
    &args[..i]
}

/// Whether the cargo subcommand is build-like.
pub fn build_like(args: &[OsString]) -> bool {
    subcommand(args).is_some_and(|(_, s)| BUILD_LIKE.contains(&s))
}

/// The place right after the subcommand of `args`, one of cargo's own, if a `--config` follows
/// it. (`cargo clippy` is a program of its own, which takes those behind it for its cargo.)
pub(crate) fn config_after_subcommand(args: &[OsString]) -> Option<usize> {
    let (i, name) = subcommand(args)?;
    let cargos = name != "clippy" && BUILD_LIKE.contains(&name);
    let after = own(args).get(i + 1..)?;
    let config = |a: &OsString| a == "--config" || a.as_encoded_bytes().starts_with(b"--config=");
    ((cargos || name == "package" || name == "publish") && after.iter().any(config))
        .then_some(i + 1)
}

/// `args` with `--offline` right after the subcommand.
pub fn with_offline(args: &[OsString]) -> Vec<OsString> {
    let mut v = args.to_vec();
    if let Some((i, _)) = subcommand(args) {
        v.insert(i + 1, "--offline".into());
    }
    v
}

/// The user's own network choice: `Some(true)` offline (`--offline`/`--frozen` among cargo's
/// arguments, else `net.offline`, [`crate::cargo_config::net_offline`]), `Some(false)` online or
/// left to cargo, `None` no choice. Either choice means mmrc adds nothing.
pub fn user_net(args: &[OsString], getenv: &dyn Fn(&str) -> Option<OsString>) -> Option<bool> {
    if own(args)
        .iter()
        .any(|a| a == "--offline" || a == "--frozen")
    {
        return Some(true);
    }
    // The checks here read the `Cargo.lock` beside the manifest.
    let elsewhere = |a: &OsString| a.as_encoded_bytes().starts_with(b"--lockfile-path");
    if own(args).iter().any(elsewhere) {
        return Some(false);
    }
    crate::cargo_config::net_offline(args, &crate::pool::run_dir(args), getenv)
}

/// The state dir's dir of failed fetches remembered ([`FETCH_FAILED_FOR`]).
pub const FETCH_FAILED_DIR: &str = "fetch-failed";

/// How long a failed fetch is remembered.
pub const FETCH_FAILED_FOR: std::time::Duration = std::time::Duration::from_secs(300);

/// Longest wait for another run's fetch: one that hangs (a dead network, a credential prompt)
/// holds up the runs behind it no longer.
const FETCH_LOCK_MAX: std::time::Duration = std::time::Duration::from_secs(600);

/// Take the mmrc-wide `<state_dir>/fetch.lock`, waiting up to `max` for it.
fn fetch_lock(state_dir: &Path, max: std::time::Duration) -> Option<File> {
    crate::config::create_state_dir(state_dir).ok()?;
    let path = state_dir.join("fetch.lock");
    let open = |_| crate::pool::open_lock(&path);
    match crate::pool::lock_first_free(1, 0, &open, max, &mut |_| {}, Some(max)).ok()? {
        crate::pool::Wait::Got(_, lock) => Some(lock),
        crate::pool::Wait::GaveUp => {
            eprintln!(
                "mmrc: another build has been fetching for {} min. Building online",
                max.as_secs() / 60
            );
            None
        }
    }
}

/// The run `args`' leading `+toolchain`, if any (rustup reads it only there).
fn toolchain_arg(args: &[OsString]) -> Option<&OsString> {
    args.first()
        .filter(|a| a.as_encoded_bytes().starts_with(b"+"))
}

/// The run `args`' options that change how cargo resolves: every `--config` and `-Z`
/// (`--config V`, `--config=V`, `-Z V`, `-ZV`) among cargo's arguments, as given and in order.
/// A `--config` naming a file (one that sets `net.offline`, say) is cargo's to read, as in the
/// build.
fn resolution_options(args: &[OsString]) -> Vec<&OsString> {
    let mut out = Vec::new();
    let mut it = own(args).iter();
    while let Some(a) = it.next() {
        let b = a.as_encoded_bytes();
        if a == "--config" || a == "-Z" {
            out.push(a);
            out.extend(it.next());
        } else if b.starts_with(b"--config=") || b.starts_with(b"-Z") {
            out.push(a);
        }
    }
    out
}

/// `cargo [+toolchain] <sub> <options> --manifest-path <ws_root>/Cargo.toml` for the run
/// `args`: its toolchain and [`resolution_options`], run in the dir the run starts in (the cwd,
/// or `-C dir`), so cargo reads the config files the build will (those between a member dir and
/// the workspace root too).
fn cargo_at(cargo: &OsStr, sub: &[&str], ws_root: &Path, args: &[OsString]) -> Command {
    let mut c = Command::new(cargo);
    c.args(toolchain_arg(args))
        .args(sub)
        .args(resolution_options(args))
        .arg("--manifest-path")
        .arg(ws_root.join("Cargo.toml"))
        .current_dir(crate::pool::run_dir(args))
        // The pool reads an empty CARGO_TARGET_DIR as unset; cargo rejects it. Neither the
        // resolve nor the fetch needs one.
        .env_remove("CARGO_TARGET_DIR");
    c
}

/// `cargo metadata --offline --locked --all-features --format-version 1 --manifest-path
/// <ws_root>/Cargo.toml` for the run `args` ([`cargo_at`]), stdout and stderr to null. True
/// iff it exits 0: cargo's own resolution, with every feature on and for every target, found
/// the index cache, every crate file and every git checkout. That is what `cargo fetch`
/// downloads, a superset of what any `--features` the user passes needs (a default-features
/// resolve misses optional dependencies). Nothing is parsed.
pub fn resolves_offline(ws_root: &Path, cargo: &OsStr, args: &[OsString]) -> bool {
    resolves_offline_in(ws_root, cargo, args, None)
}

/// [`resolves_offline`] with `CARGO_HOME` = `home` when given (an overlay, whose lock files
/// are its own, so the pre-check never waits on the real `.package-cache`).
fn resolves_offline_in(
    ws_root: &Path,
    cargo: &OsStr,
    args: &[OsString],
    home: Option<&Path>,
) -> bool {
    let mut c = cargo_at(
        cargo,
        &[
            "metadata",
            "--offline",
            "--locked",
            "--all-features",
            "--format-version",
            "1",
        ],
        ws_root,
        args,
    );
    if let Some(h) = home {
        c.env("CARGO_HOME", h);
    }
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run `cargo fetch --locked --manifest-path <root>/Cargo.toml` for the run `args`
/// ([`cargo_at`]), its output on stderr.
fn run_fetch(ws_root: &Path, cargo: &OsStr, args: &[OsString]) -> bool {
    let stdout = {
        #[cfg(unix)]
        use std::os::fd::AsFd as AsIo;
        #[cfg(windows)]
        use std::os::windows::io::AsHandle as AsIo;
        #[cfg(unix)]
        let io = io::stderr().as_fd().try_clone_to_owned();
        #[cfg(windows)]
        let io = io::stderr().as_handle().try_clone_to_owned();
        match io {
            Ok(fd) => Stdio::from(fd),
            Err(_) => Stdio::null(),
        }
    };
    let st = cargo_at(cargo, &["fetch", "--locked"], ws_root, args)
        .stdout(stdout)
        .status();
    match st {
        Ok(s) if s.success() => true,
        Ok(s) => {
            eprintln!("mmrc: `cargo fetch --locked` failed ({s}). Building online");
            false
        }
        Err(e) => {
            eprintln!("mmrc: cannot run `cargo fetch` ({e}). Building online");
            false
        }
    }
}

/// The pre-check: [`Net::Fetched`] if cargo resolves `ws_root` offline;
/// otherwise, under the mmrc-wide flock `<state_dir>/fetch.lock`, if it does now (another
/// run fetched meanwhile), or after a successful `cargo fetch --locked` (its output on stderr).
/// Else [`Net::Online`]: a manifest edit that needs a lock update fails both `--locked` steps
/// and must never force an offline build. Without a `Cargo.lock` both `--locked` steps fail,
/// so neither runs.
pub fn ensure_fetched(ws_root: &Path, cargo: &OsStr, state_dir: &Path, args: &[OsString]) -> Net {
    if !ws_root.join("Cargo.lock").is_file() {
        return Net::Online;
    }
    if resolves_offline(ws_root, cargo, args) {
        return Net::Fetched;
    }
    fetch_locked(ws_root, cargo, state_dir, args)
}

/// [`ensure_fetched`] after its first pre-check failed: under the fetch lock, the pre-check
/// again, then the fetch. A fetch that failed for this checkout, `Cargo.lock` and options
/// within [`FETCH_FAILED_FOR`] is not run again (with no network, the runs queued on the lock
/// would each wait for it to fail in turn): the run builds online at once.
fn fetch_locked(ws_root: &Path, cargo: &OsStr, state_dir: &Path, args: &[OsString]) -> Net {
    let failed = failed_fetch(state_dir, ws_root, args);
    let failed_recently = || {
        let recent = failed.as_deref().is_some_and(failed_recently);
        if recent {
            eprintln!(
                "mmrc: building online (`cargo fetch --locked` failed for this Cargo.lock \
                 less than {} min ago)",
                FETCH_FAILED_FOR.as_secs() / 60
            );
        }
        recent
    };
    if failed_recently() {
        return Net::Online;
    }
    // Notices name the checkout (no crate is compiling yet).
    let name = ws_root.file_name().map_or_else(
        || ws_root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let notices = |step: &str| {
        crate::notice::Waiting::start(
            state_dir,
            &name,
            crate::notice::WaitState::Fetching { step: step.into() },
        )
    };
    let waiting = notices("another build's dependency fetch");
    let Some(_lock) = fetch_lock(state_dir, FETCH_LOCK_MAX) else {
        waiting.fail();
        return Net::Online;
    };
    drop(waiting);
    if resolves_offline(ws_root, cargo, args) {
        return Net::Fetched;
    }
    // The run before this one on the lock may have just failed the same fetch.
    if failed_recently() {
        return Net::Online;
    }
    eprintln!("mmrc: fetching (cargo cannot resolve this workspace offline)");
    let fetching = notices("cargo fetch");
    if run_fetch(ws_root, cargo, args) {
        drop(fetching);
        if let Some(f) = &failed {
            let _ = std::fs::remove_file(f);
        }
        Net::Fetched
    } else {
        fetching.fail();
        if let Some(f) = &failed {
            remember_failed_fetch(state_dir, f);
        }
        Net::Online
    }
}

/// The file in `<state_dir>/fetch-failed/` that remembers a failed fetch for checkout `ws_root`
/// and the run `args`: named by a hash of the checkout, its `Cargo.lock`, the dir the run
/// starts in and the options the fetch takes from it ([`cargo_at`]), so a changed lock or other
/// options fetch again. `None` without a readable `Cargo.lock`.
fn failed_fetch(state_dir: &Path, ws_root: &Path, args: &[OsString]) -> Option<PathBuf> {
    let lock = std::fs::read(ws_root.join("Cargo.lock")).ok()?;
    let mut h = blake3::Hasher::new();
    let mut part = |b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    part(ws_root.as_os_str().as_encoded_bytes());
    part(&lock);
    part(crate::pool::run_dir(args).as_os_str().as_encoded_bytes());
    for a in toolchain_arg(args)
        .into_iter()
        .chain(resolution_options(args))
    {
        part(a.as_encoded_bytes());
    }
    let hex = h.finalize().to_hex();
    Some(state_dir.join(FETCH_FAILED_DIR).join(&hex[..32]))
}

/// Whether failed-fetch file `f` ([`failed_fetch`]) was written less than [`FETCH_FAILED_FOR`]
/// ago (an mtime in the future, after the clock went back, counts as old).
fn failed_recently(f: &Path) -> bool {
    std::fs::metadata(f)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < FETCH_FAILED_FOR)
}

/// Write failed-fetch file `f` now, removing those that are too old to count. Best effort.
fn remember_failed_fetch(state_dir: &Path, f: &Path) {
    let Some(dir) = f.parent() else { return };
    if crate::config::create_state_dir(state_dir).is_err() || std::fs::create_dir_all(dir).is_err()
    {
        return;
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !failed_recently(&e.path()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    if let Ok(file) = File::create(f) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

/// How a pooled run (with `args`, in checkout `ws_root`) reaches
/// the network, and the `CARGO_HOME` overlay it builds in. An offline run (the user's choice,
/// or none made and a `Cargo.lock` present) gets an overlay ([`overlay`]) when cargo resolves
/// the checkout offline inside it ([`resolves_offline`] with the overlay as `CARGO_HOME`): the
/// pre-check then takes only the overlay's locks, never the real `.package-cache`. Otherwise
/// the run is decided by [`net`] (whose pre-check and fetch use the real
/// `CARGO_HOME`), without an overlay; after a pre-check that failed in an overlay (which links
/// the real index, crate files and git dir), straight to the fetch lock's re-check and the
/// fetch. `cargo_minor` says which cargo the run uses.
pub fn net_and_overlay(
    args: &[OsString],
    getenv: &dyn Fn(&str) -> Option<OsString>,
    ws_root: &Path,
    cargo: &OsStr,
    state_dir: &Path,
    cargo_minor: impl FnOnce() -> Option<u32>,
) -> (Net, Option<Overlay>) {
    if !build_like(args) {
        return (Net::Online, None);
    }
    // Ok(overlay) if cargo resolves offline in it; Err(true) if it didn't, Err(false) if there
    // is no overlay to try.
    let resolving = || -> Result<Overlay, bool> {
        let real = real_cargo_home_in(&crate::pool::run_dir(args), getenv);
        let locked = locked_packages(&ws_root.join("Cargo.lock")).map_err(|_| false)?;
        match overlay(&real, state_dir, &locked, cargo_minor().ok_or(false)?) {
            Ok(Some(o)) if resolves_offline_in(ws_root, cargo, args, Some(&o.dir)) => Ok(o),
            Ok(Some(_)) => Err(true),
            Ok(None) => Err(false),
            Err(e) => {
                eprintln!(
                    "mmrc: no CARGO_HOME overlay ({e}). Using {}",
                    real.display()
                );
                Err(false)
            }
        }
    };
    match user_net(args, getenv) {
        Some(true) => (Net::UserOffline, resolving().ok()),
        Some(false) => (Net::Online, None),
        None if !ws_root.join("Cargo.lock").is_file() => (Net::Online, None),
        None if builds_std(args, getenv) => (Net::Online, None),
        None => match resolving() {
            Ok(o) => (Net::Fetched, Some(o)),
            Err(true) => (fetch_locked(ws_root, cargo, state_dir, args), None),
            Err(false) => (ensure_fetched(ws_root, cargo, state_dir, args), None),
        },
    }
}

// -------------------------------------------------------------------------------------------
// The CARGO_HOME overlay

/// A registry package of a `Cargo.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryPkg {
    pub name: String,
    pub version: String,
    pub source: String,
}

/// A git package of a `Cargo.lock`: its repository (without query or fragment) and revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitPkg {
    pub name: String,
    pub url: String,
    pub rev: String,
}

/// The registry and git packages of a `Cargo.lock`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Locked {
    pub registry: Vec<RegistryPkg>,
    pub git: Vec<GitPkg>,
}

fn bad_lock(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.into())
}

/// `Cargo.lock`'s registry (`registry+` or `sparse+`) and git (`git+<url>[?query]#<rev>`)
/// packages; path and workspace packages (no `source`) are skipped. A source of any other kind,
/// or a package without a name or version, is `InvalidData` (no overlay).
pub fn locked_packages(lock: &Path) -> io::Result<Locked> {
    let t: Table = std::fs::read_to_string(lock)?
        .parse()
        .map_err(|e| bad_lock(format!("{}: {e}", lock.display())))?;
    let mut out = Locked::default();
    let Some(pkgs) = t.get("package") else {
        return Ok(out);
    };
    let pkgs = pkgs
        .as_array()
        .ok_or_else(|| bad_lock("`package` is not an array"))?;
    for p in pkgs {
        let field = |k: &str| p.get(k).and_then(|v| v.as_str()).map(str::to_string);
        let (Some(name), Some(version)) = (field("name"), field("version")) else {
            return Err(bad_lock("a package without a name or version"));
        };
        let Some(source) = field("source") else {
            continue;
        };
        if source.starts_with("registry+") || source.starts_with("sparse+") {
            out.registry.push(RegistryPkg {
                name,
                version,
                source,
            });
        } else if let Some(git) = source.strip_prefix("git+") {
            let (url, rev) = git
                .rsplit_once('#')
                .ok_or_else(|| bad_lock(format!("{source}: no revision")))?;
            let url = url.split('?').next().unwrap_or(url).to_string();
            out.git.push(GitPkg {
                name,
                url,
                rev: rev.to_string(),
            });
        } else {
            return Err(bad_lock(format!("{source}: an unknown source kind")));
        }
    }
    Ok(out)
}

/// (minor min, minor max) of the cargo 1.x versions tested (cargo 1.100.1 and 1.101.0): only
/// these get an overlay.
pub const OVERLAY_CARGO: &[(u32, u32)] = &[(100, 101)];

/// Whether cargo 1.`minor` gets one ([`OVERLAY_CARGO`]).
fn overlay_cargo(minor: u32) -> bool {
    OVERLAY_CARGO
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&minor))
}

/// `PRAGMA user_version` of the `.global-cache` the cargo of [`OVERLAY_CARGO`] writes: usage is
/// merged only between two files of this version.
pub const GLOBAL_CACHE_VERSION: i64 = 7;

/// The state dir's dir of overlays: `<state_dir>/cargo-home/<pid>-<start>-<n>/` (`<start>`:
/// the process's [`start_time`]).
pub const OVERLAY_DIR: &str = "cargo-home";

/// The state dir's count of runs whose overlay usage `cargo gc` can't see ([`Overlay::merge_usage`]).
pub const OVERLAY_GC_UNRECORDED: &str = "overlay-gc-unrecorded";

/// What cargo finds in a package dir it extracted (cargo 1.100: anything else, it extracts
/// again).
const CARGO_OK: &str = "{\"v\":1}";

/// What an overlay links to the real `CARGO_HOME`, each only if present: the index and crate
/// files, the git dir, config and credentials (`.toml` and the legacy names) and `bin` (where
/// cargo looks for external subcommands first).
const LINKED: &[&str] = &[
    "registry/index",
    "registry/cache",
    "git",
    "bin",
    "config.toml",
    "config",
    "credentials.toml",
    "credentials",
];

/// The process's next overlay number (`<n>`).
static NEXT_OVERLAY: AtomicU32 = AtomicU32::new(0);

/// When process `pid` started, which with the pid names one process (a reused pid starts
/// later); `None` if there is no such process. the [`crate::daemon::procwatch::start_time`]
/// (raw ticks on Linux, never a wall-clock-derived value).
fn start_time(pid: crate::sys::Pid) -> Option<u64> {
    crate::daemon::procwatch::start_time(pid)
}

/// A run's `CARGO_HOME` overlay, `dir` (see [`overlay`]). Dropping it points its link (if any,
/// [`Overlay::link_at`]) back at the real `CARGO_HOME`, then removes `dir`, never what a link
/// in it points at.
#[derive(Debug)]
pub struct Overlay {
    pub dir: PathBuf,
    pub real: PathBuf,
    /// The stable path cargo is given instead of `dir`.
    link: Option<PathBuf>,
}

impl Overlay {
    /// The `CARGO_HOME` cargo runs with: the link, else the overlay dir.
    pub fn home(&self) -> &Path {
        self.link.as_deref().unwrap_or(&self.dir)
    }

    /// The environment cargo runs with: `CARGO_HOME` ([`Overlay::home`]) and
    /// `MMRC_CARGO_HOME_REAL` (the real one), which the wrapper remaps it to and the key
    /// reads it as ([`crate::key::cargo_home`]).
    pub fn env(&self) -> [(&'static str, &Path); 2] {
        [
            ("CARGO_HOME", self.home()),
            (crate::key::REAL_CARGO_HOME_VAR, &self.real),
        ]
    }

    /// Give cargo the stable path `link` (made, or replaced at once, as a symlink to this
    /// overlay) instead of the overlay's own, which changes every run. cargo's fingerprint
    /// keeps each registry package's path: a new path each run would make cargo rebuild every
    /// registry package (build scripts included) on every build. When the overlay is dropped,
    /// `link` points at the real `CARGO_HOME`, so paths a build left behind (a build script's
    /// `rustc-link-search`) keep naming the same files.
    pub fn link_at(&mut self, link: &Path) -> io::Result<()> {
        relink(link, &self.dir)?;
        self.link = Some(link.to_path_buf());
        Ok(())
    }

    /// Point the link (if any) back at the real `CARGO_HOME` now, rather than when dropped: the
    /// run is over, and its slot may be leased to another run before the usage is merged.
    pub fn release_link(&mut self) {
        if let Some(link) = self.link.take() {
            let _ = relink(&link, &self.real);
        }
    }

    /// Make `link` a symlink to `target`, replacing what is there at once (a slot's link left
    /// naming a dead run's overlay).
    pub fn point_at(link: &Path, target: &Path) -> io::Result<()> {
        relink(link, target)
    }

    /// After the run: the usage cargo recorded in the overlay's `.global-cache` goes into
    /// the real one, without making the run wait ([`merge_global_cache`]). If the real
    /// `.package-cache` is free now (one short try), it is merged at once, and a few runs left
    /// waiting for the same `CARGO_HOME` with it ([`PENDING_PER_RUN`]). If it is busy (a cargo
    /// downloading, or `cargo gc` running), the file is moved to
    /// `<state_dir>/usage-pending/` (a rename on the state dir's volume) for a later run or the
    /// daemon's periodic pass to merge ([`merge_pending`]): usage is metadata for `cargo gc`,
    /// whose thresholds are months, never part of a key or an artifact. A run is counted in
    /// `<state_dir>/overlay-gc-unrecorded` ([`overlay_gc_unrecorded`]) only when its usage is
    /// given up: a merge fails (another schema version, no SQLite CLI), or it waited longer than
    /// [`PENDING_MAX_AGE`] or past [`PENDING_MAX`] others. True if merged or left pending (or
    /// nothing was recorded).
    pub fn merge_usage(&self, state_dir: &Path) -> bool {
        let ours = self.dir.join(GLOBAL_CACHE);
        if !ours.is_file() {
            return true;
        }
        let Some(sqlite) = sqlite3() else {
            count_unrecorded(state_dir, NO_SQLITE);
            return false;
        };
        // A little patience: a lock just released can look held for an instant, while a child
        // forked anywhere in the process holds a copy of its descriptor until it execs.
        let lock = match try_usage_lock(&self.real, MUTATE_LOCK_PATIENCE) {
            Ok(l) => l,
            Err(e) => {
                count_unrecorded(state_dir, &e.to_string());
                return false;
            }
        };
        let Some(lock) = lock else {
            let id = self.dir.file_name().unwrap_or_default().to_os_string();
            return match defer_usage(state_dir, &self.dir, &self.real, &id) {
                Ok(()) => true,
                Err(e) => {
                    count_unrecorded(state_dir, &format!("leaving it for later: {e}"));
                    false
                }
            };
        };
        let merged = merge_global_cache(&sqlite, &self.real.join(GLOBAL_CACHE), &ours);
        match &merged {
            Ok(()) => recorded_again(state_dir),
            Err(e) => count_unrecorded(state_dir, &e.to_string()),
        }
        merge_pending_locked(state_dir, &sqlite, &self.real, PENDING_PER_RUN);
        drop(lock);
        merged.is_ok()
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if let Some(link) = &self.link {
            let _ = relink(link, &self.real);
        }
        // Not through links: `remove_dir_all` removes a link, never what it points at.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Make `link` a symlink to `target`, replacing what is there at once (a symlink made aside,
/// then renamed over it).
fn relink(link: &Path, target: &Path) -> io::Result<()> {
    let mut tmp = link.as_os_str().to_owned();
    tmp.push(format!(".tmp-{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let _ = crate::sys::fs::remove_link(&tmp);
    crate::sys::fs::symlink(target, &tmp)?;
    crate::sys::fs::rename(&tmp, link)
        .or_else(|e| {
            // Some Windows volumes replace no directory, which a link to one is there.
            if !cfg!(windows) || std::fs::read_link(link).is_err() {
                return Err(e);
            }
            crate::sys::fs::remove_link(link)?;
            std::fs::rename(&tmp, link)
        })
        .inspect_err(|_| {
            let _ = crate::sys::fs::remove_link(&tmp);
        })
}

/// Whether cargo finds package dir `dir` extracted: its `.cargo-ok` says so ([`CARGO_OK`]).
fn extracted(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(".cargo-ok")).is_ok_and(|s| s.trim() == CARGO_OK)
}

/// Whether git package `g` is checked out under `real`: `git/checkouts/<ident>/<short
/// rev>/.cargo-ok`, where `<ident>` is cargo's own name for the repository's dirs
/// ([`git_ident`], a fork's checkout of the same commit has another) and `<short
/// rev>` a prefix of at least 7 characters of `g.rev`.
fn checked_out(real: &Path, g: &GitPkg) -> bool {
    let Some(ident) = git_ident(&g.url) else {
        return false;
    };
    std::fs::read_dir(real.join("git/checkouts").join(ident))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .any(|e| {
            let short = e.file_name().to_string_lossy().into_owned();
            short.len() >= 7 && g.rev.starts_with(&short) && e.path().join(".cargo-ok").exists()
        })
}

/// cargo's (1.100) name for a git repository's `git/db` and `git/checkouts` dirs:
/// `<last path segment>-<hash>`, both of its canonical url ([`canonical_git_url`]), the hash
/// being 16 hex digits: the u64 cargo's `StableHasher` (SipHash-1-3, 128 bits, zero keys,
/// folded as `h1 * 3 + h2`) gives for the url's text hashed as a `str` (its bytes, then 0xff),
/// little-endian. `None` for a url this doesn't canonicalize the way cargo would (no overlay).
pub(crate) fn git_ident(url: &str) -> Option<String> {
    let canonical = canonical_git_url(url)?;
    let path = canonical.split_once("://")?.1;
    let path = path.split_once('/').map_or("", |(_, p)| p);
    let last = path.rsplit('/').next().unwrap_or("");
    let last = if last.is_empty() { "_empty" } else { last }.to_string();
    let mut bytes = canonical.clone().into_bytes();
    bytes.push(0xff);
    let (h1, h2) = sip13_128(&bytes);
    let hash = h1.wrapping_mul(3).wrapping_add(h2);
    let hex: String = hash
        .to_le_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(format!("{last}-{hex}"))
}

/// cargo's `CanonicalUrl` text for `url`: a trailing `/` and a `.git` suffix dropped; a
/// `github.com` url as `https`, its path lower-cased. `None` for anything the `url` crate might
/// serialize differently from its input (percent signs, backslashes, upper-case scheme or host,
/// an explicit port, a password, a query or fragment, non-ASCII, `.` or `..` segments), which
/// cargo would then hash as other text: such a package gets no overlay.
fn canonical_git_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_graphic() && !b"%\\?#[]".contains(&b))
    };
    if !plain(url) || scheme.is_empty() || scheme.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    // `git@github.com`: a user name, kept as it is (no password, no `@` in the path).
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    if path.contains('@')
        || host.contains(':')
        || host.bytes().any(|b| b.is_ascii_uppercase())
        || user.is_some_and(|u| u.is_empty() || u.contains(':'))
    {
        return None;
    }
    // The `url` crate resolves `.` and `..` segments; cargo would hash other text.
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return None;
    }
    let mut path = path.strip_suffix('/').unwrap_or(path).to_string();
    let scheme = if host == "github.com" {
        path = path.to_lowercase();
        "https"
    } else {
        scheme
    };
    if let Some(p) = path.strip_suffix(".git") {
        path = p.to_string();
    }
    let user = user.map(|u| format!("{u}@")).unwrap_or_default();
    Some(format!("{scheme}://{user}{host}/{path}"))
}

/// SipHash-1-3 with 128-bit output and zero keys over `data` (as rustc's `SipHasher128`).
fn sip13_128(data: &[u8]) -> (u64, u64) {
    fn round(v: &mut [u64; 4]) {
        v[0] = v[0].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(13) ^ v[0];
        v[0] = v[0].rotate_left(32);
        v[2] = v[2].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(16) ^ v[2];
        v[0] = v[0].wrapping_add(v[3]);
        v[3] = v[3].rotate_left(21) ^ v[0];
        v[2] = v[2].wrapping_add(v[1]);
        v[1] = v[1].rotate_left(17) ^ v[2];
        v[2] = v[2].rotate_left(32);
    }
    let mut v = [
        0x736f6d6570736575u64,
        0x646f72616e646f6d ^ 0xee,
        0x6c7967656e657261,
        0x7465646279746573,
    ];
    let compress = |v: &mut [u64; 4], m: u64| {
        v[3] ^= m;
        round(v);
        v[0] ^= m;
    };
    let (chunks, tail) = data.as_chunks::<8>();
    for c in chunks {
        compress(&mut v, u64::from_le_bytes(*c));
    }
    let mut last = ((data.len() as u64) & 0xff) << 56;
    for (i, &b) in tail.iter().enumerate() {
        last |= (b as u64) << (8 * i);
    }
    compress(&mut v, last);
    v[2] ^= 0xee;
    for _ in 0..3 {
        round(&mut v);
    }
    let h1 = v[0] ^ v[1] ^ v[2] ^ v[3];
    v[1] ^= 0xdd;
    for _ in 0..3 {
        round(&mut v);
    }
    (h1, v[0] ^ v[1] ^ v[2] ^ v[3])
}

/// Under `test-hooks`, whether `real` is the user's own `CARGO_HOME`: the one the
/// test harness names (`MMRC_TEST_REAL_CARGO_HOME`), or `.cargo` in the account's home dir
/// (from the password database, whatever `HOME` a test set). Compared as given and
/// canonicalized. No test may lock or write it, so [`overlay`] refuses to make one over it.
#[cfg(feature = "test-hooks")]
pub(crate) fn users_cargo_home(real: &Path, getenv: &dyn Fn(&str) -> Option<OsString>) -> bool {
    let mut theirs: Vec<PathBuf> = getenv("MMRC_TEST_REAL_CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Some(home) = crate::sys::passwd_home() {
        theirs.push(home.join(".cargo"));
    }
    let forms = |p: &Path| {
        let mut v = vec![crate::key::lexical(p)];
        v.extend(p.canonicalize().ok());
        v
    };
    let ours = forms(real);
    theirs
        .iter()
        .flat_map(|t| forms(t))
        .any(|t| ours.contains(&t))
}

/// Remove the overlays in `root` whose process is gone: `<pid>-<start>-<n>` dirs for
/// which no process has that pid with that start time. Other names are left alone.
fn sweep_dead(root: &Path) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(parts) = name.to_str().map(|n| n.split('-').collect::<Vec<_>>()) else {
            continue;
        };
        let [pid, start, n] = parts[..] else {
            continue;
        };
        let (Ok(pid), Ok(start), Ok(_)) = (
            pid.parse::<crate::sys::Pid>(),
            start.parse::<u64>(),
            n.parse::<u32>(),
        ) else {
            continue;
        };
        if start_time(pid) != Some(start) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// A `CARGO_HOME` overlay for a run with cargo 1.`cargo_minor` over the real
/// `CARGO_HOME` `real`, for the packages `locked` names, at
/// `<state_dir>/cargo-home/<pid>-<start>-<n>/` (overlays of processes that are gone are removed
/// first). `None` when cargo is
/// outside [`OVERLAY_CARGO`], when a locked registry package lacks an extracted
/// `registry/src/<index dir>/<name>-<version>/` (its `.cargo-ok`, [`CARGO_OK`]), or a git package
/// its checkout: nothing may need extracting. Nor when the config there includes a file by a
/// path with `..`, which would lead elsewhere from the overlay.
///
/// The overlay holds symlinks to the real [`LINKED`] entries and to the files the config
/// includes by a relative path (cargo looks for those beside it, here), its own `registry/src/<index
/// dir>/` dirs with one symlink per locked package to the real extracted dir (in every index
/// dir that has it extracted; the shared `registry/src` dir itself is never linked), and, once
/// cargo runs, its own `.package-cache`, `.package-cache-mutate` and `.global-cache`.
pub fn overlay(
    real: &Path,
    state_dir: &Path,
    locked: &Locked,
    cargo_minor: u32,
) -> io::Result<Option<Overlay>> {
    #[cfg(feature = "test-hooks")]
    if users_cargo_home(real, &env) {
        panic!(
            "test-hooks: refusing a CARGO_HOME overlay over the user's real CARGO_HOME {} \
             (a test must give its own CARGO_HOME)",
            real.display()
        );
    }
    if !overlay_cargo(cargo_minor) {
        return Ok(None);
    }
    let root = state_dir.join(OVERLAY_DIR);
    sweep_dead(&root);
    let index_dirs: Vec<PathBuf> = match std::fs::read_dir(real.join("registry/src")) {
        Ok(rd) => rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    // (path under `registry/src`, the real extracted dir)
    let mut packages: Vec<(PathBuf, PathBuf)> = Vec::new();
    for p in &locked.registry {
        let pkg = format!("{}-{}", p.name, p.version);
        let before = packages.len();
        for idx in &index_dirs {
            let dir = idx.join(&pkg);
            if extracted(&dir) {
                let name = idx.file_name().unwrap_or_default();
                packages.push((Path::new(name).join(&pkg), dir));
            }
        }
        if packages.len() == before {
            return Ok(None);
        }
    }
    if !locked.git.iter().all(|g| checked_out(real, g)) {
        return Ok(None);
    }
    let config = crate::cargo_config::config_file_in(real);
    let included: Vec<PathBuf> = config
        .iter()
        .flat_map(|c| crate::cargo_config::with_includes(c).into_iter().skip(1))
        .filter_map(|(f, _)| f.strip_prefix(real).map(Path::to_path_buf).ok())
        .collect();
    if included
        .iter()
        .flat_map(|f| f.components())
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Ok(None);
    }
    let pid = std::process::id();
    let Some(start) = start_time(pid as crate::sys::Pid) else {
        return Ok(None);
    };
    crate::config::create_state_dir(state_dir)?;
    std::fs::create_dir_all(&root)?;
    let n = NEXT_OVERLAY.fetch_add(1, Ordering::Relaxed);
    let dir = root.join(format!("{pid}-{start}-{n}"));
    std::fs::create_dir(&dir)?;
    // From here on, an error removes the dir (Drop).
    let ov = Overlay {
        dir,
        real: real.to_path_buf(),
        link: None,
    };
    let link = |rel: &Path, target: &Path| -> io::Result<()> {
        let at = ov.dir.join(rel);
        if let Some(parent) = at.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::sys::fs::symlink(target, at)
    };
    for name in LINKED {
        let target = real.join(name);
        if target.symlink_metadata().is_ok() {
            link(Path::new(name), &target)?;
        }
    }
    for rel in &included {
        // One in a linked dir is there already.
        if !ov.dir.join(rel).exists() {
            link(rel, &real.join(rel))?;
        }
    }
    for (rel, target) in &packages {
        link(&Path::new("registry/src").join(rel), target)?;
    }
    Ok(Some(ov))
}

/// The `PRAGMA user_version` of SQLite files `real` and `ours`, read with the SQLite CLI
/// `sqlite` in one run (`ours` attached, read-only as the connection is).
fn user_versions(sqlite: &Path, real: &Path, ours: &Path) -> io::Result<(i64, i64)> {
    let attach = ours.to_str().ok_or_else(|| io::Error::other("not UTF-8"))?;
    let out = Command::new(sqlite)
        .arg("-readonly")
        .arg(real)
        .arg(format!(
            "ATTACH '{}' AS o; PRAGMA main.user_version; PRAGMA o.user_version;",
            attach.replace('\'', "''")
        ))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "sqlite3 on {} and {}: {}",
            real.display(),
            ours.display(),
            out.status
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut v = text.lines().map(|l| l.trim().parse::<i64>());
    match (v.next(), v.next()) {
        (Some(Ok(a)), Some(Ok(b))) => Ok((a, b)),
        _ => Err(io::Error::other(format!(
            "{} or {}: no user_version",
            real.display(),
            ours.display()
        ))),
    }
}

/// The SQLite CLI the merge runs (no SQLite crate on the cargo path): `sqlite3` on `PATH`,
/// else `/usr/bin/sqlite3` (where macOS ships it); `None` if neither is there (many Linux
/// installs have none in /usr/bin, or none at all).
fn sqlite3() -> Option<PathBuf> {
    sqlite3_in(std::env::var_os("PATH").as_deref())
}

/// [`sqlite3`] with `PATH` value `path`.
fn sqlite3_in(path: Option<&OsStr>) -> Option<PathBuf> {
    let dirs = path.map(std::env::split_paths).into_iter().flatten();
    dirs.chain([PathBuf::from("/usr/bin")])
        .filter(|d| d.is_absolute())
        .map(|d| d.join(crate::sys::fs::exe_name("sqlite3")))
        .find(|p| crate::sys::fs::is_executable(p))
}

/// How long SQLite waits for the real `.global-cache`'s write lock during a merge, and how
/// long the daemon's pass ([`merge_pending`]) tries for the real `.package-cache`. A run
/// never waits long for that lock: it tries briefly and leaves its usage pending.
pub const MUTATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The file cargo records usage in, in a `CARGO_HOME` (and an overlay).
const GLOBAL_CACHE: &str = ".global-cache";

/// Why usage could not be merged when there is no SQLite CLI.
const NO_SQLITE: &str = "no sqlite3 on PATH or in /usr/bin (install SQLite's command-line tool)";

/// The state dir's dir of overlay usage left for later ([`Overlay::merge_usage`]): one dir per
/// run, `<pid>-<start>-<n>` as its overlay was named, holding its `.global-cache` (and any
/// SQLite side files) and [`PENDING_REAL`].
pub const USAGE_PENDING: &str = "usage-pending";

/// The file in a pending entry naming the real `CARGO_HOME` its usage belongs to.
const PENDING_REAL: &str = "real";

/// Suffix of a pending entry still being made (or given up).
const PENDING_PARTIAL: &str = ".partial";

/// Pending usage older than this is given up (counted unrecorded). `cargo gc`'s own thresholds
/// are a month and more, so usage merged within this was never missed.
pub const PENDING_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// At most this many runs' usage waits; the oldest beyond it is given up.
pub const PENDING_MAX: usize = 256;

/// Why pending usage was given up ([`give_up_pending`]).
const GAVE_UP: &str = "its usage waited too long for the real CARGO_HOME's .package-cache \
                       (busy with other cargo runs)";

/// How many pending entries a run that finds the lock free merges after its own.
const PENDING_PER_RUN: usize = 2;

/// How long [`Overlay::merge_usage`] tries for the real `.package-cache` before it leaves the
/// merge for later.
const MUTATE_LOCK_PATIENCE: std::time::Duration = std::time::Duration::from_millis(100);

/// The real `CARGO_HOME` `real`'s `.package-cache`, taken exclusively within `wait` (polling):
/// `None` if it stayed busy. Cargo writes `.global-cache` holding this lock alone (its
/// `DownloadExclusive`); a build holds it only while it downloads, and `cargo gc` takes it too.
fn try_usage_lock(real: &Path, wait: std::time::Duration) -> io::Result<Option<File>> {
    let lock = crate::pool::open_lock(&real.join(".package-cache"))?;
    let started = std::time::Instant::now();
    loop {
        if crate::pool::flock(&lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB) {
            return Ok(Some(lock));
        }
        if started.elapsed() >= wait {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Move the `.global-cache` of overlay `dir` (whose real `CARGO_HOME` is `real`) into
/// `<state_dir>/usage-pending/<id>`, made aside and renamed in whole. The oldest entries past
/// [`PENDING_MAX`] are given up.
fn defer_usage(state_dir: &Path, dir: &Path, real: &Path, id: &OsStr) -> io::Result<()> {
    use crate::sys::fs::OsStrExt;
    let pending = state_dir.join(USAGE_PENDING);
    std::fs::create_dir_all(&pending)?;
    let mut partial = id.to_os_string();
    partial.push(PENDING_PARTIAL);
    let partial = pending.join(partial);
    std::fs::create_dir(&partial)?;
    let made = (|| {
        std::fs::write(partial.join(PENDING_REAL), real.as_os_str().as_bytes())?;
        // The database, then any side files SQLite left (`-wal`, `-shm`, `-journal`).
        std::fs::rename(dir.join(GLOBAL_CACHE), partial.join(GLOBAL_CACHE))?;
        for side in ["-wal", "-shm", "-journal"] {
            let from = dir.join(format!("{GLOBAL_CACHE}{side}"));
            if from.symlink_metadata().is_ok() {
                std::fs::rename(from, partial.join(format!("{GLOBAL_CACHE}{side}")))?;
            }
        }
        std::fs::rename(&partial, pending.join(id))
    })();
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&partial);
        return made;
    }
    if let Ok(rd) = std::fs::read_dir(&pending)
        && rd.count() > PENDING_MAX
    {
        give_up_pending(state_dir, std::time::Duration::MAX, PENDING_MAX);
    }
    Ok(())
}

/// The pending entries (complete ones, and partial ones too with `partial`), with their age.
fn pending_entries(state_dir: &Path, partial: bool) -> Vec<(PathBuf, std::time::Duration)> {
    let now = std::time::SystemTime::now();
    let mut v: Vec<(PathBuf, std::time::Duration)> =
        std::fs::read_dir(state_dir.join(USAGE_PENDING))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                partial
                    || !e
                        .file_name()
                        .as_encoded_bytes()
                        .ends_with(PENDING_PARTIAL.as_bytes())
            })
            .map(|e| {
                let at = e.metadata().and_then(|m| m.modified()).unwrap_or(now);
                (e.path(), now.duration_since(at).unwrap_or_default())
            })
            .collect();
    // Oldest first.
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    v
}

/// Give up pending entries older than `max_age`, and the oldest beyond the `keep` newest: each
/// is removed and counted unrecorded.
fn give_up_pending(state_dir: &Path, max_age: std::time::Duration, keep: usize) {
    let all = pending_entries(state_dir, true);
    let over = all.len().saturating_sub(keep);
    for (i, (p, age)) in all.iter().enumerate() {
        if (i < over || *age > max_age) && std::fs::remove_dir_all(p).is_ok() {
            count_unrecorded(state_dir, GAVE_UP);
        }
    }
}

/// Merge up to `max` pending entries for real `CARGO_HOME` `real`, whose
/// `.package-cache` the caller holds exclusively (so nobody else merges them meanwhile).
/// A merged entry is removed; one that fails is removed and counted unrecorded.
fn merge_pending_locked(state_dir: &Path, sqlite: &Path, real: &Path, max: usize) {
    use crate::sys::fs::OsStrExt;
    let want = real.as_os_str().as_bytes();
    let mut n = 0;
    for (p, _) in pending_entries(state_dir, false) {
        if n >= max {
            break;
        }
        if std::fs::read(p.join(PENDING_REAL)).ok().as_deref() != Some(want) {
            continue;
        }
        n += 1;
        match merge_global_cache(sqlite, &real.join(GLOBAL_CACHE), &p.join(GLOBAL_CACHE)) {
            Ok(()) => recorded_again(state_dir),
            Err(e) => count_unrecorded(state_dir, &e.to_string()),
        }
        let _ = std::fs::remove_dir_all(&p);
    }
}

/// The daemon's periodic pass over the usage runs left pending ([`Overlay::merge_usage`]): for
/// each real `CARGO_HOME` named, its `.package-cache` is tried for up to `wait`, and all
/// its pending usage merged while it is held. Entries past [`PENDING_MAX_AGE`] or
/// [`PENDING_MAX`] are given up. Best effort; nothing waits on it.
pub fn merge_pending(state_dir: &Path, wait: std::time::Duration) {
    use crate::sys::fs::OsStrExt;
    give_up_pending(state_dir, PENDING_MAX_AGE, PENDING_MAX);
    let mut reals: Vec<Vec<u8>> = pending_entries(state_dir, false)
        .iter()
        .filter_map(|(p, _)| std::fs::read(p.join(PENDING_REAL)).ok())
        .collect();
    if reals.is_empty() {
        return;
    }
    let Some(sqlite) = sqlite3() else {
        return;
    };
    reals.sort();
    reals.dedup();
    for real in reals {
        let real = PathBuf::from(OsStr::from_bytes(&real));
        if let Ok(Some(lock)) = try_usage_lock(&real, wait) {
            merge_pending_locked(state_dir, &sqlite, &real, usize::MAX);
            drop(lock);
        }
    }
}

/// Merge the usage in `.global-cache` file `ours` into the real one `real` with the SQLite CLI
/// `sqlite`, the caller holding the real `.package-cache` exclusively: for each of
/// `registry_index`, `registry_crate`, `registry_src`, `git_db` and `git_checkout`, an upsert
/// keeping the later `timestamp` (the last use). Only when both files' `PRAGMA user_version` is
/// [`GLOBAL_CACHE_VERSION`] (read in one run of the CLI, the merge in another).
fn merge_global_cache(sqlite: &Path, real: &Path, ours: &Path) -> io::Result<()> {
    if !real.is_file() {
        // The SQLite CLI would make an empty one.
        return Err(io::Error::other(format!("no {}", real.display())));
    }
    let (rv, ov) = user_versions(sqlite, real, ours)?;
    for (db, v) in [(real, rv), (ours, ov)] {
        if v != GLOBAL_CACHE_VERSION {
            return Err(io::Error::other(format!(
                "{}: user_version {v}, not {GLOBAL_CACHE_VERSION}",
                db.display()
            )));
        }
    }
    let attach = ours.to_str().ok_or_else(|| io::Error::other("not UTF-8"))?;
    let sql = format!(
        ".timeout {}\n\
         .bail on\n\
         ATTACH '{}' AS o;\n\
         BEGIN IMMEDIATE;\n\
         {}\n\
         COMMIT;\n",
        MUTATE_LOCK_WAIT.as_millis(),
        attach.replace('\'', "''"),
        MERGE_SQL
    );
    let mut child = Command::new(sqlite)
        .arg(real)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(sql.as_bytes()),
        None => Ok(()),
    };
    // Waited for whatever became of the writing: the daemon merges for as long as it runs.
    let st = child.wait()?;
    written?;
    if st.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("sqlite3 merge: {st}")))
    }
}

/// The upserts of [`merge_global_cache`] (main: the real file, `o`: the overlay's). Rows are
/// matched by name, the ids of the two files being unrelated; a row's later `timestamp` wins.
const MERGE_SQL: &str = "\
INSERT INTO main.registry_index (name, timestamp) SELECT name, timestamp FROM o.registry_index \
WHERE true ON CONFLICT(name) DO UPDATE SET timestamp = max(timestamp, excluded.timestamp);
INSERT INTO main.registry_crate (registry_id, name, size, timestamp) \
SELECT m.id, c.name, c.size, c.timestamp FROM o.registry_crate c \
JOIN o.registry_index oi ON oi.id = c.registry_id JOIN main.registry_index m ON m.name = oi.name \
WHERE true ON CONFLICT(registry_id, name) DO UPDATE SET timestamp = max(timestamp, excluded.timestamp);
INSERT INTO main.registry_src (registry_id, name, size, timestamp) \
SELECT m.id, c.name, c.size, c.timestamp FROM o.registry_src c \
JOIN o.registry_index oi ON oi.id = c.registry_id JOIN main.registry_index m ON m.name = oi.name \
WHERE true ON CONFLICT(registry_id, name) DO UPDATE SET timestamp = max(timestamp, excluded.timestamp);
INSERT INTO main.git_db (name, timestamp) SELECT name, timestamp FROM o.git_db \
WHERE true ON CONFLICT(name) DO UPDATE SET timestamp = max(timestamp, excluded.timestamp);
INSERT INTO main.git_checkout (git_id, name, size, timestamp) \
SELECT m.id, c.name, c.size, c.timestamp FROM o.git_checkout c \
JOIN o.git_db og ON og.id = c.git_id JOIN main.git_db m ON m.name = og.name \
WHERE true ON CONFLICT(git_id, name) DO UPDATE SET timestamp = max(timestamp, excluded.timestamp);";

/// Add one to `<state_dir>/overlay-gc-unrecorded` (under its flock), with `why` as the last
/// failure (its second line, for `doctor`). Best effort.
fn count_unrecorded(state_dir: &Path, why: &str) {
    let p = state_dir.join(OVERLAY_GC_UNRECORDED);
    let Ok(f) = crate::pool::open_lock(&p) else {
        return;
    };
    if !crate::pool::flock(&f, crate::sys::LOCK_EX) {
        return;
    }
    let n = overlay_gc_unrecorded(state_dir) + 1;
    let why = why.replace('\n', " ");
    let _ = std::fs::write(&p, format!("{n}\n{why}\n"));
}

/// A merge succeeded: the last failure's cause is cleared (the count stays). Touches the file
/// only when it names one.
fn recorded_again(state_dir: &Path) {
    let p = state_dir.join(OVERLAY_GC_UNRECORDED);
    if overlay_gc_failure(state_dir).is_none() {
        return;
    }
    let Ok(f) = crate::pool::open_lock(&p) else {
        return;
    };
    if crate::pool::flock(&f, crate::sys::LOCK_EX) {
        let n = overlay_gc_unrecorded(state_dir);
        let _ = std::fs::write(&p, format!("{n}\n"));
    }
}

/// Runs whose overlay usage was not merged into the real `.global-cache` ([`Overlay::merge_usage`]):
/// `cargo gc` can't see what they used.
pub fn overlay_gc_unrecorded(state_dir: &Path) -> u64 {
    std::fs::read_to_string(state_dir.join(OVERLAY_GC_UNRECORDED))
        .ok()
        .and_then(|s| s.lines().next()?.trim().parse().ok())
        .unwrap_or(0)
}

/// Why the last merge failed, unless one succeeded since ([`overlay_gc_unrecorded`]'s file).
pub fn overlay_gc_failure(state_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(state_dir.join(OVERLAY_GC_UNRECORDED)).ok()?;
    let why = text.lines().nth(1)?.trim();
    (!why.is_empty()).then(|| why.to_string())
}

/// The minor version of the cargo a run with `args` (a leading `+toolchain` included) would use
/// in `dir`: `cargo -V` says `cargo 1.<minor>.<patch> ...`. `None` if it can't say.
pub fn cargo_minor(cargo: &OsStr, args: &[OsString], dir: &Path) -> Option<u32> {
    let mut c = Command::new(cargo);
    if let Some(tc) = args
        .first()
        .filter(|a| a.as_encoded_bytes().starts_with(b"+"))
    {
        c.arg(tc);
    }
    let out = c
        .arg("-V")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?;
    let version = text.strip_prefix("cargo ")?.split_whitespace().next()?;
    let mut parts = version.split('.');
    (parts.next()? == "1").then_some(())?;
    parts.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn build_like_finds_the_subcommand() {
        for yes in [
            &["build"][..],
            &["b", "-p", "x"],
            &["+nightly", "check"],
            &["-C", "sub", "test"],
            &["--directory", "sub", "test"],
            &["--config", "x=1", "-q", "clippy"],
            &["--color=always", "r"],
            &["-Zunstable-options", "doc"],
        ] {
            assert!(build_like(&a(yes)), "{yes:?}");
        }
        for no in [
            &[][..],
            &["update"],
            &["add", "build"],
            &["generate-lockfile"],
            &["-C", "build", "metadata"],
            &["--", "build"],
            &["fetch"],
        ] {
            assert!(!build_like(&a(no)), "{no:?}");
        }
    }

    /// What follows the program's first argument of `cargo run` is the program's, `--` or not.
    #[test]
    fn own_arguments_end_where_the_programs_begin() {
        for (args, n) in [
            (&["build", "--target", "x"][..], 3),
            (&["test", "foo", "--release", "--", "--offline"], 3),
            (&["run", "serve", "--target", "x"], 1),
            (&["r", "-qp", "app", "--bin=a", "-papp", "serve", "-r"], 5),
            (
                &["+nightly", "-q", "run", "-r", "--bin", "a", "s", "--x"],
                6,
            ),
            (&["run", "--target", "t", "--", "--target", "u"], 3),
            (&["run", "-p"], 2),
            (&[], 0),
        ] {
            assert_eq!(own(&a(args)).len(), n, "{args:?}");
        }
    }

    /// The program's `--offline` is no choice of the user's about cargo; a `Cargo.lock`
    /// elsewhere is left to cargo.
    #[test]
    fn user_net_reads_cargos_arguments() {
        let d = tempfile::tempdir().unwrap();
        let getenv = |k: &str| (k == "CARGO_HOME").then(|| d.path().as_os_str().to_owned());
        let net = |args: &[&str]| user_net(&a(args), &getenv);
        assert_eq!(net(&["run", "-q", "--offline", "x"]), Some(true));
        assert_ne!(net(&["run", "x", "--offline"]), Some(true));
        assert_eq!(
            net(&["build", "--lockfile-path", "/x/Cargo.lock"]),
            Some(false)
        );
    }

    #[test]
    fn with_offline_goes_after_the_subcommand() {
        assert_eq!(
            with_offline(&a(&[
                "+nightly",
                "-C",
                "d",
                "run",
                "-p",
                "x",
                "--",
                "--offline"
            ])),
            a(&[
                "+nightly",
                "-C",
                "d",
                "run",
                "--offline",
                "-p",
                "x",
                "--",
                "--offline"
            ])
        );
    }

    /// Only cargo's `true` is offline; `false` (or a value cargo rejects) is the
    /// user's online choice, which skips the fetch and adds nothing.
    #[cfg(unix)]
    #[test]
    fn user_net_follows_cargo() {
        let with = |v: Option<&'static str>| {
            move |k: &str| {
                (k == "CARGO_NET_OFFLINE")
                    .then_some(v)
                    .flatten()
                    .map(OsString::from)
            }
        };
        let none = with(None);
        assert_eq!(user_net(&a(&["build"]), &none), None);
        assert_eq!(user_net(&a(&["build", "--offline"]), &none), Some(true));
        assert_eq!(user_net(&a(&["--frozen", "test"]), &none), Some(true));
        assert_eq!(user_net(&a(&["run", "--", "--offline"]), &none), None);
        assert_eq!(user_net(&a(&["build"]), &with(Some("true"))), Some(true));
        for v in ["false", "1", "yes", "TRUE", ""] {
            assert_eq!(user_net(&a(&["build"]), &with(Some(v))), Some(false), "{v}");
        }
        // --config beats the environment; the last one wins.
        let cfg = |v: &str| a(&["build", "--config", v]);
        assert_eq!(user_net(&cfg("net.offline=true"), &none), Some(true));
        assert_eq!(
            user_net(&cfg("net.offline = false"), &with(Some("true"))),
            Some(false)
        );
        assert_eq!(
            user_net(&cfg("build.jobs=2"), &with(Some("true"))),
            Some(true)
        );
        assert_eq!(
            user_net(
                &a(&[
                    "--config=net.offline=true",
                    "b",
                    "--config",
                    "net.offline=false"
                ]),
                &none
            ),
            Some(false)
        );

        // The config files cargo reads, below the environment; a file `--config` names, above it.
        let t = tempfile::tempdir().unwrap();
        let (home, proj) = (t.path().join("home"), t.path().join("proj"));
        let run = |more: &[&str], var: Option<&str>| {
            let mut args = a(&["-C", proj.to_str().unwrap(), "build"]);
            args.extend(a(more));
            user_net(&args, &|k| match k {
                "CARGO_HOME" => Some(home.clone().into()),
                "CARGO_NET_OFFLINE" => var.map(Into::into),
                _ => None,
            })
        };
        put(&home.join("config.toml"), "include = [\"net.toml\"]\n");
        assert_eq!(run(&[], None), None);
        for on in [true, false] {
            put(&home.join("net.toml"), &format!("net.offline = {on}\n"));
            assert_eq!(run(&[], None), Some(on), "included by CARGO_HOME's");
            let project = proj.join(".cargo/config.toml");
            put(&project, &format!("[net]\noffline = {}\n", !on));
            assert_eq!(run(&[], None), Some(!on), "the project's");
            let var = if on { "true" } else { "false" };
            assert_eq!(run(&[], Some(var)), Some(on));
            put(&proj.join("x.toml"), &format!("[net]\noffline = {}\n", !on));
            assert_eq!(run(&["--config", "x.toml"], Some(var)), Some(!on));
            std::fs::remove_file(&project).unwrap();
        }

        // An online choice is `Net::Online` without computing the root (so no fetch).
        let no_root = || -> PathBuf { panic!("fetch attempted") };
        let dir = Path::new("/nonexistent-mmrc-state");
        assert_eq!(
            net(
                &a(&["build"]),
                &with(Some("false")),
                no_root,
                "cargo".as_ref(),
                dir
            ),
            Net::Online
        );
        assert_eq!(
            net(
                &a(&["build"]),
                &with(Some("true")),
                no_root,
                "cargo".as_ref(),
                dir
            ),
            Net::UserOffline
        );
        assert!(!Net::Online.offline());
    }

    /// The pre-check is cargo's own offline resolution, and its exit status is the
    /// answer.
    #[cfg(unix)]
    #[test]
    fn resolves_offline_runs_exact_argv() {
        use crate::sys::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let log = t.path().join("log");
        for (name, code) in [("ok", 0), ("fails", 101)] {
            let fake = t.path().join(name);
            std::fs::write(
                &fake,
                format!(
                    "#!/bin/sh\necho \"$*\" >> {}\necho noise; echo noise >&2\nexit {code}\n",
                    log.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(resolves_offline(
            &root,
            t.path().join("ok").as_os_str(),
            &[]
        ));
        assert!(!resolves_offline(
            &root,
            t.path().join("fails").as_os_str(),
            &[]
        ));
        assert!(!resolves_offline(
            &root,
            t.path().join("missing").as_os_str(),
            &[]
        ));
        let want = format!(
            "metadata --offline --locked --all-features --format-version 1 --manifest-path {}\n",
            root.join("Cargo.toml").display()
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap(), want.repeat(2));
    }

    /// A fake cargo at `<dir>/<name>` running `body` (sh).
    #[cfg(unix)]
    fn fake_cargo(dir: &Path, name: &str, body: &str) -> PathBuf {
        use crate::sys::fs::PermissionsExt;
        let fake = dir.join(name);
        std::fs::write(&fake, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        fake
    }

    /// The pre-check and the fetch resolve as the build will: with the run's leading
    /// `+toolchain` and its `--config` and `-Z` options (before `--`, as given), in the dir the
    /// run starts in (`-C`), so cargo reads the same config files, those between a member dir
    /// and the workspace root included.
    #[cfg(unix)]
    #[test]
    fn precheck_and_fetch_resolve_like_the_build() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        let member = root.join("m");
        std::fs::create_dir_all(&member).unwrap();
        let log = t.path().join("log");
        let fake = fake_cargo(
            t.path(),
            "cargo",
            &format!("echo \"$(pwd -P)|$*\" >> {}\n", log.display()),
        );
        let args = a(&[
            "+nightly",
            "-C",
            member.to_str().unwrap(),
            "--config",
            "patch.x=1",
            "build",
            "-Zfoo",
            "--config=a=1",
            "-Z",
            "bar",
            "--",
            "--config",
            "no",
        ]);
        assert!(resolves_offline(&root, fake.as_os_str(), &args));
        assert!(run_fetch(&root, fake.as_os_str(), &args));
        let (dir, manifest) = (member.canonicalize().unwrap(), root.join("Cargo.toml"));
        let globals = "--config patch.x=1 -Zfoo --config=a=1 -Z bar";
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!(
                "{d}|+nightly metadata --offline --locked --all-features --format-version 1 \
                 {globals} --manifest-path {m}\n\
                 {d}|+nightly fetch --locked {globals} --manifest-path {m}\n",
                d = dir.display(),
                m = manifest.display()
            )
        );
    }

    /// A failed fetch is remembered for its checkout, `Cargo.lock` and options, so the
    /// runs queued behind it (or started soon after) build online at once instead of each
    /// failing the same fetch in turn; a changed `Cargo.lock`, or the memory's age, fetches
    /// again. A successful fetch clears it.
    #[cfg(unix)]
    #[test]
    fn failed_fetch_remembered_until_the_lock_changes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        put(&root.join("Cargo.lock"), "version = 4\n# v1\n");
        let state = t.path().join("state");
        let log = t.path().join("log");
        let exit = t.path().join("fetch-exit");
        std::fs::write(&exit, "101").unwrap();
        let fake = fake_cargo(
            t.path(),
            "cargo",
            &format!(
                "echo \"$1\" >> {log}\ncase \"$1\" in fetch) exit $(cat {exit});; esac\nexit 101\n",
                log = log.display(),
                exit = exit.display()
            ),
        );
        let fetches = || {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter(|l| *l == "fetch")
                .count()
        };
        let run = |args: &[&str]| ensure_fetched(&root, fake.as_os_str(), &state, &a(args));
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(fetches(), 1);
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(run(&["check"]), Net::Online);
        assert_eq!(fetches(), 1, "the failure is remembered");
        // Other options resolve otherwise: they fetch.
        assert_eq!(run(&["--config", "patch.x=1", "build"]), Net::Online);
        assert_eq!(fetches(), 2);
        put(&root.join("Cargo.lock"), "version = 4\n# v2\n");
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(fetches(), 3, "a changed Cargo.lock fetches again");
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(fetches(), 3);
        // An old memory is forgotten.
        let old =
            std::time::SystemTime::now() - FETCH_FAILED_FOR - std::time::Duration::from_secs(1);
        for e in std::fs::read_dir(state.join(FETCH_FAILED_DIR)).unwrap() {
            let f = File::options().write(true).open(e.unwrap().path()).unwrap();
            f.set_modified(old).unwrap();
        }
        std::fs::write(&exit, "0").unwrap();
        assert_eq!(run(&["build"]), Net::Fetched);
        assert_eq!(fetches(), 4, "an old memory is forgotten");
        std::fs::write(&exit, "101").unwrap();
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(run(&["build"]), Net::Online);
        assert_eq!(fetches(), 5);
    }

    // ---------------------------------------------------------------------------------------

    const IDX: &str = "index.crates.io-1949cf8c6b5b557f";

    fn put(p: &Path, body: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    /// A fake real `CARGO_HOME` under `root`: an index, crate files, config, and `serde-1.0.0`
    /// and `libc-0.2.0` extracted under [`IDX`].
    fn fake_home(root: &Path) -> PathBuf {
        let real = root.join("real");
        put(
            &real.join("registry/index").join(IDX).join("config.json"),
            "{}",
        );
        put(
            &real
                .join("registry/cache")
                .join(IDX)
                .join("serde-1.0.0.crate"),
            "crate",
        );
        put(&real.join("config.toml"), "[net]\n");
        for pkg in ["serde-1.0.0", "libc-0.2.0"] {
            let dir = real.join("registry/src").join(IDX).join(pkg);
            put(&dir.join("src/lib.rs"), "// real\n");
            put(&dir.join(".cargo-ok"), CARGO_OK);
        }
        real
    }

    fn reg(name: &str, version: &str) -> RegistryPkg {
        RegistryPkg {
            name: name.into(),
            version: version.into(),
            source: "registry+https://github.com/rust-lang/crates.io-index".into(),
        }
    }

    fn locked(pkgs: &[(&str, &str)]) -> Locked {
        Locked {
            registry: pkgs.iter().map(|(n, v)| reg(n, v)).collect(),
            git: vec![],
        }
    }

    /// Every file under `dir` (links not followed) with its contents.
    fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut v = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                v.extend(tree(&e.path()));
            } else if t.is_file() {
                v.push((e.path(), std::fs::read(e.path()).unwrap()));
            }
        }
        v.sort();
        v
    }

    fn is_link(p: &Path) -> bool {
        std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink())
    }

    #[test]
    fn locked_packages_reads_registry_and_git_skips_path() {
        let t = tempfile::tempdir().unwrap();
        let lock = t.path().join("Cargo.lock");
        put(
            &lock,
            "version = 4\n\n\
             [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n\
             [[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"00\"\n\n\
             [[package]]\nname = \"x\"\nversion = \"0.2.0\"\nsource = \"sparse+https://r.example/\"\n\n\
             [[package]]\nname = \"g\"\nversion = \"0.3.0\"\n\
             source = \"git+https://github.com/o/Repo.git?branch=main#0123456789abcdef\"\n",
        );
        let l = locked_packages(&lock).unwrap();
        assert_eq!(
            l.registry,
            [
                reg("serde", "1.0.0"),
                RegistryPkg {
                    name: "x".into(),
                    version: "0.2.0".into(),
                    source: "sparse+https://r.example/".into()
                }
            ]
        );
        assert_eq!(
            l.git,
            [GitPkg {
                name: "g".into(),
                url: "https://github.com/o/Repo.git".into(),
                rev: "0123456789abcdef".into()
            }]
        );
        put(&lock, "version = 4\n");
        assert_eq!(locked_packages(&lock).unwrap(), Locked::default());
        // Unknown kinds fail closed.
        put(
            &lock,
            "[[package]]\nname = \"y\"\nversion = \"1.0.0\"\nsource = \"weird+x\"\n",
        );
        assert!(locked_packages(&lock).is_err());
        assert!(locked_packages(&t.path().join("missing.lock")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn overlay_links_packages_not_src_dir() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let before = tree(&real);
        let state = t.path().join("state");
        let ov = overlay(&real, &state, &locked(&[("serde", "1.0.0")]), 100)
            .unwrap()
            .expect("an overlay");
        assert!(ov.dir.starts_with(state.join(OVERLAY_DIR)));
        let src = ov.dir.join("registry/src");
        for d in [&src, &src.join(IDX)] {
            let m = std::fs::symlink_metadata(d).unwrap();
            assert!(m.is_dir() && !m.file_type().is_symlink(), "{}", d.display());
        }
        let pkg = src.join(IDX).join("serde-1.0.0");
        assert!(is_link(&pkg));
        assert_eq!(
            std::fs::read_link(&pkg).unwrap(),
            real.join("registry/src").join(IDX).join("serde-1.0.0")
        );
        assert!(
            !src.join(IDX).join("libc-0.2.0").exists(),
            "only locked packages"
        );
        for name in ["registry/index", "registry/cache", "config.toml"] {
            assert!(is_link(&ov.dir.join(name)), "{name}");
            assert_eq!(
                std::fs::read_link(ov.dir.join(name)).unwrap(),
                real.join(name)
            );
        }
        for absent in ["git", "credentials.toml", "bin"] {
            assert!(!ov.dir.join(absent).exists(), "{absent}");
        }
        assert_eq!(ov.home(), ov.dir.as_path());
        let dir = ov.dir.clone();
        drop(ov);
        assert!(!dir.exists());
        assert_eq!(tree(&real), before, "no link target removed");
    }

    /// What the config in `CARGO_HOME` includes by a relative path is found from the overlay.
    #[cfg(unix)]
    #[test]
    fn overlay_has_the_files_its_config_includes() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let state = t.path().join("state");
        put(&t.path().join("abs.toml"), "");
        put(
            &real.join("config.toml"),
            &format!(
                "include = [\"a.toml\", {{ path = \"sub/b.toml\", optional = true }}, \
                 {{ path = \"none.toml\", optional = true }}, \"bin/d.toml\", {:?}]\n",
                t.path().join("abs.toml")
            ),
        );
        put(&real.join("a.toml"), "");
        put(&real.join("sub/b.toml"), "include = \"c.toml\"\n");
        put(&real.join("sub/c.toml"), "[net]\nretry = 7\n");
        put(&real.join("bin/d.toml"), "");
        let none = Locked::default();
        let ov = overlay(&real, &state, &none, 100).unwrap().unwrap();
        for f in ["a.toml", "sub/b.toml", "sub/c.toml", "bin/d.toml"] {
            let (there, here) = (real.join(f), ov.dir.join(f));
            assert_eq!(here.canonicalize().unwrap(), there.canonicalize().unwrap());
        }
        assert!(std::fs::symlink_metadata(ov.dir.join("none.toml")).is_err());
        drop(ov);
        assert!(real.join("sub/c.toml").is_file(), "no link target removed");
        // Beside the overlay there is another dir than beside the real one.
        put(&t.path().join("up.toml"), "");
        put(&real.join("a.toml"), "include = \"../up.toml\"\n");
        assert!(overlay(&real, &state, &none, 100).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn overlay_refused_when_a_package_is_not_extracted() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let state = t.path().join("state");
        let both = locked(&[("serde", "1.0.0"), ("libc", "0.2.0")]);
        assert!(overlay(&real, &state, &both, 100).unwrap().is_some());
        let ok = real
            .join("registry/src")
            .join(IDX)
            .join("libc-0.2.0/.cargo-ok");
        // An old-format `.cargo-ok` makes cargo extract again.
        std::fs::write(&ok, "ok").unwrap();
        assert!(overlay(&real, &state, &both, 100).unwrap().is_none());
        std::fs::remove_file(&ok).unwrap();
        assert!(overlay(&real, &state, &both, 100).unwrap().is_none());
        let other = locked(&[("serde", "1.0.1")]);
        assert!(overlay(&real, &state, &other, 100).unwrap().is_none());
        // A git package needs its checkout.
        let g = GitPkg {
            name: "g".into(),
            url: "https://github.com/o/Repo.git".into(),
            rev: "0123456789abcdef".into(),
        };
        let with_git = Locked {
            registry: vec![],
            git: vec![g],
        };
        assert!(overlay(&real, &state, &with_git, 100).unwrap().is_none());
        // A fork's checkout of the same commit (another hash) isn't ours.
        put(
            &real.join("git/checkouts/repo-5f2b1c00deadbeef/0123456/.cargo-ok"),
            "",
        );
        assert!(overlay(&real, &state, &with_git, 100).unwrap().is_none());
        let ident = git_ident("https://github.com/o/Repo.git").unwrap();
        put(
            &real
                .join("git/checkouts")
                .join(ident)
                .join("0123456/.cargo-ok"),
            "",
        );
        let ov = overlay(&real, &state, &with_git, 100).unwrap().unwrap();
        assert!(is_link(&ov.dir.join("git")));
        // Nothing left behind by the refusals.
        drop(ov);
        assert_eq!(
            std::fs::read_dir(state.join(OVERLAY_DIR)).unwrap().count(),
            0
        );
    }

    /// Cargo's name for a git repository's dirs, as cargo 1.100.1 made them (the
    /// first two, recorded from real runs) and canonicalized the way cargo does: the url's
    /// trailing `/` and `.git` dropped, a github.com path lower-cased under `https`. A url this
    /// can't canonicalize as cargo would gets no name (no overlay).
    #[cfg(unix)]
    #[test]
    fn git_ident_is_cargos() {
        assert_eq!(
            git_ident("file:///tmp/t9b-git.nhJI/repo").as_deref(),
            Some("repo-d505e2241bb6b29d")
        );
        assert_eq!(
            git_ident("file:///tmp/t9b-git.nhJI/other.git/").as_deref(),
            Some("other-5baaa0322fa9b09b")
        );
        let id = |u: &str| git_ident(u).unwrap();
        assert_eq!(
            id("file:///tmp/t9b-git.nhJI/other"),
            id("file:///tmp/t9b-git.nhJI/other.git")
        );
        assert_eq!(
            id("https://github.com/o/Repo.git"),
            id("https://github.com/o/repo")
        );
        assert_eq!(
            id("http://github.com/o/repo"),
            id("https://github.com/o/repo")
        );
        assert!(id("https://github.com/o/repo").starts_with("repo-"));
        assert_ne!(
            id("https://github.com/a/foo"),
            id("https://github.com/b/foo")
        );
        assert_ne!(
            id("https://example.com/o/Repo"),
            id("https://example.com/o/repo")
        );
        assert!(id("ssh://git@github.com/o/repo.git").starts_with("repo-"));
        for no in [
            "https://example.com/o/a%20b",
            "https://example.com:8443/o/r",
            "https://Example.com/o/r",
            "https://u:pw@example.com/o/r",
            "no-scheme/o/r",
            // `.` and `..` segments, which the `url` crate resolves.
            "https://example.com/o/../r",
            "https://example.com/./r",
            "file:///tmp/t/..",
        ] {
            assert_eq!(git_ident(no), None, "{no}");
        }
    }

    /// [`git_ident`] names the dirs the cargo on `PATH` makes, for a local git
    /// repository fetched into a temp `CARGO_HOME` (a cargo that gets overlays: another may
    /// hash otherwise).
    #[cfg(unix)]
    #[test]
    fn git_ident_matches_real_cargo() {
        let t = tempfile::tempdir().unwrap();
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        if !cargo_minor(&cargo, &[], t.path()).is_some_and(overlay_cargo) {
            eprintln!("skipped: a cargo that gets no overlay");
            return;
        }
        let repo = t.path().join("Some_Repo.git");
        put(
            &repo.join("Cargo.toml"),
            "[package]\nname = \"gd\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        put(&repo.join("src/lib.rs"), "");
        let git = |args: &[&str]| {
            let st = crate::test_util::without_git_env(&mut Command::new("git"))
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(&repo)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "i"]);
        let url = format!("file://{}/", repo.display());
        let app = t.path().join("app");
        put(
            &app.join("Cargo.toml"),
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\ngd = {{ git = \"{url}\" }}\n"
            ),
        );
        put(&app.join("src/main.rs"), "fn main() {}\n");
        let home = t.path().join("cargo-home");
        let st = Command::new(&cargo)
            .args(["fetch", "-q"])
            .current_dir(&app)
            .env("CARGO_HOME", &home)
            .env_remove("CARGO_TARGET_DIR")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success());
        let made: Vec<String> = std::fs::read_dir(home.join("git/checkouts"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(made, [git_ident(&url).unwrap()]);
        let locked = locked_packages(&app.join("Cargo.lock")).unwrap();
        assert!(checked_out(&home, &locked.git[0]));
    }

    /// Under `test-hooks`, the harness's developer `CARGO_HOME` and the account's own
    /// `~/.cargo` (by the password database, whatever `HOME` says) are the user's; a temp one
    /// isn't. `overlay` refuses those.
    #[cfg(feature = "test-hooks")]
    #[cfg(unix)]
    #[test]
    fn users_cargo_home_is_recognized() {
        let t = tempfile::tempdir().unwrap();
        let mine = t.path().join("dev-cargo-home");
        std::fs::create_dir_all(&mine).unwrap();
        let named = |k: &str| (k == "MMRC_TEST_REAL_CARGO_HOME").then(|| mine.clone().into());
        assert!(users_cargo_home(&mine, &named));
        let spelled = PathBuf::from(format!("{}/./", mine.display()));
        assert!(users_cargo_home(&spelled, &named));
        assert!(!users_cargo_home(&t.path().join("other"), &named));
        assert!(!users_cargo_home(&mine, &|_| None));
        // SAFETY: as in `users_cargo_home`.
        let account = unsafe {
            let pw = libc::getpwuid(libc::getuid());
            let dir = std::ffi::CStr::from_ptr((*pw).pw_dir);
            PathBuf::from(dir.to_str().unwrap()).join(".cargo")
        };
        assert!(users_cargo_home(&account, &|_| None));
    }

    #[cfg(unix)]
    #[test]
    fn overlay_refused_outside_tested_cargo() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let state = t.path().join("state");
        let l = locked(&[("serde", "1.0.0")]);
        for minor in [99, 102, 0] {
            assert!(
                overlay(&real, &state, &l, minor).unwrap().is_none(),
                "{minor}"
            );
        }
        for minor in [100, 101] {
            assert!(
                overlay(&real, &state, &l, minor).unwrap().is_some(),
                "{minor}"
            );
        }
    }

    /// A cargo that decided to extract again (it removes the package dir, then unpacks)
    /// replaces the overlay's link, never the shared tree.
    #[cfg(unix)]
    #[test]
    fn re_extraction_cannot_touch_shared_src() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let before = tree(&real.join("registry/src"));
        let ov = overlay(
            &real,
            &t.path().join("state"),
            &locked(&[("serde", "1.0.0")]),
            100,
        )
        .unwrap()
        .unwrap();
        let pkg = ov.dir.join("registry/src").join(IDX).join("serde-1.0.0");
        std::fs::remove_dir_all(&pkg).unwrap();
        put(&pkg.join("src/lib.rs"), "// extracted again\n");
        put(&pkg.join(".cargo-ok"), CARGO_OK);
        assert_eq!(tree(&real.join("registry/src")), before);
        drop(ov);
        assert_eq!(tree(&real.join("registry/src")), before);
    }

    /// Overlays are `<pid>-<start>-<n>`; one whose pid is alive but started at another
    /// time (a reused pid) is removed, as is one whose pid is gone; the live one is kept.
    #[cfg(unix)]
    #[test]
    fn overlay_named_by_pid_and_start_time() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let state = t.path().join("state");
        let root = state.join(OVERLAY_DIR);
        let pid = std::process::id();
        let start = start_time(pid as crate::sys::Pid).unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_pid = gone.id();
        gone.wait().unwrap();
        let live = root.join(format!("{pid}-{start}-77"));
        let reused = root.join(format!("{pid}-{}-0", start + 1));
        let dead = root.join(format!("{gone_pid}-{start}-0"));
        let other = root.join("not-an-overlay");
        for d in [&live, &reused, &dead, &other] {
            put(&d.join("registry/src/x"), "");
        }
        let ov = overlay(&real, &state, &Locked::default(), 100)
            .unwrap()
            .unwrap();
        let name = ov.dir.file_name().unwrap().to_str().unwrap().to_string();
        let parts: Vec<&str> = name.split('-').collect();
        assert_eq!(parts[..2], [pid.to_string(), start.to_string()]);
        assert!(live.exists() && other.exists());
        assert!(!reused.exists(), "pid alive, other start time");
        assert!(!dead.exists(), "pid gone");
        let second = overlay(&real, &state, &Locked::default(), 100)
            .unwrap()
            .unwrap();
        assert_ne!(second.dir, ov.dir, "a new <n> each time");
    }

    /// A relative `CARGO_HOME` is relative to the dir cargo runs in, an absolute one to none.
    #[test]
    fn a_relative_cargo_home_starts_where_cargo_runs() {
        let t = tempfile::tempdir().unwrap();
        let home = |v: PathBuf| {
            real_cargo_home_in(t.path(), &|k| {
                (k == "CARGO_HOME").then(|| v.clone().into_os_string())
            })
        };
        assert_eq!(home("home".into()), t.path().join("home"));
        assert_eq!(home(t.path().join("x")), t.path().join("x"));
    }

    /// The stable path cargo gets points at the overlay while it lives, then at the real
    /// `CARGO_HOME`; the environment names both.
    #[cfg(unix)]
    #[test]
    fn overlay_link_points_back_at_the_real_home() {
        let t = tempfile::tempdir().unwrap();
        let real = fake_home(t.path());
        let link = t.path().join("slot-0.cargo-home");
        crate::sys::fs::symlink(t.path().join("stale"), &link).unwrap();
        let mut ov = overlay(
            &real,
            &t.path().join("state"),
            &locked(&[("serde", "1.0.0")]),
            100,
        )
        .unwrap()
        .unwrap();
        ov.link_at(&link).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), ov.dir);
        assert_eq!(ov.home(), link.as_path());
        assert_eq!(
            ov.env(),
            [
                ("CARGO_HOME", link.as_path()),
                (crate::key::REAL_CARGO_HOME_VAR, real.as_path())
            ]
        );
        let via = link
            .join("registry/src")
            .join(IDX)
            .join("serde-1.0.0/src/lib.rs");
        assert_eq!(std::fs::read_to_string(&via).unwrap(), "// real\n");
        drop(ov);
        assert_eq!(std::fs::read_link(&link).unwrap(), real);
        assert_eq!(std::fs::read_to_string(&via).unwrap(), "// real\n");
    }

    /// Runs `sql` on `db` with the SQLite CLI; a test that needs one skips without it.
    fn sqlite(db: &Path, sql: &str) -> String {
        let o = Command::new(sqlite3().unwrap())
            .arg(db)
            .arg(sql)
            .output()
            .unwrap();
        assert!(o.status.success(), "{sql}: {o:?}");
        String::from_utf8(o.stdout).unwrap()
    }

    /// The `.global-cache` schema as the cargo on PATH writes it, in a temp `CARGO_HOME`.
    fn cargo_global_cache_schema(t: &Path) -> String {
        let ws = t.join("schema-ws");
        put(
            &ws.join("Cargo.toml"),
            "[package]\nname = \"s\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        put(&ws.join("src/lib.rs"), "");
        let home = t.join("schema-home");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let o = Command::new(cargo)
            .args(["metadata", "--offline", "--format-version", "1"])
            .current_dir(&ws)
            .env("CARGO_HOME", &home)
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        let db = home.join(".global-cache");
        let v: i64 = sqlite(&db, "PRAGMA user_version;").trim().parse().unwrap();
        if cargo_minor("cargo".as_ref(), &[], &ws).is_some_and(overlay_cargo) {
            assert_eq!(v, GLOBAL_CACHE_VERSION, "cargo's schema version");
        }
        sqlite(&db, ".schema")
    }

    /// Two files with cargo 1.100's schema and user_version, made by sqlite3.
    fn global_caches(t: &Path, version: i64) -> (PathBuf, PathBuf) {
        let schema = cargo_global_cache_schema(t);
        let (real, ours) = (t.join("real"), t.join("ov"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&ours).unwrap();
        for (dir, v) in [(&real, GLOBAL_CACHE_VERSION), (&ours, version)] {
            let schema: String = schema
                .lines()
                .filter(|l| !l.contains("sqlite_sequence"))
                .collect::<Vec<_>>()
                .join("\n");
            sqlite(
                &dir.join(".global-cache"),
                &format!("{schema}\nPRAGMA user_version = {v};"),
            );
        }
        let real_db = real.join(".global-cache");
        sqlite(
            &real_db,
            "INSERT INTO registry_index VALUES (1, 'idx', 100);\
             INSERT INTO registry_crate VALUES (1, 'a-1.0.0.crate', 10, 100);\
             INSERT INTO registry_crate VALUES (1, 'b-1.0.0.crate', 10, 300);\
             INSERT INTO registry_src VALUES (1, 'a-1.0.0', NULL, 100);\
             INSERT INTO git_db VALUES (1, 'repo-abc', 100);\
             INSERT INTO git_checkout VALUES (1, 'repo-abc/1234567', NULL, 300);",
        );
        sqlite(
            &ours.join(".global-cache"),
            "INSERT INTO registry_index VALUES (5, 'idx', 200);\
             INSERT INTO registry_crate VALUES (5, 'a-1.0.0.crate', 10, 200);\
             INSERT INTO registry_crate VALUES (5, 'b-1.0.0.crate', 10, 200);\
             INSERT INTO registry_crate VALUES (5, 'c-1.0.0.crate', 3, 200);\
             INSERT INTO registry_src VALUES (5, 'a-1.0.0', NULL, 200);\
             INSERT INTO git_db VALUES (9, 'repo-abc', 200);\
             INSERT INTO git_checkout VALUES (9, 'repo-abc/1234567', NULL, 200);",
        );
        (real, ours)
    }

    /// After the run the overlay's usage reaches the real `.global-cache`: a later use
    /// wins (overlay 200 over real 100; real 300 stays over overlay 200), rows are matched by
    /// name whatever their ids, and new ones are added.
    #[cfg(unix)]
    #[test]
    fn overlay_usage_merged_into_real_global_cache() {
        if sqlite3().is_none() {
            crate::test_util::skip("no sqlite3");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let (real, ours) = global_caches(t.path(), GLOBAL_CACHE_VERSION);
        let ov = Overlay {
            dir: ours,
            real: real.clone(),
            link: None,
        };
        let state = t.path().join("state");
        assert!(ov.merge_usage(&state));
        let db = real.join(".global-cache");
        let q = |sql: &str| sqlite(&db, sql).trim().to_string();
        assert_eq!(
            q("SELECT timestamp FROM registry_index WHERE name = 'idx'"),
            "200"
        );
        assert_eq!(
            q("SELECT registry_id, name, timestamp FROM registry_crate ORDER BY name"),
            "1|a-1.0.0.crate|200\n1|b-1.0.0.crate|300\n1|c-1.0.0.crate|200"
        );
        assert_eq!(q("SELECT timestamp FROM registry_src"), "200");
        assert_eq!(q("SELECT id, timestamp FROM git_db"), "1|200");
        assert_eq!(q("SELECT git_id, timestamp FROM git_checkout"), "1|300");
        assert_eq!(overlay_gc_unrecorded(&state), 0);
        assert!(
            real.join(".package-cache").exists(),
            "merged under its lock"
        );
        std::mem::forget(ov);
    }

    /// A `.global-cache` of another schema version is never written; the run is counted.
    #[cfg(unix)]
    #[test]
    fn overlay_gc_skipped_on_unknown_schema() {
        if sqlite3().is_none() {
            crate::test_util::skip("no sqlite3");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let (real, ours) = global_caches(t.path(), GLOBAL_CACHE_VERSION + 1);
        let db = real.join(".global-cache");
        let before = std::fs::read(&db).unwrap();
        let ov = Overlay {
            dir: ours,
            real: real.clone(),
            link: None,
        };
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        assert!(!ov.merge_usage(&state));
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "the real file is unchanged"
        );
        assert_eq!(overlay_gc_unrecorded(&state), 1);
        assert!(!ov.merge_usage(&state));
        assert_eq!(overlay_gc_unrecorded(&state), 2);
        std::mem::forget(ov);
    }

    /// A real `.package-cache` held by another (a cargo downloading) never makes a finished
    /// run wait: its usage is left pending at once, not counted unrecorded, and merged by the
    /// next pass that finds the lock free, which empties the pending dir. Builds holding
    /// `.package-cache-mutate` shared don't hold the merge up.
    #[cfg(unix)]
    #[test]
    fn busy_download_lock_leaves_usage_pending() {
        if sqlite3().is_none() {
            crate::test_util::skip("no sqlite3");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let (real, ours) = global_caches(t.path(), GLOBAL_CACHE_VERSION);
        let building = crate::pool::open_lock(&real.join(".package-cache-mutate")).unwrap();
        assert!(crate::pool::flock(&building, crate::sys::LOCK_SH));
        let held = crate::pool::open_lock(&real.join(".package-cache")).unwrap();
        assert!(crate::pool::flock(&held, crate::sys::LOCK_EX));
        let ov = Overlay {
            dir: ours.clone(),
            real: real.clone(),
            link: None,
        };
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let started = std::time::Instant::now();
        assert!(ov.merge_usage(&state));
        let took = started.elapsed();
        // Waits out its patience, then moves on: not a build's whole lock wait.
        assert!(
            took < MUTATE_LOCK_PATIENCE + std::time::Duration::from_secs(1),
            "{took:?}"
        );
        assert_eq!(overlay_gc_unrecorded(&state), 0);
        assert!(!ours.join(GLOBAL_CACHE).exists(), "moved, not copied");
        assert_eq!(pending_entries(&state, true).len(), 1);
        let db = real.join(GLOBAL_CACHE);
        let q = |sql: &str| sqlite(&db, sql).trim().to_string();
        assert_eq!(q("SELECT timestamp FROM registry_index"), "100");
        // Still busy: the daemon's pass tries within its wait, then leaves it.
        merge_pending(&state, std::time::Duration::from_millis(100));
        assert_eq!(pending_entries(&state, true).len(), 1);
        drop(held);
        // A concurrent test's child may hold an inherited copy of the lock for a moment
        // after the drop: the pass waits for it, as the daemon's does.
        merge_pending(&state, std::time::Duration::from_secs(2));
        assert_eq!(q("SELECT timestamp FROM registry_index"), "200");
        assert_eq!(
            q("SELECT registry_id, name, timestamp FROM registry_crate ORDER BY name"),
            "1|a-1.0.0.crate|200\n1|b-1.0.0.crate|300\n1|c-1.0.0.crate|200"
        );
        assert!(pending_entries(&state, true).is_empty());
        assert_eq!(overlay_gc_unrecorded(&state), 0);
        std::mem::forget(ov);
    }

    /// A run that finds the lock free merges its own usage and runs left
    /// pending for the same `CARGO_HOME`; pending usage too old, or past the cap, is given up
    /// and counted.
    #[cfg(unix)]
    #[test]
    fn pending_usage_merged_by_a_later_run_or_given_up() {
        if sqlite3().is_none() {
            crate::test_util::skip("no sqlite3");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let (real, ours) = global_caches(t.path(), GLOBAL_CACHE_VERSION);
        let state = t.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        // An earlier run's usage, left pending (a copy of the overlay's file).
        let earlier = t.path().join("earlier");
        std::fs::create_dir_all(&earlier).unwrap();
        std::fs::copy(ours.join(GLOBAL_CACHE), earlier.join(GLOBAL_CACHE)).unwrap();
        defer_usage(&state, &earlier, &real, OsStr::new("1-2-0")).unwrap();
        // An entry for another CARGO_HOME stays.
        let other = t.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::copy(ours.join(GLOBAL_CACHE), other.join(GLOBAL_CACHE)).unwrap();
        defer_usage(
            &state,
            &other,
            &t.path().join("elsewhere"),
            OsStr::new("3-4-0"),
        )
        .unwrap();
        let ov = Overlay {
            dir: ours,
            real,
            link: None,
        };
        assert!(ov.merge_usage(&state));
        let left: Vec<PathBuf> = pending_entries(&state, true)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(left, [state.join(USAGE_PENDING).join("3-4-0")]);
        assert_eq!(overlay_gc_unrecorded(&state), 0);
        // Too old: given up, counted, with why.
        let old =
            std::time::SystemTime::now() - PENDING_MAX_AGE - std::time::Duration::from_secs(60);
        File::open(&left[0]).unwrap().set_modified(old).unwrap();
        merge_pending(&state, std::time::Duration::ZERO);
        assert!(pending_entries(&state, true).is_empty());
        assert_eq!(overlay_gc_unrecorded(&state), 1);
        assert!(
            overlay_gc_failure(&state)
                .unwrap()
                .contains("waited too long")
        );
        std::mem::forget(ov);
    }

    /// The merge's sqlite3 is found on PATH (an executable file), else in /usr/bin.
    #[cfg(unix)]
    #[test]
    fn sqlite3_found_on_path() {
        use crate::sys::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let (bin, plain) = (t.path().join("bin"), t.path().join("plain"));
        put(&bin.join("sqlite3"), "#!/bin/sh\n");
        std::fs::set_permissions(bin.join("sqlite3"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        put(&plain.join("sqlite3"), "not executable");
        let path = std::env::join_paths([&plain, &bin]).unwrap();
        assert_eq!(sqlite3_in(Some(&path)), Some(bin.join("sqlite3")));
        let usr = Path::new("/usr/bin/sqlite3")
            .is_file()
            .then(|| PathBuf::from("/usr/bin/sqlite3"));
        assert_eq!(sqlite3_in(Some(plain.as_os_str())), usr);
        assert_eq!(sqlite3_in(None), usr);
    }

    /// A failed merge is counted with its cause, for doctor; a later merge that works
    /// clears the cause and keeps the count.
    #[test]
    fn unrecorded_runs_keep_their_cause() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        assert_eq!(overlay_gc_failure(state), None);
        recorded_again(state);
        assert!(!state.join(OVERLAY_GC_UNRECORDED).exists());
        count_unrecorded(state, "no sqlite3\nanywhere");
        count_unrecorded(state, "no sqlite3 on PATH");
        assert_eq!(overlay_gc_unrecorded(state), 2);
        assert_eq!(
            overlay_gc_failure(state).as_deref(),
            Some("no sqlite3 on PATH")
        );
        recorded_again(state);
        assert_eq!(overlay_gc_unrecorded(state), 2);
        assert_eq!(overlay_gc_failure(state), None);
        // A file with the count only reads as no failure.
        std::fs::write(state.join(OVERLAY_GC_UNRECORDED), "7\n").unwrap();
        assert_eq!(overlay_gc_unrecorded(state), 7);
        assert_eq!(overlay_gc_failure(state), None);
    }

    #[cfg(unix)]
    #[test]
    fn cargo_minor_parses_cargo_v() {
        use crate::sys::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let fake = t.path().join("cargo");
        put(
            &fake,
            "#!/bin/sh\necho \"$1 $2\" > \"$(dirname \"$0\")/argv\"\necho 'cargo 1.100.1 (3acc79c0c 2026-11-05)'\n",
        );
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let minor = |args: &[&str]| cargo_minor(fake.as_os_str(), &a(args), t.path());
        assert_eq!(minor(&["build"]), Some(100));
        assert_eq!(
            std::fs::read_to_string(t.path().join("argv")).unwrap(),
            "-V \n"
        );
        assert_eq!(minor(&["+nightly", "build"]), Some(100));
        assert_eq!(
            std::fs::read_to_string(t.path().join("argv")).unwrap(),
            "+nightly -V\n"
        );
        put(&fake, "#!/bin/sh\necho 'cargo 2.0.0'\n");
        assert_eq!(minor(&[]), None);
        assert_eq!(
            cargo_minor("/nonexistent/cargo".as_ref(), &[], t.path()),
            None
        );
    }
}
