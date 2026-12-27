//! The upgrade a machine makes of itself to an admin's mmrc, whatever its OS and CPU, never
//! downgrading; the admin asks for it over the upgrade exchange
//! ([`crate::farm::upgrade_exchange`]). First its installed mmrc is asked for its version
//! (`--version --protocols`) and its `remote_admin`: one that can't say, is newer, or is
//! view-only is refused before anything changes. Then, in order:
//!
//! - (c) the same OS and CPU as the admin ([`platform`], and an OS major at least the
//!   admin's): the admin's binary, copied to a `mmrc.new.*` beside the binary, checked and
//!   swapped in (on Windows the binary moves aside first when it can't be replaced in place);
//! - (a) the admin's exact version is published (a release build, and mmrc is on crates.io:
//!   setup's `PUBLISHED`): `cargo install mmrc --version <it> --locked`, with this machine's
//!   own cargo;
//! - (b) otherwise (a dev build, a fork, no internet, or (a) failed): the admin's source, the
//!   `git archive` of its build's commit, and `cargo install --path` of it.
//!
//! Then a check that the installed mmrc reports the admin's build, and a refresh of mmrc's own
//! pieces (`mmrc service refresh`): never `setup --yes`, which would answer this machine's own
//! questions. Every step goes through a [`Runner`], so tests inject one (never a real
//! `cargo install`). No step runs a shell: each runs a program (the target's mmrc, cargo, tar)
//! or works on files, so the same steps run on macOS, Linux and Windows.

use std::cmp::Ordering;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Copies and source dirs a lost connection left behind go once they are this old.
const LEFT_BEHIND: Duration = Duration::from_secs(86_400);

/// The machine an upgrade is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    /// The mmrc binary its daemon stands for: the one replaced.
    pub bin: String,
    /// Where a source sent to it is unpacked to be built (a dir of its own for each build).
    pub work: PathBuf,
}

impl Target {
    /// The `cargo install --root` that puts mmrc at [`Target::bin`]: the dir above its `bin`
    /// dir, when it is mmrc's program there (`mmrc`, `mmrc.exe` on Windows).
    pub fn install_root(&self) -> Result<String, String> {
        let b = Path::new(&self.bin);
        let dir = b.parent().filter(|d| d.file_name() == Some("bin".as_ref()));
        match dir.and_then(Path::parent) {
            Some(root) if crate::sys::fs::is_program_named(b, "mmrc") => {
                Ok(root.display().to_string())
            }
            _ => Err(format!(
                "{} is not a cargo install (<root>/bin/{}): cargo cannot replace it",
                self.bin,
                crate::sys::fs::exe_name("mmrc")
            )),
        }
    }
}

/// How the new mmrc gets to the target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    /// (c) The viewer's binary, copied.
    Copy,
    /// (a) `cargo install mmrc --version <v> --locked`.
    Published(String),
    /// (b) The viewer's source, built there.
    Source,
}

impl Method {
    pub fn describe(&self) -> String {
        match self {
            Method::Copy => "copying this machine's binary".into(),
            Method::Published(v) => format!("cargo install mmrc --version {v} --locked"),
            Method::Source => "building this mmrc's source there (cargo install --path)".into(),
        }
    }
}

/// What the target's login shell has (setup's gathering): its cargo, and the toolchain homes
/// a service installed there must keep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoginEnv {
    pub cargo: Option<String>,
    pub rustup_home: Option<String>,
    pub brew_prefix: Option<String>,
}

/// Variables set for a program a step runs: (name, value).
pub type Env = [(String, String)];

/// What runs the upgrade's steps.
pub trait Runner: Send + Sync {
    /// [`platform`]: of this machine (`None`: the admin's, as it said) or of `t`.
    fn facts(&self, t: Option<&Target>) -> Result<(String, u32), String>;
    /// `t`'s login environment (a daemon's `PATH` may not have its cargo).
    fn login_env(&self, t: &Target) -> Result<LoginEnv, String>;
    /// Run program `words[0]` with the rest of `words` as its arguments on `t`, `env` set for
    /// it and stdin from `input`, returning its output; `what` names the step in an error.
    fn run(
        &self,
        t: &Target,
        what: &str,
        words: &[&str],
        env: &Env,
        input: Option<File>,
    ) -> Result<String, String>;
    /// The definition of `t`'s mmrc service as installed ("" when there is none).
    fn service(&self, t: &Target) -> Result<String, String>;
    /// The binary to replace, when the runner names it (else the daemon's own).
    fn bin(&self) -> Option<String> {
        None
    }
    /// The admin's binary.
    fn own_binary(&self) -> Result<File, String>;
    /// A tar of the admin's source: exactly the commit of its build.
    fn source_tar(&self) -> Result<File, String>;
    /// Write `f` beside `t`'s binary as the new file `name` ([`place`]): the copy's path.
    fn place(&self, t: &Target, name: &str, f: File) -> Result<PathBuf, String> {
        place(t, name, f)
    }
    /// Put `copy` at `t`'s binary ([`swap`]).
    fn swap(&self, t: &Target, copy: &Path) -> Result<(), String> {
        swap(t, copy)
    }
    /// Remove `copy`, not swapped in.
    fn discard(&self, _t: &Target, copy: &Path) {
        let _ = std::fs::remove_file(copy);
    }
    /// Bring `t`'s service up to date with its new binary (`mmrc service refresh`, with
    /// `env`).
    fn refresh(&self, t: &Target, env: &Env) -> Result<(), String> {
        self.run(
            t,
            "mmrc service refresh",
            &[t.bin.as_str(), "service", "refresh"],
            env,
            None,
        )
        .map(drop)
    }
}

/// This machine's OS and CPU, as `uname -sm` names them (`Darwin arm64`, `Linux x86_64`,
/// `Windows aarch64`: those of this mmrc's own build), and its macOS major (0 elsewhere). Two
/// machines with the same run each other's mmrc binary.
pub fn platform() -> (String, u32) {
    let os = match std::env::consts::OS {
        "macos" => "Darwin",
        "linux" => "Linux",
        "windows" => "Windows",
        other => other,
    };
    let arch = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "arm64",
        (_, a) => a,
    };
    (format!("{os} {arch}"), crate::sys::os_major())
}

/// Files and dirs in `dir` whose names start with `prefix`, removed when they are older than
/// `older` (any age: `None`); one still in use stays.
fn sweep(dir: &Path, prefix: &str, older: Option<Duration>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let Ok(m) = e.metadata() else {
            continue;
        };
        let age = m.modified().ok().and_then(|t| t.elapsed().ok());
        if older.is_some_and(|o| age.is_none_or(|a| a < o)) {
            continue;
        }
        let _ = if m.is_dir() {
            std::fs::remove_dir_all(e.path())
        } else {
            std::fs::remove_file(e.path())
        };
    }
}

/// A new name for an upgrade's copy beside the binary: `mmrc.new.<unique>`, `.exe` added on
/// Windows.
pub fn copy_name() -> String {
    format!(
        "{}{}",
        crate::setup::upgrade::temp_name(),
        std::env::consts::EXE_SUFFIX
    )
}

/// Write `f` (from its start) beside `t`'s binary as the new file `name`, runnable: the copy's
/// path. First, copies a lost connection left there over a day ago go, and binaries a swap moved
/// aside. A copy that fails is removed.
pub fn place(t: &Target, name: &str, mut f: File) -> Result<PathBuf, String> {
    use std::io::Seek;
    let bin = Path::new(&t.bin);
    let dir = bin
        .parent()
        .ok_or_else(|| format!("{}: not in a dir", t.bin))?;
    sweep(dir, "mmrc.new.", Some(LEFT_BEHIND));
    sweep(dir, "mmrc.old.", None);
    let copy = dir.join(name);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&copy)
        .map_err(|e| format!("{}: {e}", copy.display()))?;
    let res = f
        .rewind()
        .and_then(|()| std::io::copy(&mut f, &mut out))
        .and_then(|_| out.sync_all());
    drop(out);
    let res = res.and_then(|()| crate::sys::fs::set_mode(&copy, 0o755));
    if let Err(e) = res {
        let _ = std::fs::remove_file(&copy);
        return Err(format!("{}: {e}", copy.display()));
    }
    Ok(copy)
}

/// Put `copy` at `t`'s binary: one rename, so the binary at the path is always whole. Where the
/// binary can't be replaced while it runs (Windows) it is renamed aside first
/// (`mmrc.old.<unique>`, removed now or by the next upgrade), and put back if the copy can't
/// take its place.
pub fn swap(t: &Target, copy: &Path) -> Result<(), String> {
    let bin = Path::new(&t.bin);
    let Err(first) = std::fs::rename(copy, bin) else {
        return Ok(());
    };
    let name = copy
        .file_name()
        .map(|n| n.to_string_lossy().replacen("mmrc.new.", "mmrc.old.", 1))
        .unwrap_or_else(|| "mmrc.old".into());
    let aside = copy.with_file_name(name);
    std::fs::rename(bin, &aside).map_err(|_| format!("{}: {first}", t.bin))?;
    if let Err(e) = std::fs::rename(copy, bin) {
        let _ = std::fs::rename(&aside, bin);
        return Err(format!("{}: {e}", t.bin));
    }
    let _ = std::fs::remove_file(&aside);
    Ok(())
}

/// A new dir in `t`'s work dir for one source build (`src.<unique>`: two builds at once never
/// share one). Dirs a lost connection left there over a day ago go first.
fn source_dir(t: &Target) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&t.work).map_err(|e| format!("{}: {e}", t.work.display()))?;
    sweep(&t.work, "src.", Some(LEFT_BEHIND));
    let unique = crate::setup::upgrade::temp_name();
    let d = t
        .work
        .join(format!("src.{}", unique.trim_start_matches("mmrc.new.")));
    std::fs::create_dir(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    Ok(d)
}

/// What cargo `cargo` runs with: its own dir first on `PATH`, so the `rustc` it runs is the one
/// beside it (a daemon's `PATH` may have no rustc at all).
fn cargo_env(cargo: &str) -> Vec<(String, String)> {
    let Some(dir) = Path::new(cargo)
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
    else {
        return Vec::new();
    };
    let mut paths = vec![dir.to_path_buf()];
    if let Some(p) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&p));
    }
    std::env::join_paths(paths)
        .ok()
        .and_then(|p| p.into_string().ok())
        .map(|p| vec![("PATH".to_string(), p)])
        .unwrap_or_default()
}

/// The longest a step that builds mmrc may take, and any other: one that hangs (on a lock, a
/// download, a prompt) would keep the machine from ever being upgraded. A build's is within
/// the hour an admin's `mmrc farm upgrade` follows it.
const BUILD_MAX: Duration = Duration::from_secs(55 * 60);
const STEP_MAX: Duration = Duration::from_secs(5 * 60);

/// `words` as a child of this daemon: its environment with `env` set (names matched without
/// case on Windows), in `/`.
pub(crate) fn spec_of(words: &[&str], env: &Env) -> crate::spawn::Spec {
    let same = |n: &str, k: &std::ffi::OsStr| {
        let k = k.to_string_lossy();
        if cfg!(windows) {
            n.eq_ignore_ascii_case(&k)
        } else {
            n == k
        }
    };
    let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| !env.iter().any(|(n, _)| same(n, k)))
        .collect();
    vars.extend(env.iter().map(|(k, v)| (k.into(), v.into())));
    crate::spawn::Spec {
        program: PathBuf::from(words[0]),
        args: words[1..].iter().map(Into::into).collect(),
        env: vars,
        cwd: Some(PathBuf::from("/")),
    }
}

/// Run `words` here with `env` set (stdin from `input`), returning its output; `what` names it
/// in an error.
pub fn run_here(
    what: &str,
    words: &[&str],
    env: &Env,
    input: Option<File>,
) -> Result<String, String> {
    // A build takes long on a small machine; nothing else does.
    let builds = words.contains(&"install");
    run_within(
        what,
        words,
        env,
        input,
        if builds { BUILD_MAX } else { STEP_MAX },
    )
}

/// [`run_here`], ended after `limit`.
fn run_within(
    what: &str,
    words: &[&str],
    env: &Env,
    input: Option<File>,
    limit: Duration,
) -> Result<String, String> {
    let stdin = input.map_or(crate::spawn::Io::Null, |f| crate::spawn::Io::Fd(f.into()));
    let out = crate::spawn::output_or_kill(&spec_of(words, env), stdin, limit)
        .map_err(|e| format!("{what}: {e}"))?
        .ok_or_else(|| {
            let after = crate::farm::ago(limit.as_secs());
            format!("{what} did not end within {after}: stopped")
        })?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let why = why_of(&String::from_utf8_lossy(&out.stderr));
    let code = out
        .status
        .code()
        .map_or("a signal".to_string(), |c| format!("exit {c}"));
    Err(if why.is_empty() {
        format!("{what} failed ({code})")
    } else {
        format!("{what} failed ({code}): {why}")
    })
}

/// Why a program that printed `stderr` failed, in a line: its first errors, each with what
/// caused it (cargo ends with advice on its build dir); its last line when it names none.
fn why_of(stderr: &str) -> String {
    let lines: Vec<&str> = (stderr.lines().map(str::trim))
        .filter(|l| !l.is_empty())
        .collect();
    let said = lines.iter().enumerate().filter(|&(i, l)| {
        l.starts_with("error") || i.checked_sub(1).is_some_and(|b| lines[b] == "Caused by:")
    });
    let errors: Vec<&str> = said.map(|(_, l)| *l).take(4).collect();
    let why = match errors.is_empty() {
        true => lines.last().copied().unwrap_or_default().to_string(),
        false => errors.join("; "),
    };
    why.chars().take(600).collect()
}

/// Whether build `build` of version `version` is a release (published as `version`): not a
/// `git describe` of a commit past a tag, nor dirty.
pub fn is_release(build: &str, version: &str) -> bool {
    let b = build.strip_prefix('v').unwrap_or(build);
    b == version
}

/// The methods to try, in order. `published`: mmrc is on crates.io
/// under a name the project owns (setup's `PUBLISHED`); until then nothing is installed from
/// there.
pub fn methods(same_platform: bool, build: &str, version: &str, published: bool) -> Vec<Method> {
    let mut v = Vec::new();
    if same_platform {
        v.push(Method::Copy);
    }
    if published && is_release(build, version) {
        v.push(Method::Published(version.to_string()));
    }
    v.push(Method::Source);
    v
}

/// Compare two `major.minor.patch[-pre]` versions (a pre-release before its release).
pub fn compare(a: &str, b: &str) -> Ordering {
    let parse = |v: &str| {
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (v, None),
        };
        let nums: Vec<u64> = core.split('.').map(|n| n.parse().unwrap_or(0)).collect();
        (nums, pre)
    };
    let (an, ap) = parse(a.trim_start_matches('v'));
    let (bn, bp) = parse(b.trim_start_matches('v'));
    an.cmp(&bn).then(match (ap, bp) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => compare_pre(&x, &y),
    })
}

/// Compare two pre-release parts (`rc.9`): dot by dot, numbers as numbers and before words, a
/// shorter one first.
fn compare_pre(a: &str, b: &str) -> Ordering {
    let key = |s: &str| -> Vec<(bool, u64, String)> {
        s.split('.')
            .map(|p| match p.parse() {
                Ok(n) => (false, n, String::new()),
                Err(_) => (true, 0, p.to_string()),
            })
            .collect()
    };
    key(a).cmp(&key(b))
}

/// The target's mmrc, as its `--version --protocols` and `config --json` say: what the upgrade
/// checks before it changes anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Theirs {
    pub version: String,
    pub build: String,
    /// Its peer protocol.
    pub peer_protocol: u32,
    /// Its build time (0: it doesn't say).
    pub built: u64,
    /// Its `remote_admin` (a config without the key: on).
    pub remote_admin: bool,
}

/// The target's mmrc as its `--version --protocols` (`ver`) and its `config --json`
/// (`config`) print it; `Err` says what could not be read.
pub fn parse_probe(ver: &str, config: &str) -> Result<Theirs, String> {
    let first = ver.lines().next().unwrap_or("").trim();
    let parsed = first.strip_prefix("mmrc ").and_then(|rest| {
        let (v, b) = rest.split_once(" (")?;
        Some((v.trim().to_string(), b.strip_suffix(')')?.to_string()))
    });
    let Some((version, build)) = parsed.filter(|(v, b)| !v.is_empty() && !b.is_empty()) else {
        return Err(if first.is_empty() {
            "its mmrc does not run".to_string()
        } else {
            format!("its mmrc says {first:?}")
        });
    };
    let peer_protocol = ver
        .lines()
        .find_map(|l| l.trim().strip_prefix("peer protocol "))
        .and_then(|p| p.trim().parse().ok())
        .ok_or_else(|| format!("its mmrc {first:?} does not say its peer protocol"))?;
    let built = ver
        .lines()
        .find_map(|l| l.trim().strip_prefix("built "))
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0);
    let config: serde_json::Value = serde_json::from_str(config)
        .map_err(|_| "its mmrc config --json printed no config".to_string())?;
    let remote_admin = config["config"]["remote_admin"].as_bool().unwrap_or(true);
    Ok(Theirs {
        version,
        build,
        peer_protocol,
        built,
        remote_admin,
    })
}

/// Why `theirs` must not be upgraded to this mmrc (`build`, `version`, peer protocol `protocol`,
/// built at `time`); `None` if it may.
pub fn refusal(
    host: &str,
    theirs: &Theirs,
    build: &str,
    version: &str,
    protocol: u32,
    time: u64,
) -> Option<String> {
    if !theirs.remote_admin {
        return Some(format!(
            "{host} is view-only from other machines (remote_admin = false)"
        ));
    }
    if compare(&theirs.version, version) == Ordering::Greater {
        return Some(format!(
            "{host} runs mmrc {}, newer than this machine's {version}: never a downgrade \
             (upgrade this machine instead)",
            theirs.version
        ));
    }
    if theirs.peer_protocol > protocol {
        return Some(format!(
            "{host}'s mmrc ({}) speaks peer protocol {}, this one {protocol}: never a \
             downgrade (upgrade this machine instead)",
            theirs.build, theirs.peer_protocol
        ));
    }
    // Of two versions the higher is newer, whenever each was compiled.
    if compare(&theirs.version, version) == Ordering::Equal
        && crate::protocol::newer(
            (theirs.peer_protocol, &theirs.build, theirs.built),
            (protocol, build, time),
        )
    {
        return Some(format!(
            "{host}'s mmrc ({}) is a later build than this one: never a downgrade (upgrade \
             this machine instead)",
            theirs.build
        ));
    }
    None
}

/// Whether two build identities name one build for sure. Of edited sources (`-dirty`) they don't
/// say which edit.
pub(crate) fn same_build(a: &str, b: &str) -> bool {
    a == b && !a.ends_with("-dirty")
}

/// Upgrade `t` to this mmrc (`build`, `version`, peer protocol `protocol`, built at `time`;
/// `published`: mmrc is on crates.io); `progress` is told each step. `Ok`: what was done.
#[allow(clippy::too_many_arguments)]
pub fn upgrade(
    r: &dyn Runner,
    t: &Target,
    build: &str,
    version: &str,
    protocol: u32,
    time: u64,
    published: bool,
    progress: &dyn Fn(&str),
) -> Result<String, String> {
    // Never a downgrade: the target's own word, not a summary that may be stale or missing,
    // and its remote_admin as it is now.
    progress("asking its mmrc version");
    let bin = t.bin.as_str();
    let ver = r
        .run(
            t,
            "asking its mmrc version",
            &[bin, "--version", "--protocols"],
            &[],
            None,
        )
        .unwrap_or_default();
    let config = if ver.trim().is_empty() {
        String::new()
    } else {
        r.run(
            t,
            "asking its mmrc config",
            &[bin, "config", "--json"],
            &[],
            None,
        )
        .unwrap_or_default()
    };
    let theirs = parse_probe(&ver, &config).map_err(|e| {
        format!(
            "cannot tell which mmrc {} runs ({e}): not upgrading it. On that machine, run \
             cargo install --locked mmrc",
            t.host
        )
    })?;
    if let Some(why) = refusal(&t.host, &theirs, build, version, protocol, time) {
        return Err(why);
    }
    // Several machines ask after one install: the first one's upgrade is the only one.
    if same_build(&theirs.build, build) && theirs.peer_protocol == protocol {
        return Ok(format!("{} has {build} already", t.host));
    }
    progress("checking its OS and CPU");
    let (ours, our_major) = r.facts(None)?;
    let (their_uname, their_major) = r.facts(Some(t))?;
    let same = ours == their_uname && their_major >= our_major;
    let env = r.login_env(t)?;
    let cargo = env.cargo.clone().unwrap_or_else(|| "cargo".to_string());
    let mut failed: Vec<String> = Vec::new();
    let mut done = None;
    for m in methods(same, build, version, published) {
        progress(&m.describe());
        match try_method(r, t, &m, build, time, &cargo) {
            Ok(()) => {
                done = Some(m);
                break;
            }
            Err(e) => {
                tracing::warn!("farm: upgrading {}: {} failed: {e}", t.host, m.describe());
                failed.push(format!("{}: {e}", m.describe()));
            }
        }
    }
    let Some(m) = done else {
        return Err(format!(
            "upgrading {} failed: {}. On that machine run cargo install --locked mmrc",
            t.host,
            failed.join("; ")
        ));
    };
    progress("checking its version");
    let said = r.run(t, "mmrc --version", &[bin, "--version"], &[], None)?;
    if !said.contains(&format!("({build})")) {
        return Err(format!(
            "{} reports {:?} after the upgrade, not build {build}",
            t.host,
            said.trim()
        ));
    }
    // Mmrc's own pieces only: the service, if one is installed, with the
    // toolchain homes of its login shell; the links in ~/.mmrc/bin name the swapped path.
    progress("refreshing its service");
    let mut homes = Vec::new();
    if let Some(h) = &env.rustup_home {
        homes.push(("RUSTUP_HOME".to_string(), h.clone()));
    }
    if let Some(p) = &env.brew_prefix {
        homes.push(("HOMEBREW_PREFIX".to_string(), p.clone()));
    }
    r.refresh(t, &homes)?;
    Ok(format!("upgraded {} to {build} ({})", t.host, m.describe()))
}

fn try_method(
    r: &dyn Runner,
    t: &Target,
    m: &Method,
    build: &str,
    time: u64,
    cargo: &str,
) -> Result<(), String> {
    match m {
        Method::Copy => {
            let svc = r.service(t)?;
            if let Some(why) = crate::setup::upgrade::other_service_program(&svc, &t.bin) {
                return Err(why);
            }
            let f = r.own_binary()?;
            let copy = r.place(t, &copy_name(), f)?;
            // Once the copy is there, every failure removes it.
            let swapped = (|| {
                let c = copy.display().to_string();
                let said = r.run(
                    t,
                    "the copy's --version",
                    &[c.as_str(), "--version"],
                    &[],
                    None,
                )?;
                if !said.contains(&format!("({build})")) {
                    return Err(format!("the copy reports {:?}", said.trim()));
                }
                r.swap(t, &copy)
            })();
            if swapped.is_err() {
                r.discard(t, &copy);
            }
            swapped
        }
        Method::Published(v) => {
            let root = t.install_root()?;
            r.run(
                t,
                "cargo install mmrc",
                &[
                    cargo,
                    "install",
                    "mmrc",
                    "--locked",
                    "--force",
                    "--version",
                    v,
                    "--root",
                    &root,
                ],
                &cargo_env(cargo),
                None,
            )
            .map(drop)
        }
        Method::Source => {
            let root = t.install_root()?;
            let tar = r.source_tar()?;
            let dir = source_dir(t)?;
            let d = dir.display().to_string();
            // The tree has no `.git` to describe: `MMRC_BUILD` names the build.
            let mut env = cargo_env(cargo);
            env.push(("MMRC_BUILD".to_string(), build.to_string()));
            if time != 0 {
                env.push(("MMRC_BUILD_TIME".to_string(), time.to_string()));
            }
            let res = r
                .run(
                    t,
                    "unpacking this mmrc's source",
                    &["tar", "-x", "-f", "-", "-C", &d],
                    &[],
                    Some(tar),
                )
                .and_then(|_| {
                    r.run(
                        t,
                        "cargo install --path (this mmrc's source)",
                        // `--force`: cargo replaces no binary it did not install itself.
                        &[
                            cargo, "install", "--locked", "--force", "--path", &d, "--root", &root,
                        ],
                        &env,
                        None,
                    )
                });
            let _ = std::fs::remove_dir_all(&dir);
            res.map(drop)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const P: u32 = 2;

    /// A runner that records every step (by name) and fails the ones named; the files of a
    /// copy are real, in a temp dir.
    struct Fake {
        here: (String, u32),
        there: (String, u32),
        fail: Vec<&'static str>,
        /// What the target's `--version --protocols` and `config --json` print.
        probe: (String, String),
        /// What the target's `--version` says after.
        reports: String,
        env: LoginEnv,
        calls: Mutex<Vec<String>>,
        words: Mutex<Vec<String>>,
        envs: Mutex<Vec<Vec<(String, String)>>>,
        /// The admin's binary.
        bin: PathBuf,
        target: Target,
    }

    fn probe_text(version: &str, build: &str, protocol: u32, admin: &str) -> (String, String) {
        (
            format!("mmrc {version} ({build})\nwrapper protocol 1\npeer protocol {protocol}\n"),
            format!("{{\n  \"config\": {{ {admin} \"cores\": 4 }}\n}}\n"),
        )
    }

    impl Fake {
        fn new(there: &str, fail: Vec<&'static str>) -> (tempfile::TempDir, Fake) {
            let td = tempfile::tempdir().unwrap();
            let bin = td.path().join("admin-mmrc");
            std::fs::write(&bin, "new binary").unwrap();
            let root = td.path().join("home/.cargo");
            std::fs::create_dir_all(root.join("bin")).unwrap();
            let theirs = root.join("bin").join(crate::sys::fs::exe_name("mmrc"));
            std::fs::write(&theirs, "old binary").unwrap();
            let f = Fake {
                here: ("Darwin arm64".into(), 15),
                there: (there.into(), 15),
                fail,
                probe: probe_text("0.9.0", "b-old", P - 1, ""),
                reports: "mmrc 1.0.0 (b-new)".into(),
                env: LoginEnv::default(),
                calls: Mutex::new(Vec::new()),
                words: Mutex::new(Vec::new()),
                envs: Mutex::new(Vec::new()),
                bin,
                target: Target {
                    host: "box".into(),
                    bin: theirs.display().to_string(),
                    work: td.path().join("work"),
                },
            };
            (td, f)
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn at(&self, step: &str) -> usize {
            let calls = self.calls();
            calls
                .iter()
                .position(|c| c.split(' ').next() == Some(step))
                .unwrap_or_else(|| panic!("no {step} in {calls:?}"))
        }
        fn words_of(&self, step: &str) -> String {
            self.words.lock().unwrap()[self.at(step)].clone()
        }
        fn env_of(&self, step: &str) -> Vec<(String, String)> {
            self.envs.lock().unwrap()[self.at(step)].clone()
        }
        fn record(&self, step: &str, input: bool, words: String, env: &Env) -> Result<(), String> {
            let suffix = if input { " <input" } else { "" };
            self.calls.lock().unwrap().push(format!("{step}{suffix}"));
            self.words.lock().unwrap().push(words);
            self.envs.lock().unwrap().push(env.to_vec());
            if self.fail.contains(&step) {
                return Err(format!("{step} failed"));
            }
            Ok(())
        }
        /// What is at the target's binary now.
        fn theirs(&self) -> String {
            std::fs::read_to_string(&self.target.bin).unwrap()
        }
        /// The copies left beside the target's binary.
        fn copies(&self) -> Vec<String> {
            let dir = Path::new(&self.target.bin).parent().unwrap();
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("mmrc.new.") || n.starts_with("mmrc.old."))
                .collect()
        }
    }

    fn step(what: &str) -> &'static str {
        match what {
            "asking its mmrc version" => "probe",
            "asking its mmrc config" => "config",
            "the copy's --version" => "check",
            "unpacking this mmrc's source" => "unpack",
            "cargo install mmrc" => "published",
            "cargo install --path (this mmrc's source)" => "source",
            "mmrc --version" => "version",
            "mmrc service refresh" => "refresh",
            other => panic!("unnamed step {other:?}"),
        }
    }

    impl Runner for Fake {
        fn facts(&self, t: Option<&Target>) -> Result<(String, u32), String> {
            Ok(if t.is_some() {
                self.there.clone()
            } else {
                self.here.clone()
            })
        }
        fn login_env(&self, _: &Target) -> Result<LoginEnv, String> {
            Ok(self.env.clone())
        }
        fn run(
            &self,
            _: &Target,
            what: &str,
            words: &[&str],
            env: &Env,
            input: Option<File>,
        ) -> Result<String, String> {
            let w = step(what);
            self.record(w, input.is_some(), words.join(" "), env)?;
            Ok(match w {
                "probe" => self.probe.0.clone(),
                "config" => self.probe.1.clone(),
                "check" | "version" => self.reports.clone(),
                _ => String::new(),
            })
        }
        fn service(&self, _: &Target) -> Result<String, String> {
            self.record("service", false, String::new(), &[])?;
            Ok(String::new())
        }
        fn own_binary(&self) -> Result<File, String> {
            File::open(&self.bin).map_err(|e| e.to_string())
        }
        fn source_tar(&self) -> Result<File, String> {
            File::open(&self.bin).map_err(|e| e.to_string())
        }
        fn place(&self, t: &Target, name: &str, f: File) -> Result<PathBuf, String> {
            self.record("copy", true, name.to_string(), &[])?;
            place(t, name, f)
        }
        fn swap(&self, t: &Target, copy: &Path) -> Result<(), String> {
            self.record("swap", false, copy.display().to_string(), &[])?;
            swap(t, copy)
        }
        fn discard(&self, t: &Target, copy: &Path) {
            let _ = self.record("discard", false, copy.display().to_string(), &[]);
            let _ = t;
            let _ = std::fs::remove_file(copy);
        }
    }

    #[test]
    fn cargo_replaces_only_a_cargo_installed_mmrc() {
        let t = |bin: &str| Target {
            host: "box".into(),
            bin: bin.into(),
            work: PathBuf::new(),
        };
        let ours = format!("/home/u/.cargo/bin/{}", crate::sys::fs::exe_name("mmrc"));
        assert_eq!(t(&ours).install_root().unwrap(), "/home/u/.cargo");
        assert!(t("/opt/mmrc").install_root().is_err());
        assert!(t("/home/u/.cargo/bin/mmrc-dev").install_root().is_err());
        assert_eq!(
            t("/home/u/.cargo/bin/mmrc.exe").install_root().is_ok(),
            cfg!(windows),
            "mmrc.exe is mmrc's program on Windows only"
        );
    }

    fn up(f: &Fake, build: &str, version: &str, published: bool) -> Result<String, String> {
        upgrade(f, &f.target, build, version, P, 77, published, &|_| {})
    }

    /// (c) the same OS and CPU: asked first, then the binary is copied beside the target's,
    /// checked and swapped in; then the version check and the service refresh. No program
    /// but the target's mmrc runs.
    #[test]
    fn same_platform_copies_the_binary() {
        let (_td, f) = Fake::new("Darwin arm64", vec![]);
        let done = up(&f, "b-new", "1.0.0", false).unwrap();
        assert!(done.contains("copying"), "{done}");
        assert_eq!(
            f.calls(),
            [
                "probe",
                "config",
                "service",
                "copy <input",
                "check",
                "swap",
                "version",
                "refresh"
            ]
        );
        assert_eq!(f.theirs(), "new binary");
        assert!(f.copies().is_empty(), "{:?}", f.copies());
        for s in ["probe", "config", "version", "refresh"] {
            let w = f.words_of(s);
            assert!(w.starts_with(&format!("{} ", f.target.bin)), "{s}: {w}");
        }
        let name = f.words_of("copy");
        assert!(name.starts_with("mmrc.new."), "{name}");
        let copy = Path::new(&f.target.bin).with_file_name(&name);
        assert_eq!(f.words_of("check"), format!("{} --version", copy.display()));
    }

    /// A machine that has the build already is left as it is: with several machines asking it
    /// after one install, the second one's request changed its binary and its daemon once more.
    #[test]
    fn a_machine_that_has_the_build_is_left_as_it_is() {
        let (_td, mut f) = Fake::new("Darwin arm64", vec![]);
        f.probe = probe_text("1.0.0", "b-new", P, "");
        let done = up(&f, "b-new", "1.0.0", false).unwrap();
        assert!(done.contains("already"), "{done}");
        assert_eq!(f.calls(), ["probe", "config"]);
        assert_eq!(f.theirs(), "old binary");
        // Of edited sources, one identity may be two builds.
        assert!(same_build("b-new", "b-new") && !same_build("b-dirty", "b-dirty"));
    }

    /// A binary that can't be replaced by a rename (on Windows, one that runs; here a dir
    /// stands in for it) moves aside, the copy takes its place, and what moved aside goes with
    /// the next copy. A plain binary is replaced in one rename, nothing left beside it.
    #[test]
    fn a_binary_that_cant_be_replaced_moves_aside() {
        let (_td, f) = Fake::new("Darwin arm64", vec![]);
        let dir = Path::new(&f.target.bin).parent().unwrap().to_path_buf();
        let blocked = dir.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("f"), "").unwrap();
        let t = Target {
            bin: blocked.display().to_string(),
            ..f.target.clone()
        };
        let copy = place(&t, "mmrc.new.x", File::open(&f.bin).unwrap()).unwrap();
        swap(&t, &copy).unwrap();
        assert_eq!(std::fs::read_to_string(&blocked).unwrap(), "new binary");
        assert!(dir.join("mmrc.old.x").is_dir(), "moved aside");
        let copy = place(&f.target, "mmrc.new.y", File::open(&f.bin).unwrap()).unwrap();
        assert_eq!(f.copies(), ["mmrc.new.y"], "the aside one went");
        swap(&f.target, &copy).unwrap();
        assert_eq!(f.theirs(), "new binary");
        assert!(f.copies().is_empty(), "{:?}", f.copies());
    }

    /// Another OS or CPU, a release build of a published mmrc: (a) cargo install of the
    /// exact version, with the cargo the target's login shell has, its dir first on PATH.
    #[test]
    fn other_platform_release_installs_the_published_version() {
        let (_td, mut f) = Fake::new("Windows aarch64", vec![]);
        f.reports = "mmrc 1.0.0 (1.0.0)".into();
        let cargo = Path::new("/opt/rust/bin").join("cargo");
        f.env.cargo = Some(cargo.display().to_string());
        let steps = Mutex::new(Vec::new());
        let done = upgrade(&f, &f.target, "1.0.0", "1.0.0", P, 0, true, &|s| {
            steps.lock().unwrap().push(s.to_string())
        })
        .unwrap();
        assert!(
            done.contains("cargo install mmrc --version 1.0.0"),
            "{done}"
        );
        assert_eq!(
            f.calls(),
            ["probe", "config", "published", "version", "refresh"]
        );
        let root = f.target.install_root().unwrap();
        assert_eq!(
            f.words_of("published"),
            format!(
                "{} install mmrc --locked --force --version 1.0.0 --root {root}",
                cargo.display()
            )
        );
        let path = &f.env_of("published")[0];
        assert_eq!(path.0, "PATH");
        let first = std::env::split_paths(&path.1).next().unwrap();
        assert_eq!(first, Path::new("/opt/rust/bin"));
        assert!(steps.lock().unwrap().iter().any(|s| s.contains("refresh")));
    }

    /// Until mmrc is published, a release build never installs
    /// from crates.io (the name is not the project's yet): it sends its source.
    #[test]
    fn unpublished_release_never_installs_from_crates_io() {
        assert_eq!(
            methods(false, "1.0.0", "1.0.0", false),
            [Method::Source],
            "not published: no crates.io"
        );
        assert_eq!(
            methods(true, "1.0.0", "1.0.0", true),
            [
                Method::Copy,
                Method::Published("1.0.0".into()),
                Method::Source
            ]
        );
        let (_td, mut f) = Fake::new("Linux x86_64", vec![]);
        f.reports = "mmrc 1.0.0 (1.0.0)".into();
        up(&f, "1.0.0", "1.0.0", false).unwrap();
        assert_eq!(
            f.calls(),
            [
                "probe",
                "config",
                "unpack <input",
                "source",
                "version",
                "refresh"
            ]
        );
    }

    /// (a) failing (no internet) falls back to (b), the source: unpacked into a dir of its
    /// own in the work dir, built there by the target's cargo as this build, the dir removed.
    #[test]
    fn published_install_failing_falls_back_to_source() {
        let (_td, mut f) = Fake::new("Linux aarch64", vec!["published"]);
        f.reports = "mmrc 1.0.0 (1.0.0)".into();
        f.env.cargo = Some("/home/u/.local/cargo/bin/cargo".into());
        let done = up(&f, "1.0.0", "1.0.0", true).unwrap();
        assert!(done.contains("source"), "{done}");
        assert_eq!(
            f.calls(),
            [
                "probe",
                "config",
                "published",
                "unpack <input",
                "source",
                "version",
                "refresh"
            ]
        );
        let unpack = f.words_of("unpack");
        let dir = unpack.strip_prefix("tar -x -f - -C ").unwrap();
        assert!(
            Path::new(dir).starts_with(&f.target.work)
                && Path::new(dir)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("src."),
            "{unpack}"
        );
        let root = f.target.install_root().unwrap();
        assert_eq!(
            f.words_of("source"),
            format!(
                "/home/u/.local/cargo/bin/cargo install --locked --force --path {dir} --root {root}"
            )
        );
        let env = f.env_of("source");
        assert!(
            env.contains(&("MMRC_BUILD".into(), "1.0.0".into())),
            "{env:?}"
        );
        assert!(
            env.contains(&("MMRC_BUILD_TIME".into(), "77".into())),
            "{env:?}"
        );
        assert!(!Path::new(dir).exists(), "the source dir is removed");
    }

    /// A dev build on another platform goes straight to (b); a copy that fails on the same
    /// platform falls back too, and leaves nothing beside the binary.
    #[test]
    fn dev_build_sends_its_source() {
        let (_td, f) = Fake::new("Linux x86_64", vec![]);
        up(&f, "b-new", "1.0.0", true).unwrap();
        assert_eq!(
            f.calls(),
            [
                "probe",
                "config",
                "unpack <input",
                "source",
                "version",
                "refresh"
            ]
        );
        let (_td, f) = Fake::new("Darwin arm64", vec!["copy"]);
        up(&f, "b-new", "1.0.0", true).unwrap();
        assert_eq!(
            f.calls(),
            [
                "probe",
                "config",
                "service",
                "copy <input",
                "unpack <input",
                "source",
                "version",
                "refresh"
            ]
        );
        assert!(f.copies().is_empty());
    }

    /// A copy that reports another build, or a failed swap: the copy is removed every time,
    /// and the target's binary is left as it was.
    #[test]
    fn a_failed_copy_is_always_removed() {
        for fail in ["check", "swap"] {
            let (_td, f) = Fake::new("Darwin arm64", vec![fail, "source"]);
            up(&f, "b-new", "1.0.0", false).unwrap_err();
            let calls = f.calls();
            assert!(calls.contains(&"discard".to_string()), "{fail}: {calls:?}");
            assert!(f.words_of("discard").ends_with(&f.words_of("copy")));
            assert!(f.copies().is_empty(), "{fail}: {:?}", f.copies());
            assert_eq!(f.theirs(), "old binary");
        }
        let (_td, mut f) = Fake::new("Darwin arm64", vec!["source"]);
        f.reports = "mmrc 1.0.0 (other)".into();
        let e = up(&f, "b-new", "1.0.0", false).unwrap_err();
        assert!(e.contains("the copy reports"), "{e}");
        assert!(f.calls().contains(&"discard".to_string()));
        assert!(f.copies().is_empty());
        // Copies a lost connection left over a day ago go with the next one; newer ones stay.
        let (_td, f) = Fake::new("Darwin arm64", vec![]);
        let dir = Path::new(&f.target.bin).parent().unwrap().to_path_buf();
        for n in ["mmrc.new.lost", "mmrc.new.recent"] {
            std::fs::write(dir.join(n), "").unwrap();
        }
        let two_days = std::time::SystemTime::now() - Duration::from_secs(2 * 86_400);
        File::options()
            .write(true)
            .open(dir.join("mmrc.new.lost"))
            .unwrap()
            .set_modified(two_days)
            .unwrap();
        up(&f, "b-new", "1.0.0", false).unwrap();
        assert_eq!(f.copies(), ["mmrc.new.recent"]);
    }

    /// Never a downgrade, by the target's own word: a newer version, or the
    /// same version with a newer peer protocol, or a mmrc that can't say, gets nothing.
    /// Nor does one whose remote_admin is off now.
    #[test]
    fn never_downgrades_by_the_targets_own_word() {
        let cases = [
            (probe_text("1.1.0", "b-x", P + 1, ""), "never a downgrade"),
            (
                probe_text("1.0.0", "b-x", P + 1, ""),
                "speaks peer protocol 3",
            ),
            ((String::new(), String::new()), "does not run"),
            (
                ("mmrc 1.0.0 (b)\n".into(), "{}".into()),
                "does not say its peer protocol",
            ),
            (
                ("mmrc 1.0.0 (b)\npeer protocol 2\n".into(), "error".into()),
                "no config",
            ),
            (
                probe_text("0.9.0", "b-x", P - 1, "\"remote_admin\": false,"),
                "remote_admin = false",
            ),
        ];
        for (probe, why) in cases {
            let (_td, mut f) = Fake::new("Darwin arm64", vec![]);
            f.probe = probe;
            let e = up(&f, "b-new", "1.0.0", true).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
            assert!(
                f.calls().iter().all(|c| c == "probe" || c == "config"),
                "nothing changed: {why}: {:?}",
                f.calls()
            );
            assert_eq!(f.theirs(), "old binary");
        }
        // Older: upgraded; with remote_admin on, too.
        for probe in [
            probe_text("0.9.0", "b-x", P - 1, "\"remote_admin\": true,"),
            probe_text("1.0.0", "b-x", P, ""),
        ] {
            let (_td, mut f) = Fake::new("Darwin arm64", vec![]);
            f.probe = probe;
            up(&f, "b-new", "1.0.0", true).unwrap();
        }
        // An older OS major gets no binary built here; a wrong version after is an error.
        let (_td, mut f) = Fake::new("Darwin arm64", vec![]);
        f.there.1 = 14;
        up(&f, "b-new", "1.0.0", false).unwrap();
        assert!(
            !f.calls().contains(&"copy <input".to_string()),
            "older OS: no copy"
        );
        let (_td, mut f) = Fake::new("Linux x86_64", vec![]);
        f.reports = "mmrc 0.9.0 (old)".into();
        let e = up(&f, "b-new", "1.0.0", false).unwrap_err();
        assert!(e.contains("not build b-new"), "{e}");
    }

    /// After the upgrade only mmrc's own pieces are refreshed,
    /// with the login shell's toolchain homes; setup, which would answer the target's own
    /// questions, never runs.
    #[test]
    fn refreshes_only_mmrcs_own_pieces() {
        let (_td, mut f) = Fake::new("Linux x86_64", vec![]);
        f.env = LoginEnv {
            cargo: None,
            rustup_home: Some("/opt/rustup".into()),
            brew_prefix: Some("/home/linuxbrew/.linuxbrew".into()),
        };
        up(&f, "b-new", "1.0.0", false).unwrap();
        let all = f.words.lock().unwrap().join("\n");
        assert!(!all.contains("setup"), "{all}");
        assert_eq!(
            f.words_of("refresh"),
            format!("{} service refresh", f.target.bin)
        );
        assert_eq!(
            f.env_of("refresh"),
            [
                ("RUSTUP_HOME".to_string(), "/opt/rustup".to_string()),
                (
                    "HOMEBREW_PREFIX".to_string(),
                    "/home/linuxbrew/.linuxbrew".to_string()
                )
            ]
        );
        // No cargo in the login environment: the one on PATH.
        assert!(
            f.words_of("source")
                .starts_with("cargo install --locked --force --path ")
        );
    }

    /// The facts two machines compare: this build's OS and CPU, the macOS major on a Mac.
    #[test]
    fn the_platform_is_this_builds() {
        let (name, major) = platform();
        let want = if cfg!(target_os = "macos") {
            "Darwin"
        } else if cfg!(target_os = "linux") {
            "Linux"
        } else {
            "Windows"
        };
        assert!(name.starts_with(&format!("{want} ")), "{name}");
        assert_eq!(major > 0, cfg!(target_os = "macos"), "{major}");
        let arch = name.split(' ').nth(1).unwrap();
        assert!(["arm64", "aarch64", "x86_64"].contains(&arch), "{name}");
    }

    /// A variable a step sets replaces this daemon's of the same name (on Windows, `Path` for
    /// `PATH`): the child sees it once.
    #[test]
    fn a_steps_variables_replace_the_daemons() {
        let spec = spec_of(&["prog", "a"], &[("PATH".into(), "/only/here".into())]);
        let paths: Vec<_> = spec
            .env
            .iter()
            .filter(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert_eq!(paths[0].1, "/only/here");
        assert_eq!(spec.args, ["a"]);
    }

    /// The source build, run for real with a fake cargo: the tar is unpacked into a dir of its
    /// own (two builds at once each get theirs), cargo runs from there as this build, and
    /// every dir goes after, as does one a lost connection left two days ago.
    #[cfg(unix)]
    #[test]
    fn source_builds_run_in_dirs_of_their_own() {
        use std::os::unix::fs::PermissionsExt;
        struct Real {
            tar: PathBuf,
        }
        impl Runner for Real {
            fn facts(&self, _: Option<&Target>) -> Result<(String, u32), String> {
                unreachable!()
            }
            fn login_env(&self, _: &Target) -> Result<LoginEnv, String> {
                unreachable!()
            }
            fn run(
                &self,
                _: &Target,
                what: &str,
                words: &[&str],
                env: &Env,
                input: Option<File>,
            ) -> Result<String, String> {
                run_here(what, words, env, input)
            }
            fn service(&self, _: &Target) -> Result<String, String> {
                unreachable!()
            }
            fn own_binary(&self) -> Result<File, String> {
                unreachable!()
            }
            fn source_tar(&self) -> Result<File, String> {
                File::open(&self.tar).map_err(|e| e.to_string())
            }
        }
        let td = tempfile::tempdir().unwrap();
        let tree = td.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("Cargo.toml"), "[package]\n").unwrap();
        let tar = td.path().join("src.tar");
        let made = std::process::Command::new("tar")
            .arg("-c")
            .arg("-f")
            .arg(&tar)
            .arg("-C")
            .arg(&tree)
            .arg(".")
            .status()
            .unwrap();
        assert!(made.success());
        let cargo = td.path().join("cargo");
        let log = td.path().join("cargo.log");
        // The fake cargo logs its arguments and whether its --path holds the tree; the second
        // build waits for a go-ahead, so two run at once.
        let go = td.path().join("go");
        std::fs::write(
            &cargo,
            format!(
                "#!/bin/sh\n[ -f \"$5/Cargo.toml\" ] && t=tree || t=none\n\
                 echo \"$MMRC_BUILD $MMRC_BUILD_TIME $* $t\" >> '{}'\n\
                 case $MMRC_BUILD in *second) while [ ! -f '{}' ]; do sleep 0.01; done ;; esac\n",
                log.display(),
                go.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = td.path().join("root");
        let t = Target {
            host: "box".into(),
            bin: root.join("bin/mmrc").display().to_string(),
            work: td.path().join("work"),
        };
        let stale = t.work.join("src.lost");
        std::fs::create_dir_all(&stale).unwrap();
        let two_days = std::time::SystemTime::now() - Duration::from_secs(2 * 86_400);
        File::open(&stale).unwrap().set_modified(two_days).unwrap();
        let r = Real { tar };
        let c = cargo.display().to_string();
        std::thread::scope(|s| {
            let second = s.spawn(|| try_method(&r, &t, &Method::Source, "b-1-second", 0, &c));
            try_method(&r, &t, &Method::Source, "b-1", 42, &c).unwrap();
            std::fs::write(&go, "").unwrap();
            second.join().unwrap().unwrap();
        });
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        let mut dirs = Vec::new();
        for l in &lines {
            let w: Vec<&str> = l.split(' ').collect();
            let first = w[0] == "b-1";
            assert!(first || w[0] == "b-1-second", "{l}");
            let time = if first { "42" } else { "" };
            assert_eq!(w[1], time, "{l}");
            assert_eq!(w[2..6], ["install", "--locked", "--force", "--path"], "{l}");
            assert!(Path::new(w[6]).starts_with(&t.work), "{l}");
            let root = root.display().to_string();
            assert_eq!(w[7..], ["--root", root.as_str(), "tree"], "{l}");
            dirs.push(w[6].to_string());
        }
        assert_ne!(dirs[0], dirs[1], "a dir each");
        let left: Vec<_> = std::fs::read_dir(&t.work)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "every src dir removed: {left:?}");
    }

    /// A target of the same protocol built later is never downgraded; one built earlier, or
    /// one that doesn't say, may be.
    #[test]
    fn a_later_build_is_never_downgraded() {
        let theirs = |built| Theirs {
            version: "1.1.0".into(),
            build: "v1.1.0-0-gabc".into(),
            peer_protocol: P,
            built,
            remote_admin: true,
        };
        let refused =
            |built, build, version| refusal("box", &theirs(built), build, version, P, 100);
        let why = refused(200, "abc", "1.1.0").unwrap();
        assert!(why.contains("later build"), "{why}");
        assert!(refused(100, "abc", "1.1.0").is_none());
        assert!(refused(50, "abc", "1.1.0").is_none());
        assert!(refused(0, "abc", "1.1.0").is_none());
        // A later version, though this one was compiled first.
        assert!(refused(200, "1.2.0", "1.2.0").is_none());
        let why = refused(50, "1.0.9", "1.0.9").unwrap();
        assert!(why.contains("newer than this machine's 1.0.9"), "{why}");
        let (ver, config) = probe_text("1.1.0", "b", P, "");
        assert_eq!(
            parse_probe(&format!("{ver}built 200\n"), &config)
                .unwrap()
                .built,
            200
        );
    }

    #[test]
    fn probe_parses() {
        let (ver, config) = probe_text("1.0.0", "v1.0.0-0-gabc", 1, "");
        let t = parse_probe(&ver, &config).unwrap();
        assert_eq!(
            t,
            Theirs {
                version: "1.0.0".into(),
                build: "v1.0.0-0-gabc".into(),
                peer_protocol: 1,
                built: 0,
                remote_admin: true,
            }
        );
    }

    /// A build that failed is told with its errors, not with the advice cargo ends on.
    #[test]
    fn a_failed_build_says_its_error() {
        let cargo = "   Compiling mmrc v1.0.0\nerror: could not compile `ring` (lib)\n\n\
                     Caused by:\n  process did not exit successfully: `rustc` (signal: 9, SIGKILL)\n\
                     warning: build failed, waiting for other jobs to finish...\n\
                     error: failed to compile `mmrc v1.0.0`, artifacts are at `/tmp/x`.\n\
                     To reuse those artifacts, set `CARGO_BUILD_BUILD_DIR` to that path.\n";
        assert_eq!(
            why_of(cargo),
            "error: could not compile `ring` (lib); process did not exit successfully: `rustc` \
             (signal: 9, SIGKILL); error: failed to compile `mmrc v1.0.0`, artifacts are at `/tmp/x`."
        );
        assert_eq!(
            why_of("fatal: not a git repository\n\n"),
            "fatal: not a git repository"
        );
        assert_eq!(why_of(""), "");
        assert!(
            why_of(&format!("error: {}", "é".repeat(5000)))
                .chars()
                .count()
                <= 600
        );
    }

    /// A step that never ends is stopped, with what it started, and named.
    #[cfg(unix)]
    #[test]
    fn a_step_that_hangs_is_stopped() {
        let began = std::time::Instant::now();
        let words = ["/bin/sh", "-c", "sleep 600 & sleep 600"];
        let limit = Duration::from_secs(1);
        let e = run_within("unpacking", &words, &[], None, limit).unwrap_err();
        assert_eq!(e, "unpacking did not end within 1s: stopped");
        assert!(began.elapsed() < Duration::from_secs(60));
        let words = ["/bin/sh", "-c", "cat; echo err >&2; exit 0"];
        assert_eq!(
            run_within("x", &words, &[], None, Duration::from_secs(60)),
            Ok(String::new())
        );
    }

    #[test]
    fn versions_compare() {
        for (older, newer) in [
            ("1.0.0-rc.9", "1.0.0-rc.10"),
            ("1.0.0-rc.10", "1.0.0"),
            ("1.0.0-beta.11", "1.0.0-rc.1"),
            ("1.0.0-rc", "1.0.0-rc.1"),
        ] {
            assert_eq!(compare(older, newer), Ordering::Less, "{older} {newer}");
            assert_eq!(compare(newer, older), Ordering::Greater);
        }
        assert_eq!(compare("1.0.0", "0.9.2"), Ordering::Greater);
        assert_eq!(compare("1.0.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare("1.0.0-rc.1", "1.0.0"), Ordering::Less);
        assert_eq!(compare("v1.2.0", "1.10.0"), Ordering::Less);
        assert!(is_release("v1.0.0", "1.0.0"));
        assert!(is_release("1.0.0", "1.0.0"));
        assert!(!is_release("v1.0.0-3-g0123abcdef01", "1.0.0"));
        assert!(!is_release("1.0.0-dirty", "1.0.0"));
    }
}
