//! `mmrc service install|uninstall|print`: run the daemon as a per-user service (launchd on
//! macOS, systemd on Linux), so it is up before the first build and restarted if it crashes.

use crate::config;
use anyhow::Context as _;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// launchd label (and plist file stem).
pub const LAUNCHD_LABEL: &str = "dev.mmrc.daemon";
/// systemd user unit name.
pub const SYSTEMD_UNIT: &str = "mmrc.service";
/// systemd user socket unit name.
pub const SYSTEMD_SOCKET: &str = "mmrc.socket";
/// launchd label prefix of a daemon a wrapper asked for, without an installed service:
/// [`ondemand_label`] adds the socket's tag.
pub const ONDEMAND_LABEL: &str = "dev.mmrc.ondemand";
/// `<dir>/launchd/<ONDEMAND_PLIST>`: that daemon's plist.
pub const ONDEMAND_PLIST: &str = "mmrc.ondemand.plist";
/// systemd transient unit prefix of that daemon (`systemd-run --user --unit`):
/// [`ondemand_unit`] adds the socket's tag.
pub const ONDEMAND_UNIT: &str = "mmrc-ondemand";
/// launchd label of the system job that raises kernel limits at boot (`mmrc setup`'s
/// optional sysctl offer).
pub const SYSCTL_LABEL: &str = "dev.mmrc.sysctl";
/// Where that job's plist is installed (with sudo).
pub const SYSCTL_PLIST: &str = "/Library/LaunchDaemons/dev.mmrc.sysctl.plist";
/// launchd label (and plist file stem) of `mmrc menubar` started at login (macOS).
pub const MENUBAR_LABEL: &str = "dev.mmrc.menubar";
/// `<state dir>/<MENUBAR_DIR>`: the menu bar item's lock, log, Terminal scripts and
/// [`MENUBAR_OFF`].
pub const MENUBAR_DIR: &str = "menubar";
/// `<state dir>/<MENUBAR_DIR>/<MENUBAR_OFF>`: start at login was turned off; setup leaves it
/// off.
pub const MENUBAR_OFF: &str = "login-off";
/// `<state dir>/<MENUBAR_DIR>/<MENUBAR_LOG>`: the menu bar item's output when launchd started
/// it.
pub const MENUBAR_LOG: &str = "menubar.log";
/// `<state dir>/<MENUBAR_DIR>/<MENUBAR_ENV>`: the environment the tray started at login runs
/// with (Windows: the Run value names it, `mmrc menubar --env-file <file>`).
pub const MENUBAR_ENV: &str = "login.env";
/// launchd's `ExitTimeOut` and systemd's `TimeoutStopSec`, in seconds: a stopping daemon drains
/// for up to [`crate::daemon::server::DRAIN_MAX`] (launchd's default of 20 s would SIGKILL
/// it mid-drain), plus 10 s.
pub const STOP_TIMEOUT_SECS: u64 = crate::daemon::server::DRAIN_MAX.as_secs() + 10;

pub(crate) const USAGE: &str = "usage: mmrc service <install|uninstall|print|check|refresh>";

/// Set to `1` in a daemon Task Scheduler started (Windows: the logon task or an on-demand
/// task), which then counts as autostarted.
pub const AUTOSTART_ENV: &str = "MMRC_AUTOSTART";

/// The service on Windows: a Task Scheduler task.
#[path = "service_windows.rs"]
pub mod windows;

/// `<state dir>/service.stamp`: the binary the installed service was installed from (its path,
/// build and file identity), so a reinstall from the same binary and definition is a no-op.
pub(crate) const STAMP: &str = "service.stamp";

/// `<state dir>/service.dry-run-loaded`: under the test service dry run, stands for the
/// service manager having the service loaded (written by `install`, removed by `uninstall`).
pub(crate) const DRY_LOADED: &str = "service.dry-run-loaded";

/// `<state dir>/<ONDEMAND_DIR>`: where the on-demand daemon's plist is written.
pub const ONDEMAND_DIR: &str = "launchd";

/// `<state dir>/<DAEMON_LOG>`: a daemon's stderr when launchd or a wrapper started it.
pub const DAEMON_LOG: &str = "daemon.log";

/// `mmrc service install`, for `mmrc setup`: what failed is returned (and printed by setup).
pub fn install_for_setup() -> anyhow::Result<()> {
    install()
}

/// Entry point for `mmrc service <args>`.
pub fn main(args: &[String]) -> i32 {
    let res = match args.first().map(String::as_str) {
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("print") => print(),
        // Exit 0 if `install` would change nothing, the service loaded (used by `mmrc
        // setup`).
        Some("check") => return if up_to_date() { 0 } else { 1 },
        // After a farm upgrade swapped the binary: only an installed service
        // is brought up to date; nothing is installed that the user did not install.
        Some("refresh") => refresh(),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("mmrc service: {e:#}");
            1
        }
    }
}

/// `PATH` of every daemon, however it is started: a cargo invocation's `PATH` (rustup shims,
/// Homebrew, ...) must not decide what the daemon runs.
pub const DAEMON_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// The one environment of every daemon start, service or autostart, so an
/// autostarted daemon is equivalent to the service's: [`DAEMON_PATH`], plus `HOME`,
/// `MMRC_SOCKET` (absolute) and `MMRC_LOG` when set,
/// `RUSTUP_HOME`, `CARGO_HOME` and `HOMEBREW_PREFIX` when set to other than their defaults
/// (`~/.rustup`; `~/.cargo`; `/opt/homebrew`, `/usr/local`), and `MMRC_DIR` and
/// `MMRC_CONFIG` always: the resolved state dir and config file (absolute), because the
/// daemon's environment may lack what resolved them (`XDG_CACHE_HOME`, `XDG_CONFIG_HOME`).
/// Never `TMPDIR`, `USER` or `LOGNAME`: the service manager gives the user's own, and the
/// caller's temp dir may be one shell's, gone when it ends. Under `test-hooks`, also every `MMRC_TEST_*` of
/// this process, so daemons started apart from the test get their hooks.
///
/// A value that is not UTF-8 is an error naming it: the plist, the unit and
/// `systemd-run` carry text, and a lossy copy would send the daemon to another path.
pub fn daemon_env(
    getenv: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Vec<(String, String)>, String> {
    #[cfg(feature = "test-hooks")]
    let hooks: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| k.starts_with("MMRC_TEST_"))
        .collect();
    #[cfg(not(feature = "test-hooks"))]
    let hooks: Vec<String> = Vec::new();
    daemon_env_with(getenv, &hooks)
}

/// A warning for each of `MMRC_CONFIG`, `MMRC_SOCKET` and `MMRC_DIR` set to a
/// relative path: the service is given it made absolute from this dir, while every
/// command and wrapper resolves it from its own (cargo runs wrappers in each crate's dir).
fn relative_env_warnings(getenv: &dyn Fn(&str) -> Option<OsString>) -> Vec<String> {
    ["MMRC_CONFIG", "MMRC_SOCKET", "MMRC_DIR"]
        .into_iter()
        .filter_map(|k| {
            let v = PathBuf::from(getenv(k).filter(|v| !v.is_empty())?);
            v.is_relative().then(|| {
                format!(
                    "{k} is a relative path ({}): the service uses {}, but other commands and \
                     cargo's wrappers resolve it from their own dir. Set it to an absolute path",
                    v.display(),
                    abs(&v).display()
                )
            })
        })
        .collect()
}

/// `v`, the value of `k` for a daemon, as text; not UTF-8: the error [`daemon_env`] returns.
fn utf8(k: &str, v: impl Into<OsString>) -> Result<String, String> {
    v.into().into_string().map_err(|v| {
        format!(
            "{k} is not valid UTF-8 ({}). A service definition cannot name it. Use a UTF-8 path",
            v.to_string_lossy()
        )
    })
}

/// [`daemon_env`], passing the variables named in `hooks` (`MMRC_TEST_*`) too.
fn daemon_env_with(
    getenv: &dyn Fn(&str) -> Option<OsString>,
    hooks: &[String],
) -> Result<Vec<(String, String)>, String> {
    let set = |k: &str| getenv(k).filter(|v| !v.is_empty());
    let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
    let p = config::paths_with(getenv);
    // A Windows task runs with the user's logon environment, `PATH` included.
    let mut env = if cfg!(windows) {
        Vec::new()
    } else {
        vec![("PATH".to_string(), DAEMON_PATH.to_string())]
    };
    let mut push = |k: &str, v: OsString| -> Result<(), String> {
        env.push((k.to_string(), utf8(k, v)?));
        Ok(())
    };
    if let Some(v) = set("HOME") {
        push("HOME", v)?;
    }
    push("MMRC_DIR", abs(p.dir).into())?;
    if set("MMRC_SOCKET").is_some() {
        push("MMRC_SOCKET", abs(p.socket).into())?;
    }
    // Always, like the state dir: the daemon's environment may lack what
    // resolved it (`XDG_CONFIG_HOME` on Linux), and it must read the file setup writes.
    push("MMRC_CONFIG", abs(p.config_file).into())?;
    if let Some(v) = set("MMRC_LOG") {
        push("MMRC_LOG", v)?;
    }
    // Toolchain homes in custom places, or the daemon lists none there.
    let home = getenv("HOME").map(PathBuf::from);
    if let Some(v) = set("RUSTUP_HOME")
        && home
            .as_ref()
            .is_none_or(|h| Path::new(&v) != h.join(".rustup"))
    {
        push("RUSTUP_HOME", v)?;
    }
    // Cargo's home in a custom place: the daemon reads its config for wrapper drift.
    if let Some(v) = set("CARGO_HOME")
        && home.is_none_or(|h| Path::new(&v) != h.join(".cargo"))
    {
        push("CARGO_HOME", v)?;
    }
    if let Some(v) = set("HOMEBREW_PREFIX")
        && !["/opt/homebrew", "/usr/local"]
            .iter()
            .any(|d| Path::new(&v) == Path::new(d))
    {
        push("HOMEBREW_PREFIX", v)?;
    }
    for k in hooks {
        if let Some(v) = getenv(k) {
            push(k, v)?;
        }
    }
    Ok(env)
}

/// This binary, by a path that outlives an upgrade: what the service runs. A package
/// manager may keep it in a versioned dir behind a symlink (`<prefix>/bin/mmrc` ->
/// `../Cellar/mmrc/<version>/bin/mmrc`, a Nix profile), and an upgrade removes the
/// versioned path but moves the symlink. So the path this process was started by, or its name's
/// `PATH` entry, is kept when it is a symlink to this binary; else the canonical path.
fn this_exe() -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        return mmrc_program();
    }
    // Reached through mmrc's own link (first on `PATH` in the shells setup set up): the install
    // the link names, whichever way this process was started.
    let bin = crate::activation::bin_dir();
    let behind = |p: PathBuf| match std::fs::read_link(&p) {
        Ok(t) if t.is_absolute() && p.parent() == Some(&*bin) => t,
        _ => p,
    };
    let exe = behind(undeleted(std::env::current_exe()?));
    let canon = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    let argv0 = std::env::args_os().next().map(PathBuf::from).map(behind);
    let on_path: Vec<PathBuf> = match (canon.file_name(), std::env::var_os("PATH")) {
        (Some(name), Some(path)) => std::env::split_paths(&path)
            .map(|d| behind(d.join(name)))
            .collect(),
        _ => Vec::new(),
    };
    Ok(stable_path(
        &canon,
        std::iter::once(exe).chain(argv0).chain(on_path),
    ))
}

/// The first of `candidates` that is another plain absolute path (no `.` or `..`) to the file
/// at `canon` (canonical), under the same file name; else `canon`. A link under another name
/// runs this binary as another tool (`cli::by_name`: `mmrc-rustdoc`), never the daemon.
pub(crate) fn stable_path(canon: &Path, candidates: impl IntoIterator<Item = PathBuf>) -> PathBuf {
    use std::path::Component;
    candidates
        .into_iter()
        .find(|c| {
            c.is_absolute()
                && c.as_path() != canon
                && c.file_name() == canon.file_name()
                && c.components()
                    .all(|x| matches!(x, Component::RootDir | Component::Normal(_)))
                && c.canonicalize().is_ok_and(|r| r == canon)
        })
        .unwrap_or_else(|| canon.to_path_buf())
}

/// The binary the service runs (its `ProgramArguments[0]` / `ExecStart`), as `install` writes
/// it: this one ([`this_exe`]). `mmrc setup` names it as cargo's `build.rustc-wrapper` once
/// the service is up to date, so plain cargo reaches this daemon by its absolute path.
pub fn program() -> std::io::Result<PathBuf> {
    this_exe()
}

/// `exe` (a `current_exe`), or, when that binary was replaced while this process ran (Linux
/// then adds ` (deleted)` to its name), the new one at its path.
fn undeleted(exe: PathBuf) -> PathBuf {
    let path = exe
        .to_str()
        .and_then(|p| p.strip_suffix(" (deleted)"))
        .map(PathBuf::from);
    match path {
        Some(p) if !exe.exists() && p.is_file() => p,
        _ => exe,
    }
}

/// This mmrc by a path named `mmrc` that is not one of mmrc's own links: `current_exe`,
/// canonical. On Windows, where a link is a hard link (or a copy) named for what it stands for
/// (`cargo.exe`, `rustc.exe`), a link run is mapped to the installed binary it is: cargo's
/// `build.rustc-wrapper`, else an `mmrc.exe` on `PATH`, else the `mmrc.exe` link.
pub fn mmrc_program() -> std::io::Result<PathBuf> {
    let exe = undeleted(std::env::current_exe()?);
    let exe = crate::sys::fs::simplified(&exe.canonicalize().unwrap_or(exe));
    if !cfg!(windows) {
        return Ok(exe);
    }
    use crate::activation as act;
    let bin = act::bin_dir();
    let libexec = crate::rustc_entry::link_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let ours = |p: &Path| {
        p.parent()
            .is_some_and(|d| act::is_bin_dir(d, &bin) || act::is_bin_dir(d, &libexec))
    };
    let named = |p: &Path| crate::sys::fs::is_program_named(p, "mmrc");
    if named(&exe) && !ours(&exe) {
        return Ok(exe);
    }
    let cargo_home = crate::cargo_config::cargo_home(&|k| std::env::var_os(k));
    let on_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|d| act::link_in(&d, "mmrc"));
    let installed = crate::cargo_config::configured_wrapper(&cargo_home)
        .into_iter()
        .chain(on_path)
        .find(|c| named(c) && !ours(c) && c.is_file() && crate::sys::fs::same_program(c, &exe));
    if let Some(c) = installed {
        return Ok(crate::sys::fs::simplified(&c.canonicalize().unwrap_or(c)));
    }
    let link = act::link_in(&bin, act::MMRC_LINK);
    if crate::sys::fs::same_program(&link, &exe) {
        return Ok(link);
    }
    Ok(exe)
}

/// The binary this daemon stands for: on Windows, where it runs from a copy, the installed one
/// the copy was made from ([`windows::INSTALLED_EXE_ENV`]); else this process's.
pub fn daemon_exe() -> std::io::Result<PathBuf> {
    if cfg!(windows)
        && let Some(p) = std::env::var_os(windows::INSTALLED_EXE_ENV).filter(|p| !p.is_empty())
    {
        return Ok(p.into());
    }
    // Linux names a replaced binary "<path> (deleted)".
    std::env::current_exe().map(undeleted)
}

fn exe() -> anyhow::Result<PathBuf> {
    let exe = this_exe()?;
    let canon = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    if canon.components().any(|c| c.as_os_str() == "target") {
        eprintln!(
            "mmrc service: warning: {} looks like a build output. The service will run it \
             from there (install with `cargo install --path .` first?)",
            exe.display()
        );
    }
    Ok(exe)
}

/// This user's home, as the state dir's (`HOME`, else the password database's).
fn home() -> PathBuf {
    crate::fsutil::home_dir()
}

/// Where the service definition lives.
pub fn service_file() -> PathBuf {
    if cfg!(windows) {
        return windows::service_file();
    }
    if cfg!(target_os = "macos") {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{LAUNCHD_LABEL}.plist"))
    } else {
        systemd_unit_dir(&|k| std::env::var_os(k)).join(SYSTEMD_UNIT)
    }
}

/// The dir the systemd units are written to, for the environment `getenv` reads:
/// `~/.config/systemd/user`, where the systemd user manager looks. The
/// manager does not see an `XDG_CONFIG_HOME` set in a shell's rc file, so following the
/// shell's would put the units where `systemctl --user enable` can't find them.
fn systemd_unit_dir(getenv: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    getenv("HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(home, PathBuf::from)
        .join(".config/systemd/user")
}

/// True if the service is installed for this user: the launchd plist, or the systemd unit,
/// exists.
pub fn installed() -> bool {
    service_file().exists()
}

/// Whether the installed service brings up the daemon on `socket`: installed, and its
/// definition names that socket (or names none readable: then any, as a definition this module
/// did not write). A wrapper for another state dir or socket expects nothing from it.
pub fn serves(socket: &Path) -> bool {
    installed() && installed_socket().is_none_or(|s| same_socket(&s, socket))
}

/// Whether socket paths `a` and `b` name the same socket: compared with their dirs canonical
/// (symlinks resolved), so a socket reached through a symlinked dir counts; a dir that is not
/// there yet compares as spelled.
fn same_socket(a: &Path, b: &Path) -> bool {
    let canon = |p: &Path| {
        let p = abs(p);
        match (p.parent().map(std::fs::canonicalize), p.file_name()) {
            (Some(Ok(dir)), Some(name)) => dir.join(name),
            _ => p,
        }
    };
    canon(a) == canon(b)
}

/// `p` made absolute (as the definitions name it).
fn abs(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The socket the installed service's definition listens on: the plist's `SockPathName`, or
/// the socket unit's `ListenStream=`.
fn installed_socket() -> Option<PathBuf> {
    if cfg!(windows) {
        return windows::installed_socket();
    }
    if cfg!(target_os = "macos") {
        plist_socket(&std::fs::read_to_string(service_file()).ok()?)
    } else {
        unit_socket(&std::fs::read_to_string(service_file().with_file_name(SYSTEMD_SOCKET)).ok()?)
    }
}

/// The `SockPathName` of a plist [`plist_for`] wrote.
fn plist_socket(text: &str) -> Option<PathBuf> {
    let mut lines = text.lines().map(str::trim);
    lines.find(|l| *l == "<key>SockPathName</key>")?;
    let v = lines
        .next()?
        .strip_prefix("<string>")?
        .strip_suffix("</string>")?;
    Some(PathBuf::from(xml_unescape(v)))
}

/// The `ListenStream=` of a socket unit [`systemd_units`] wrote.
fn unit_socket(text: &str) -> Option<PathBuf> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("ListenStream="))
        .map(|v| PathBuf::from(v.replace("%%", "%")))
}

/// The tag of `socket` in the on-demand daemon's label and unit: 8 hex digits of its absolute
/// path's BLAKE3.
fn socket_tag(socket: &Path) -> String {
    use crate::sys::fs::OsStrExt;
    blake3::hash(abs(socket).as_os_str().as_bytes()).to_hex()[..8].to_string()
}

/// The launchd label of the on-demand daemon for `socket`: one per socket, so wrappers of
/// different state dirs never boot out each other's daemon.
pub fn ondemand_label(socket: &Path) -> String {
    format!("{ONDEMAND_LABEL}.{}", socket_tag(socket))
}

/// The systemd transient unit of the on-demand daemon for `socket`, without `.service`:
/// one per socket, so a second state dir's daemon can start beside the first.
pub fn ondemand_unit(socket: &Path) -> String {
    format!("{ONDEMAND_UNIT}-{}", socket_tag(socket))
}

/// Whether launchd label `name` is an on-demand daemon's ([`ondemand_label`]).
pub fn is_ondemand_label(name: &str) -> bool {
    name.strip_prefix(ONDEMAND_LABEL)
        .is_some_and(|rest| rest.starts_with('.'))
}

/// The files of the service definition for this platform, with their contents. A path or
/// value that is not UTF-8 is an error ([`daemon_env`]).
fn definition(exe: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    if cfg!(windows) {
        return windows::definition(exe);
    }
    let paths = config::paths();
    let socket = std::path::absolute(&paths.socket).unwrap_or(paths.socket);
    let env = daemon_env(&|k| std::env::var_os(k)).map_err(anyhow::Error::msg)?;
    utf8("the mmrc binary", exe).map_err(anyhow::Error::msg)?;
    utf8("the socket path", &socket).map_err(anyhow::Error::msg)?;
    Ok(if cfg!(target_os = "macos") {
        let log = paths.dir.join(DAEMON_LOG);
        vec![(service_file(), launchd_plist(exe, &log, &socket, &env))]
    } else {
        let (sock, svc) = systemd_units(exe, &socket, &env);
        let socket_file = service_file().with_file_name(SYSTEMD_SOCKET);
        vec![(socket_file, sock), (service_file(), svc)]
    })
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// What [`parse_plist`] reads back from a plist this module wrote.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlistJob {
    pub label: String,
    pub program: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `StandardErrorPath`.
    pub log: Option<PathBuf>,
}

/// Read back the job of a plist written by [`launchd_plist`] or [`ondemand_plist`] (their
/// layout only; for the fake `launchctl` and tests).
#[cfg(any(test, feature = "test-hooks"))]
pub fn parse_plist(text: &str) -> PlistJob {
    let unescape = xml_unescape;
    fn inner<'a>(line: &'a str, tag: &str) -> Option<&'a str> {
        line.trim()
            .strip_prefix(&format!("<{tag}>"))?
            .strip_suffix(&format!("</{tag}>"))
    }
    let mut job = PlistJob::default();
    let mut section = "";
    let mut key: Option<String> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(k) = inner(t, "key") {
            let k = unescape(k);
            // Top-level keys are indented four spaces.
            if line.starts_with("    <key>") && !line.starts_with("     ") {
                section = match k.as_str() {
                    "Label" => "label",
                    "ProgramArguments" => "program",
                    "EnvironmentVariables" => "env",
                    "StandardErrorPath" => "log",
                    _ => "",
                };
                key = None;
            } else {
                key = Some(k);
            }
            continue;
        }
        if let Some(v) = inner(t, "string") {
            let v = unescape(v);
            match section {
                "label" => job.label = v,
                "program" => job.program.push(v),
                "env" => {
                    if let Some(k) = key.take() {
                        job.env.push((k, v));
                    }
                }
                "log" => job.log = Some(PathBuf::from(v)),
                _ => {}
            }
        }
    }
    job
}

/// The hidden `mmrc __test-launchctl` (test builds only), standing in for the service
/// manager a wrapper asks for a daemon on demand: `bootstrap <domain> <plist>` (launchctl) or
/// `--user --unit <u> --collect [--setenv=K=V].. <exe> daemon` (systemd-run). It starts the
/// job's program detached (its own session, through `spawn_long_lived`), with exactly the
/// job's environment and its output appended to the job's log, and exits 0 without waiting.
/// The daemon binds the socket itself, under `daemon.lock` (no socket activation).
#[cfg(feature = "test-hooks")]
pub fn fake_launchctl_main(args: &[String]) -> i32 {
    #[cfg(feature = "test-hooks")]
    if let Some(task) = windows::fake_schtasks(args) {
        let words = match task {
            Ok(w) if w.is_empty() => return 0,
            Ok(w) => w,
            Err(e) => {
                eprintln!("fake schtasks: {e}");
                return 2;
            }
        };
        // A task runs with the user's environment.
        return fake_start(&words, std::env::vars_os().collect(), None);
    }
    let (program, env, log) = match args.first().map(String::as_str) {
        Some("bootstrap") if args.len() == 3 => {
            let text = match std::fs::read_to_string(&args[2]) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("fake launchctl: {}: {e}", args[2]);
                    return 5;
                }
            };
            let job = parse_plist(&text);
            (job.program, job.env, job.log)
        }
        Some("--user") => {
            let mut env = Vec::new();
            let mut rest = args[1..].iter();
            let mut program = Vec::new();
            while let Some(a) = rest.next() {
                if a == "--unit" {
                    rest.next();
                } else if let Some(kv) = a.strip_prefix("--setenv=") {
                    let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                    env.push((k.to_string(), v.to_string()));
                } else if a.starts_with("--") {
                } else {
                    program.push(a.clone());
                    program.extend(rest.by_ref().cloned());
                }
            }
            (program, env, None)
        }
        _ => {
            eprintln!("fake launchctl: unsupported: {args:?}");
            return 2;
        }
    };
    let env = env.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
    fake_start(&program, env, log)
}

/// Start `program` (with its arguments) for the fake service manager: detached, with exactly
/// `env`, its output appended to `log`; print its pid.
#[cfg(feature = "test-hooks")]
fn fake_start(
    program: &[String],
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    log: Option<PathBuf>,
) -> i32 {
    use crate::spawn::{Io, Spec, spawn_long_lived};
    let Some((exe, rest)) = program.split_first() else {
        eprintln!("fake launchctl: no program");
        return 2;
    };
    let out = |p: &Option<PathBuf>| {
        p.as_ref()
            .and_then(|p| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .ok()
            })
            .map_or(Io::Null, |f| Io::Fd(f.into()))
    };
    let spec = Spec {
        program: exe.into(),
        args: rest.iter().map(Into::into).collect(),
        env,
        cwd: Some("/".into()),
    };
    // Task Scheduler's task inherits nothing from whoever asked for it.
    #[cfg(windows)]
    if log.is_none() {
        return match crate::spawn::spawn_inheriting_nothing(&spec) {
            Ok(pid) => {
                println!("{pid}");
                0
            }
            Err(e) => {
                eprintln!("fake launchctl: {exe}: {e}");
                1
            }
        };
    }
    match spawn_long_lived(&spec, [Io::Null, out(&log), out(&log)], &[], true) {
        Ok(child) => {
            println!("{}", child.pid);
            0
        }
        Err(e) => {
            eprintln!("fake launchctl: {exe}: {e}");
            1
        }
    }
}

/// launchd agent, socket-activated: launchd owns the listening socket (`Sockets` →
/// `Listeners`, mode 0600), so connects queue in its backlog while the daemon starts or
/// restarts. Started at login and kept alive, whatever its exit status.
pub fn launchd_plist(exe: &Path, log: &Path, socket: &Path, env: &[(String, String)]) -> String {
    plist_for(LAUNCHD_LABEL, true, exe, log, socket, env)
}

/// The plist `start_on_demand` bootstraps when no service is installed: the
/// service's, under [`ondemand_label`], started at load and socket-activated after it exits
/// (no `KeepAlive`: it is not a service the user installed).
pub fn ondemand_plist(exe: &Path, log: &Path, socket: &Path, env: &[(String, String)]) -> String {
    plist_for(&ondemand_label(socket), false, exe, log, socket, env)
}

fn plist_for(
    label: &str,
    keep_alive: bool,
    exe: &Path,
    log: &Path,
    socket: &Path,
    env: &[(String, String)],
) -> String {
    let x = |s: &str| xml_escape(s);
    let vars = plist_env(env);
    let log = x(&log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{vars}    </dict>
    <key>Sockets</key>
    <dict>
        <key>Listeners</key>
        <dict>
            <key>SockPathName</key>
            <string>{socket}</string>
            <key>SockPathMode</key>
            <integer>384</integer>
            <key>SockType</key>
            <string>stream</string>
        </dict>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <{keep_alive}/>
    <key>ExitTimeOut</key>
    <integer>{exit_timeout}</integer>
    <key>SoftResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{nofile}</integer>
    </dict>
    <key>HardResourceLimits</key>
    <dict>
        <key>NumberOfFiles</key>
        <integer>{nofile}</integer>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = x(label),
        keep_alive = keep_alive,
        exit_timeout = STOP_TIMEOUT_SECS,
        exe = x(&exe.display().to_string()),
        socket = x(&socket.display().to_string()),
        // launchd's default soft limit is 256 fds.
        nofile = crate::daemon::server::nofile_target(u64::MAX),
    )
}

/// A plist's `EnvironmentVariables` entries for `env`, one key and string each.
fn plist_env(env: &[(String, String)]) -> String {
    let mut vars = String::new();
    for (k, v) in env {
        vars.push_str(&format!(
            "        <key>{}</key>\n        <string>{}</string>\n",
            xml_escape(k),
            xml_escape(v)
        ));
    }
    vars
}

/// The launchd agent that starts `mmrc menubar` at login, in a GUI session only, with the
/// daemon's environment `env`: started again if it crashes, not after it quits (exit 0).
pub fn menubar_plist(exe: &Path, log: &Path, env: &[(String, String)]) -> String {
    let x = |p: &Path| xml_escape(&p.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MENUBAR_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>menubar</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
{vars}    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        exe = x(exe),
        vars = plist_env(env),
        log = x(log),
    )
}

/// The program a service definition `text` runs, as [`launchd_plist`] or [`systemd_units`]
/// write it: the plist's first `ProgramArguments` string, or the unit's first `ExecStart`
/// word. Used to see what a peer's service runs.
pub fn definition_program(text: &str) -> Option<PathBuf> {
    if text.contains("<Exec>") {
        return windows::task_program(text);
    }
    let mut lines = text.lines().map(str::trim);
    if lines.clone().any(|l| l == "<key>ProgramArguments</key>") {
        lines.find(|l| *l == "<key>ProgramArguments</key>")?;
        let v = lines
            .find(|l| l.starts_with("<string>"))?
            .strip_prefix("<string>")?
            .strip_suffix("</string>")?;
        return Some(PathBuf::from(xml_unescape(v)));
    }
    let exec = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("ExecStart="))?;
    let Some(quoted) = exec.strip_prefix('"') else {
        return exec.split_whitespace().next().map(PathBuf::from);
    };
    let mut out = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(PathBuf::from(out)),
            '\\' => out.push(chars.next()?),
            '%' => {
                chars.next()?;
                out.push('%');
            }
            c => out.push(c),
        }
    }
    None
}

/// systemd quoting for one `ExecStart` word or `Environment` assignment.
fn systemd_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

/// systemd user units, socket-activated: `mmrc.socket` owns the listening socket
/// (mode 0600, backlog 1024), so connects queue while the daemon starts or restarts;
/// `mmrc.service` runs the daemon on it, always restarted, from login on.
pub fn systemd_units(exe: &Path, socket: &Path, env: &[(String, String)]) -> (String, String) {
    let mut envs = String::new();
    for (k, v) in env {
        envs.push_str(&format!(
            "Environment={}\n",
            systemd_quote(&format!("{k}={v}"))
        ));
    }
    let socket_unit = format!(
        "[Unit]\n\
         Description=mmrc compile daemon socket\n\
         \n\
         [Socket]\n\
         ListenStream={}\n\
         SocketMode=0600\n\
         Backlog=1024\n\
         \n\
         [Install]\n\
         WantedBy=sockets.target\n",
        socket.display().to_string().replace('%', "%%"),
    );
    // `OOMPolicy=continue`: the kernel killing one compile the daemon runs for a peer for want of
    // memory does not stop the daemon with it.
    let service_unit = format!(
        "[Unit]\n\
         Description=mmrc compile daemon (compiles each Rust unit once per machine)\n\
         Requires={SYSTEMD_SOCKET}\n\
         After={SYSTEMD_SOCKET}\n\
         \n\
         [Service]\n\
         ExecStart={} daemon\n\
         {envs}\
         Restart=always\n\
         RestartSec=2\n\
         TimeoutStopSec={STOP_TIMEOUT_SECS}\n\
         KillMode=mixed\n\
         OOMPolicy=continue\n\
         LimitNOFILE=65536\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        systemd_quote(&exe.display().to_string()),
    );
    (socket_unit, service_unit)
}

/// `MMRC_TEST_SERVICE_DRY_RUN=1` (only under `test-hooks`): write and print the files, but
/// run no `launchctl` or `systemctl`.
fn dry_run() -> bool {
    #[cfg(feature = "test-hooks")]
    {
        std::env::var_os("MMRC_TEST_SERVICE_DRY_RUN").is_some_and(|v| v == "1")
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        false
    }
}

/// The program run as service-manager command `cmd` (`launchctl`, `systemctl`): under
/// `test-hooks`, `MMRC_TEST_LAUNCHCTL` when set (a fake that logs its calls, so the paths
/// past the dry run are tested without touching the real service manager).
fn manager(cmd: &str) -> std::ffi::OsString {
    #[cfg(feature = "test-hooks")]
    if let Some(fake) = std::env::var_os("MMRC_TEST_LAUNCHCTL").filter(|v| !v.is_empty()) {
        return fake;
    }
    cmd.into()
}

/// Run a service-manager command; `Err` carries its output.
fn run(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = Command::new(manager(cmd))
        .args(args)
        .output()
        .map_err(|e| anyhow::anyhow!("running {cmd}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    anyhow::bail!(
        "`{cmd} {}` failed ({}): {}",
        args.join(" "),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// A daemon started some other way (autostart, by hand) holds the socket path: tell it to stop
/// (it stops at once, without a drain: the wrappers of compiles it was running compile them
/// themselves), and wait (up to `settle`) until it has let go of `daemon.lock`, which it holds
/// until it has saved its counters and removed the socket, so the service's socket takes over
/// the path. `Ok(true)` if one was stopped.
pub(crate) fn stop_autostarted(
    paths: &config::Paths,
    settle: std::time::Duration,
) -> anyhow::Result<bool> {
    // A daemon holds its lock from start until after its drain: whatever answers on the
    // socket without one is no daemon.
    let started = std::time::Instant::now();
    loop {
        let a_daemon = !daemon_lock_free(&paths.dir);
        match crate::cli::control_within(
            &paths.socket,
            crate::protocol::Control::Shutdown,
            SHUTDOWN_ANSWER,
        ) {
            Ok(_) => break,
            // A daemon that closed the connection before its reply is on its way out (an older
            // build exits before answering), and one that accepts nothing is draining (launchd's
            // bootout sent it SIGTERM); its lock says when it is gone.
            Err(e) if (hung_up(&e) || no_answer(&e)) && a_daemon => break,
            // No lock, yet something hung up: a socket being torn down (launchd's, just booted
            // out) or a daemon between its exit and its successor. Asked again shortly, it
            // answers, refuses, or shows its lock.
            Err(e) if hung_up(&e) && started.elapsed() < CLOSING_PATIENCE => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) if crate::cli::no_daemon(&e) => {
                // A socket file nobody listens on: the service's socket replaces it. A daemon
                // that holds its lock meanwhile is on its way out (draining, or handing over
                // as it was told to stop): its lock says when it is gone.
                let _ = std::fs::remove_file(&paths.socket);
                if a_daemon {
                    break;
                }
                return Ok(false);
            }
            Err(e) => anyhow::bail!(
                "could not stop the running daemon on {} ({e}). Stop it (`mmrc stop`) and run \
                 `mmrc service install` again",
                paths.socket.display()
            ),
        }
    }
    if !daemon_lock_free(&paths.dir) {
        println!("mmrc: waiting (up to {settle:?}) for the running daemon to exit");
    }
    if !crate::daemon::server::wait_daemon_lock_free(&paths.dir, settle) {
        anyhow::bail!(
            "the running daemon on {} was asked to stop but still runs after {settle:?}; \
             run `mmrc service install` again once it has exited",
            paths.socket.display()
        );
    }
    Ok(true)
}

/// The other end closed the connection: cleanly (`UnexpectedEof`), or with our request still
/// unread (a reset, or a broken pipe while it was being written).
fn hung_up(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
    )
}

/// The connection got no reply in time: a draining daemon has stopped accepting, so a request
/// waits in the socket's backlog.
fn no_answer(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// How long [`stop_autostarted`] waits for a daemon's answer to `Shutdown`, which a daemon
/// that accepts writes before it stops.
const SHUTDOWN_ANSWER: std::time::Duration = std::time::Duration::from_secs(5);

pub(crate) use crate::daemon::server::daemon_lock_free;

/// How long [`stop_autostarted`] keeps asking a socket that hangs up with no daemon's lock held
/// before taking it as something other than mmrc.
const CLOSING_PATIENCE: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a failing `launchctl bootstrap` is tried again.
const BOOTSTRAP_TRIES: std::time::Duration = std::time::Duration::from_secs(8);

/// How long `install` (and `uninstall --purge`) waits for a running daemon to exit: its drain
/// ([`crate::daemon::server::DRAIN_MAX`]) and then some, as the service managers wait.
pub(crate) const SETTLE: std::time::Duration = std::time::Duration::from_secs(STOP_TIMEOUT_SECS);

/// launchd's domains for this user's jobs: `gui/<uid>` (a GUI login session: console or Screen
/// Sharing) and `user/<uid>` (any session, an ssh login included).
fn domains() -> [String; 2] {
    // SAFETY: getuid cannot fail.
    let uid = crate::sys::uid();
    [format!("gui/{uid}"), format!("user/{uid}")]
}

/// The launchd domain this user's jobs are loaded into: `gui/<uid>`
/// while the user has a GUI login session; else (an ssh-only session on a Mac nobody is logged
/// in at) `user/<uid>`, which runs them only while the user has some session. `launchctl` is
/// the program run as `launchctl` (a fake under test).
pub(crate) fn launchd_domain_with(launchctl: &Path) -> String {
    let [gui, user] = domains();
    let spec = crate::spawn::Spec {
        program: launchctl.into(),
        args: vec!["print".into(), gui.clone().into()],
        env: std::env::vars_os().collect(),
        cwd: None,
    };
    if crate::spawn::output(&spec).is_ok_and(|o| o.status.success()) {
        gui
    } else {
        user
    }
}

/// [`launchd_domain_with`] the real `launchctl`.
fn launchd_domain() -> String {
    launchd_domain_with(Path::new(&manager("/bin/launchctl")))
}

/// Whether systemd stops this user's services, the daemon's with them, when their last session
/// ends, on a machine where nobody logs in at a desktop: an ssh logout would take it out of
/// its farm. False where that can't be asked.
pub(crate) fn stops_at_logout() -> bool {
    if !cfg!(target_os = "linux") || dry_run() || has_desktop() {
        return false;
    }
    let uid = crate::sys::uid().to_string();
    let out = Command::new(manager("loginctl"))
        .args(["show-user", &uid, "--property=Linger"])
        .stdin(std::process::Stdio::null())
        .output();
    out.is_ok_and(|o| lingers(&String::from_utf8_lossy(&o.stdout)) == Some(false))
}

/// What `loginctl show-user --property=Linger` says; `None` if it says nothing of it.
fn lingers(out: &str) -> Option<bool> {
    match out.trim().strip_prefix("Linger=")? {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Turn systemd's lingering on or off for this user: with it, their services run from boot on
/// and past a logout. Never asks for a password.
pub(crate) fn set_linger(on: bool) -> anyhow::Result<()> {
    let verb = if on {
        "enable-linger"
    } else {
        "disable-linger"
    };
    run("loginctl", &["--no-ask-password", verb])
}

/// Why this machine can't run a systemd user service, and what to do (Linux): said before
/// anything is planned, in place of `systemctl`'s own error.
pub(crate) fn no_user_services() -> Option<String> {
    if !cfg!(target_os = "linux") || dry_run() || manager("systemctl") != "systemctl" {
        return None;
    }
    let booted = Path::new("/run/systemd/system").is_dir();
    let wsl = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .is_ok_and(|r| r.to_lowercase().contains("microsoft"));
    let bus = || run("systemctl", &["--user", "show-environment"]).map_err(|e| format!("{e:#}"));
    systemd_missing(booted, wsl, &bus)
}

/// [`no_user_services`], for a machine systemd `booted` or not, under WSL or not, whose user
/// service manager answers as `bus` says.
fn systemd_missing(
    booted: bool,
    wsl: bool,
    bus: &dyn Fn() -> Result<(), String>,
) -> Option<String> {
    if !booted && wsl {
        return Some(
            "mmrc's daemon is a systemd user service, and systemd is off in this WSL \
             distribution: add the lines `[boot]` and `systemd=true` to /etc/wsl.conf, run \
             `wsl --shutdown` in Windows, then start it again and rerun this command"
                .into(),
        );
    }
    if !booted {
        return Some(
            "mmrc's daemon is a systemd user service, and this machine (a container?) was not \
             started with systemd: use one that was"
                .into(),
        );
    }
    let e = bus().err()?;
    Some(format!(
        "mmrc's daemon is a systemd user service, and this session cannot reach this user's \
         service manager ({e}): under `su` or `sudo -u` there is none. Log in as this user \
         (over ssh, say, or with `sudo machinectl shell <user>@`) and rerun this command"
    ))
}

/// Whether a service task is left registered with its definition gone (Windows): an install
/// that failed half way.
pub(crate) fn left_registered() -> bool {
    cfg!(windows) && !installed() && loaded()
}

/// What doctor says of a service that runs only while this user has a session: installed on a
/// Mac with no GUI login session for this user, or under a systemd that stops it at logout
/// ([`stops_at_logout`]). `None` otherwise.
pub fn session_hint() -> Option<String> {
    if !installed() || dry_run() {
        return None;
    }
    if stops_at_logout() {
        return Some(
            "the daemon stops when your last session on this machine ends (an ssh logout): run \
             `sudo loginctl enable-linger $USER` once, and it runs from boot on"
                .into(),
        );
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    session_note(&launchd_domain())
}

/// The warning for a service loaded into `domain`, if that is the `user/<uid>` one.
fn session_note(domain: &str) -> Option<String> {
    domain.starts_with("user/").then(|| {
        format!(
            "no GUI login session for this user, so the service runs in launchd's {domain} \
             domain: its daemon runs only while this user has a session (an ssh login), and not \
             after a restart until one starts. Log in at the Mac, or turn on automatic login, \
             then run `mmrc service install` again to load it into the GUI session"
        )
    })
}

fn print() -> anyhow::Result<()> {
    for (file, body) in definition(&exe()?)? {
        println!("# {}", file.display());
        print!("{body}");
    }
    Ok(())
}

/// What [`STAMP`] holds for the service run from `exe`.
fn binary_stamp(exe: &Path) -> String {
    use crate::sys::fs::MetadataExt;
    let stat =
        std::fs::metadata(exe).and_then(|m| crate::sys::fs::stat_of(exe, &m).map(|st| (m, st)));
    match stat {
        Ok((m, st)) => format!(
            "{}\n{}\n{} {} {} {}.{}\n",
            exe.display(),
            crate::build(),
            st.dev,
            st.ino,
            m.size(),
            m.mtime(),
            m.mtime_nsec()
        ),
        Err(_) => String::new(),
    }
}

/// Whether [`STAMP`] says the service was installed from `exe` as it is now.
pub(crate) fn stamp_matches(exe: &Path) -> bool {
    std::fs::read_to_string(config::paths().dir.join(STAMP)).is_ok_and(|s| s == binary_stamp(exe))
}

/// [`STAMP`] for `exe` as it is now (it was just signed in place: the same build).
pub(crate) fn write_stamp(exe: &Path) {
    let _ = std::fs::write(config::paths().dir.join(STAMP), binary_stamp(exe));
}

/// On macOS, `exe` signed with this Mac's own identity (made the first time), so macOS keeps
/// the daemon's drive access across upgrades (`signing`). A failure is a warning: the
/// service runs unsigned, and macOS may ask again after an upgrade.
fn sign_for_service(exe: &Path) {
    if !cfg!(target_os = "macos") {
        return;
    }
    // Under the test hooks, a binary outside `$HOME` (the build's own) is left as built.
    if cfg!(feature = "test-hooks") {
        let home = crate::fsutil::home_dir();
        let real = home.canonicalize().unwrap_or_else(|_| home.clone());
        let exe_real = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
        if !exe_real.starts_with(&home) && !exe_real.starts_with(&real) {
            return;
        }
    }
    let s = crate::signing::Signer::here();
    match s.ensure().and_then(|h| s.sign(exe, &h)) {
        Ok(true) => println!(
            "mmrc: signed {} with this Mac's own signing identity (macOS keeps its drive \
             access across upgrades)",
            exe.display()
        ),
        Ok(false) => {}
        Err(e) => println!(
            "mmrc: warning: could not sign {} ({e:#}). macOS may ask again for drive access \
             after an upgrade",
            exe.display()
        ),
    }
}

/// Whether the service is installed exactly as `install` would install it now: every file of
/// its definition as it would be written, installed from this binary, unchanged since, loaded by
/// the service manager, and its daemon there ([`daemon_runs`]).
pub fn up_to_date() -> bool {
    let Ok(exe) = this_exe() else {
        return false;
    };
    let stamp = config::paths().dir.join(STAMP);
    definition(&exe).is_ok_and(|files| {
        files
            .iter()
            .all(|(f, body)| std::fs::read_to_string(f).is_ok_and(|t| t == *body))
    }) && std::fs::read_to_string(stamp).is_ok_and(|s| s == binary_stamp(&exe))
        && loaded()
        && daemon_runs()
}

/// Whether the service's daemon runs, where nothing starts it again once it died (Windows'
/// Task Scheduler); elsewhere the service manager does.
fn daemon_runs() -> bool {
    #[cfg(windows)]
    return windows::answers(&config::paths());
    #[cfg(not(windows))]
    true
}

/// Whether the service manager has the service loaded, asked read-only: `launchctl print` of
/// its label, or its socket unit both active and enabled (`systemctl --user`). On macOS in
/// [`launchd_domain`] and in no other: one loaded over ssh stays in the user's domain after a
/// login at the Mac, and is loaded again to move. Under the test dry run, [`DRY_LOADED`] stands
/// for it.
fn loaded() -> bool {
    if cfg!(windows) {
        return windows::loaded();
    }
    if dry_run() {
        return config::paths().dir.join(DRY_LOADED).exists();
    }
    let quiet = |cmd: &str, args: &[&str]| {
        Command::new(manager(cmd))
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if cfg!(target_os = "macos") {
        let here = launchd_domain();
        domains().iter().all(|d| {
            quiet("launchctl", &["print", &format!("{d}/{LAUNCHD_LABEL}")]) == (*d == here)
        })
    } else {
        quiet(
            "systemctl",
            &["--user", "is-active", "--quiet", SYSTEMD_SOCKET],
        ) && quiet(
            "systemctl",
            &["--user", "is-enabled", "--quiet", SYSTEMD_SOCKET],
        )
    }
}

/// `mmrc service refresh`: reinstall the service if one is installed and not up to date
/// (the binary changed under it); without one, nothing.
fn refresh() -> anyhow::Result<()> {
    if !installed() {
        println!("no mmrc service installed: nothing to refresh");
        return Ok(());
    }
    migrate_cargo_jobs();
    if up_to_date() {
        println!("the mmrc service is up to date");
        return Ok(());
    }
    install()
}

/// The `build.jobs` an earlier setup wrote in cargo's config, moved to the daemon's jobs
/// file ([`crate::cargo_config::migrate_jobs`]); what happened is printed, a failure too
/// (`mmrc setup` does the same).
fn migrate_cargo_jobs() {
    use crate::cargo_config as cc;
    let home = cc::cargo_home(&|k| std::env::var_os(k));
    let record = crate::setup::record_file(cc::RECORD_FILE);
    let jobs_file = config::paths().dir.join(cc::JOBS_FILE);
    match cc::migrate_jobs(&home, &record, &jobs_file) {
        Ok(None) => {}
        Ok(Some((lines, backup))) => {
            let b = backup.map_or(String::new(), |b| format!(" (backup {})", b.display()));
            println!(
                "mmrc: cargo config: {}{b}. Cargo's jobs now follow the farm",
                lines.join(", ")
            );
        }
        Err(e) => println!("mmrc: cargo config: moving build.jobs: {e}. Run mmrc setup"),
    }
}

/// Install (or reinstall) the service. A no-op when it is [`up_to_date`]: a running daemon is
/// left alone. Files unchanged but the service not loaded: written again and loaded.
///
/// The old jobs are stopped before the definition is written, and a failure from then until
/// the service is loaded removes the definition: an installed definition makes every
/// wrapper wait for the daemon its service manager brings up, so it is never left unloaded.
fn install() -> anyhow::Result<()> {
    if up_to_date() {
        println!("mmrc: the service is installed and up to date");
        return Ok(());
    }
    let exe = exe()?;
    if cfg!(windows) {
        return windows::install(&exe);
    }
    if let Some(why) = no_user_services() {
        anyhow::bail!(why);
    }
    let paths = config::paths();
    let dry = dry_run();
    if !dry {
        sign_for_service(&exe);
    }
    config::create_state_dir(&paths.dir)?;
    if let Some(parent) = paths.socket.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let files = definition(&exe)?;
    for w in relative_env_warnings(&|k| std::env::var_os(k)) {
        println!("mmrc: warning: {w}");
    }
    // Only the binary changed under a loaded service: no reload. Its daemon sees the binary
    // replaced, drains and is started again on it by the service manager: one restart.
    let unchanged = files
        .iter()
        .all(|(f, body)| std::fs::read_to_string(f).is_ok_and(|t| t == *body));
    if unchanged && loaded() {
        std::fs::write(paths.dir.join(STAMP), binary_stamp(&exe))?;
        println!(
            "mmrc: the service's definition is unchanged: not reloaded. Its daemon restarts \
             on {} by itself",
            exe.display()
        );
        return Ok(());
    }
    // What a failed load puts back.
    let was: Vec<Option<String>> = (files.iter())
        .map(|(f, _)| std::fs::read_to_string(f).ok())
        .collect();
    // Reinstall: unload the previous definition (its socket and daemon) first; fails harmlessly
    // if none is loaded.
    // So is a daemon a wrapper asked for on demand: the service takes over from it.
    if !dry && cfg!(target_os = "macos") {
        for label in [LAUNCHD_LABEL.to_string(), ondemand_label(&paths.socket)] {
            for domain in domains() {
                let _ = run("launchctl", &["bootout", &format!("{domain}/{label}")]);
            }
        }
    } else if !dry {
        let ondemand = format!("{}.service", ondemand_unit(&paths.socket));
        let _ = run(
            "systemctl",
            &["--user", "stop", SYSTEMD_SOCKET, SYSTEMD_UNIT, &ondemand],
        );
    }
    let loaded = (|| {
        if stop_autostarted(&paths, SETTLE)? {
            println!("mmrc: stopped the running daemon so the service takes over its socket");
        }
        for (file, body) in &files {
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(file, body).with_context(|| format!("writing {}", file.display()))?;
            println!("mmrc: wrote {}", file.display());
            if dry {
                print!("{body}");
            }
        }
        if dry {
            println!("mmrc: dry run: no launchctl or systemctl");
            std::fs::write(paths.dir.join(DRY_LOADED), "")?;
        } else if cfg!(target_os = "macos") {
            let domain = launchd_domain();
            let plist = service_file().display().to_string();
            bootstrap(&domain, &plist)?;
            println!("mmrc: loaded {LAUNCHD_LABEL} into {domain}");
            if let Some(note) = session_note(&domain) {
                println!("mmrc: warning: {note}");
            }
        } else {
            run("systemctl", &["--user", "daemon-reload"])?;
            run(
                "systemctl",
                &["--user", "enable", "--now", SYSTEMD_SOCKET, SYSTEMD_UNIT],
            )?;
            println!(
                "mmrc: enabled and started {SYSTEMD_SOCKET} and {SYSTEMD_UNIT} \
                 (systemctl --user)"
            );
        }
        anyhow::Ok(())
    })();
    if let Err(e) = loaded {
        // The definition that was there before is loaded again, so the machine keeps a daemon.
        if !dry && was.iter().all(Option::is_some) {
            let back = (files.iter().zip(&was))
                .all(|((f, _), t)| std::fs::write(f, t.as_deref().unwrap_or_default()).is_ok());
            let again = if !back {
                false
            } else if cfg!(target_os = "macos") {
                let plist = service_file().display().to_string();
                bootstrap(&launchd_domain(), &plist).is_ok()
            } else {
                let start = ["--user", "enable", "--now", SYSTEMD_SOCKET, SYSTEMD_UNIT];
                run("systemctl", &["--user", "daemon-reload"]).is_ok()
                    && run("systemctl", &start).is_ok()
            };
            if again {
                println!("mmrc: the service runs as it was defined before");
                return Err(e);
            }
        }
        // Unloaded (booted out above, or never loaded): no definition is left to wait for.
        if !dry && !cfg!(target_os = "macos") {
            let _ = run(
                "systemctl",
                &["--user", "disable", SYSTEMD_SOCKET, SYSTEMD_UNIT],
            );
        }
        let mut removed = false;
        for (file, _) in &files {
            removed |= std::fs::remove_file(file).is_ok();
        }
        let _ = std::fs::remove_file(paths.dir.join(STAMP));
        if !dry && !cfg!(target_os = "macos") {
            let _ = run("systemctl", &["--user", "daemon-reload"]);
        }
        if removed {
            println!("mmrc: removed the service definition: the service is not loaded");
        }
        return Err(e);
    }
    std::fs::write(paths.dir.join(STAMP), binary_stamp(&exe))?;
    Ok(())
}

/// `launchctl bootstrap`, tried for some seconds: launchd refuses while it still takes the
/// job's previous life down.
fn bootstrap(domain: &str, plist: &str) -> anyhow::Result<()> {
    let began = std::time::Instant::now();
    loop {
        match run("launchctl", &["bootstrap", domain, plist]) {
            Err(_) if began.elapsed() < BOOTSTRAP_TRIES => {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            r => return r,
        }
    }
}

/// Restart the service's daemon, so it runs the binary installed now (`mmrc stop` against a
/// daemon of another protocol, which refuses to be told).
pub fn restart() -> anyhow::Result<()> {
    if cfg!(windows) {
        return windows::restart();
    }
    if dry_run() {
        println!("mmrc: dry run: no launchctl or systemctl");
        return Ok(());
    }
    if cfg!(target_os = "macos") {
        // Where it is loaded: the GUI session's domain, else the user's.
        let [gui, user] = domains();
        run(
            "launchctl",
            &["kickstart", "-k", &format!("{gui}/{LAUNCHD_LABEL}")],
        )
        .or_else(|_| {
            run(
                "launchctl",
                &["kickstart", "-k", &format!("{user}/{LAUNCHD_LABEL}")],
            )
        })
    } else {
        run("systemctl", &["--user", "restart", SYSTEMD_UNIT])
    }
}

/// The definition of the daemon a wrapper asks for without a service:
/// `<state dir>/launchd/<ONDEMAND_PLIST>`, its launchd plist; on Windows its task's definition
/// ([`windows::ondemand_definition`]).
pub fn ondemand_definition(paths: &config::Paths) -> PathBuf {
    if cfg!(windows) {
        return windows::ondemand_definition(paths);
    }
    paths.dir.join(ONDEMAND_DIR).join(ONDEMAND_PLIST)
}

/// The `systemd-run` arguments that start the on-demand daemon for `socket` (Linux): a
/// transient unit of its own ([`ondemand_unit`]), stopped like the service
/// ([`systemd_units`]): SIGTERM to the daemon only, what is left SIGKILLed only after
/// [`STOP_TIMEOUT_SECS`], so a stop never cuts its drain short.
pub fn ondemand_run_args(socket: &Path, exe: &Path, env: &[(String, String)]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--user".into(),
        "--unit".into(),
        ondemand_unit(socket).into(),
        "--collect".into(),
        "--property=KillMode=mixed".into(),
        format!("--property=TimeoutStopSec={STOP_TIMEOUT_SECS}").into(),
    ];
    for (k, v) in env {
        args.push(format!("--setenv={k}={v}").into());
    }
    args.push(exe.into());
    args.push("daemon".into());
    args
}

/// `mmrc uninstall`: the on-demand daemon of `paths` (one a wrapper asked launchd or
/// systemd for) stopped, and its plist removed. `Ok(true)` if its plist was there.
pub fn uninstall_ondemand(paths: &config::Paths) -> anyhow::Result<bool> {
    if cfg!(windows) {
        return windows::uninstall_ondemand(paths);
    }
    if dry_run() {
        println!("mmrc: dry run: no launchctl or systemctl");
    } else if cfg!(target_os = "macos") {
        let label = ondemand_label(&paths.socket);
        for domain in domains() {
            let _ = run("launchctl", &["bootout", &format!("{domain}/{label}")]);
        }
    } else {
        let unit = format!("{}.service", ondemand_unit(&paths.socket));
        let _ = run("systemctl", &["--user", "stop", &unit]);
    }
    let plist = ondemand_definition(paths);
    match std::fs::remove_file(&plist) {
        Ok(()) => {
            println!("mmrc: removed {}", plist.display());
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Where the entry that starts `mmrc menubar` at login lives: the launchd plist (macOS); the
/// XDG autostart entry (Linux: `$XDG_CONFIG_HOME/autostart`, default `~/.config/autostart`);
/// on Windows a value of the user's Run key, named as `HKCU\<key>\<value>`.
pub fn menubar_file() -> PathBuf {
    if cfg!(target_os = "macos") {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{MENUBAR_LABEL}.plist"))
    } else if cfg!(windows) {
        PathBuf::from(format!(r"HKCU\{RUN_KEY}\{MENUBAR_RUN_VALUE}"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".config"))
            .join("autostart")
            .join(MENUBAR_DESKTOP)
    }
}

/// The XDG autostart entry's file name (Linux).
pub const MENUBAR_DESKTOP: &str = "mmrc-menubar.desktop";

/// The user's Run key (Windows), under `HKEY_CURRENT_USER`.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// The value of the Run key that starts `mmrc menubar` at login (Windows).
pub const MENUBAR_RUN_VALUE: &str = "mmrc menubar";

/// `<state dir>/<MENUBAR_DIR>/<MENUBAR_PID>`: the running tray icon's process id (Windows,
/// Linux), so uninstall can quit it.
pub const MENUBAR_PID: &str = "tray.pid";

/// The entry that starts `mmrc menubar` at login, as it is now ([`menubar_file`]); `None`
/// if there is none. Windows test builds read `MMRC_TEST_RUN_KEY`'s file for the Run value.
fn login_entry() -> std::io::Result<Option<String>> {
    #[cfg(windows)]
    {
        #[cfg(feature = "test-hooks")]
        if let Some(f) = std::env::var_os("MMRC_TEST_RUN_KEY") {
            return read_if_there(Path::new(&f));
        }
        use crate::sys::winreg;
        Ok(winreg::get(winreg::Hive::User, RUN_KEY, MENUBAR_RUN_VALUE)?.map(|(v, _)| v))
    }
    #[cfg(not(windows))]
    {
        read_if_there(&menubar_file())
    }
}

/// The text of the file at `p`; `None` if there is none.
#[cfg(any(not(windows), feature = "test-hooks"))]
fn read_if_there(p: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read_to_string(p) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write the entry that starts `mmrc menubar` at login ([`login_entry`]).
fn write_login_entry(body: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        #[cfg(feature = "test-hooks")]
        if let Some(f) = std::env::var_os("MMRC_TEST_RUN_KEY") {
            return std::fs::write(f, body);
        }
        crate::sys::winreg::set(RUN_KEY, MENUBAR_RUN_VALUE, body, false)
    }
    #[cfg(not(windows))]
    {
        let file = menubar_file();
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&file, body)
    }
}

/// Remove the entry that starts `mmrc menubar` at login: whether there was one.
fn remove_login_entry() -> std::io::Result<bool> {
    #[cfg(windows)]
    {
        #[cfg(feature = "test-hooks")]
        if let Some(f) = std::env::var_os("MMRC_TEST_RUN_KEY") {
            return remove_if_there(Path::new(&f));
        }
        crate::sys::winreg::delete(RUN_KEY, MENUBAR_RUN_VALUE)
    }
    #[cfg(not(windows))]
    {
        remove_if_there(&menubar_file())
    }
}

/// Remove the file at `p`: whether it was there.
#[cfg(any(not(windows), feature = "test-hooks"))]
fn remove_if_there(p: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `mmrc menubar` starts at login: its entry is there ([`menubar_file`]).
pub fn menubar_login() -> bool {
    login_entry().is_ok_and(|e| e.is_some())
}

/// Whether start at login was turned off ([`MENUBAR_OFF`] in `paths`' state dir).
pub fn menubar_login_off(paths: &config::Paths) -> bool {
    paths.dir.join(MENUBAR_DIR).join(MENUBAR_OFF).exists()
}

/// The XDG autostart entry that runs `exe menubar` with the daemon's environment `env`
/// (Linux), quoted as the Desktop Entry spec has `Exec` arguments quoted.
pub fn menubar_desktop_entry(exe: &Path, env: &[(String, String)]) -> String {
    let quote = |s: &str| {
        let escaped: String = s
            .chars()
            .flat_map(|c| match c {
                '"' | '`' | '$' | '\\' => vec!['\\', c],
                '%' => vec!['%', '%'],
                c => vec![c],
            })
            .collect();
        format!("\"{}\"", escaped.replace('\\', "\\\\"))
    };
    let mut exec = String::new();
    if !env.is_empty() {
        exec.push_str("env");
        for (k, v) in env {
            exec.push(' ');
            exec.push_str(&quote(&format!("{k}={v}")));
        }
        exec.push(' ');
    }
    exec.push_str(&quote(&exe.display().to_string()));
    exec.push_str(" menubar");
    format!(
        "[Desktop Entry]\nType=Application\nName=mmrc\nComment=The mmrc farm's figures and \
         commands in the tray\nExec={exec}\nTerminal=false\nNoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n"
    )
}

/// The Run key's value that runs `exe menubar` with the environment in `env_file` (Windows).
pub fn menubar_run_value(exe: &Path, env_file: &Path) -> String {
    format!(
        "\"{}\" menubar {} \"{}\"",
        exe.display(),
        windows::ENV_FILE_ARG,
        env_file.display()
    )
}

/// The entry that starts `mmrc menubar` at login as [`set_menubar_login`] writes it for `exe`
/// now: the plist (macOS), the autostart entry (Linux), the Run value (Windows); and on Windows
/// the file of the environment it runs with ([`MENUBAR_ENV`]) and its text. Both carry mmrc's
/// paths (`MMRC_DIR`, `MMRC_CONFIG`, ...) as set now; the desktop session has the rest.
fn menubar_definition(exe: &Path) -> anyhow::Result<(String, Option<(PathBuf, String)>)> {
    let paths = config::paths();
    let env = daemon_env(&|k| std::env::var_os(k)).map_err(anyhow::Error::msg)?;
    utf8("the mmrc binary", exe).map_err(anyhow::Error::msg)?;
    if cfg!(target_os = "macos") {
        let log = paths.dir.join(MENUBAR_DIR).join(MENUBAR_LOG);
        let log = std::path::absolute(&log).unwrap_or(log);
        utf8("the state dir", &log).map_err(anyhow::Error::msg)?;
        return Ok((menubar_plist(exe, &log, &env), None));
    }
    let env: Vec<(String, String)> = env
        .into_iter()
        .filter(|(k, _)| k.starts_with("MMRC_"))
        .collect();
    if cfg!(windows) {
        let file = menubar_env_file(&paths);
        utf8("the state dir", &file).map_err(anyhow::Error::msg)?;
        let value = menubar_run_value(exe, &file);
        return Ok((value, Some((file, windows::env_text(&env)))));
    }
    Ok((menubar_desktop_entry(exe, &env), None))
}

/// `<state dir>/<MENUBAR_DIR>/<MENUBAR_ENV>` of `paths`, absolute.
fn menubar_env_file(paths: &config::Paths) -> PathBuf {
    let file = paths.dir.join(MENUBAR_DIR).join(MENUBAR_ENV);
    std::path::absolute(&file).unwrap_or(file)
}

/// Whether the entry that starts `mmrc menubar` at login is there exactly as
/// [`set_menubar_login`] would write it now, with its environment file.
pub fn menubar_up_to_date() -> bool {
    let Some((body, env)) = this_exe()
        .ok()
        .and_then(|exe| menubar_definition(&exe).ok())
    else {
        return false;
    };
    login_entry().is_ok_and(|t| t.as_deref() == Some(body.as_str()))
        && env.is_none_or(|(f, text)| std::fs::read_to_string(f).is_ok_and(|t| t == text))
}

/// Whether this process runs in a desktop session that can show the menu bar item or tray
/// icon: macOS's GUI login session; Linux's X11 or Wayland display; Windows' console or a
/// remote desktop session (not ssh).
pub fn desktop_session() -> bool {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if cfg!(target_os = "macos") {
        launchd_domain().starts_with("gui/")
    } else if cfg!(windows) {
        set("SESSIONNAME")
    } else {
        set("WAYLAND_DISPLAY") || set("DISPLAY")
    }
}

/// Whether this machine has a desktop the menu bar item or tray icon can show on: always on
/// macOS and Windows; on Linux a desktop session now, or a graphical session a display manager
/// offers ([`offers_desktop`] of `XDG_DATA_DIRS`), so setup run over ssh starts the tray at
/// the next desktop login too.
pub fn has_desktop() -> bool {
    if cfg!(any(target_os = "macos", windows)) {
        return true;
    }
    let dirs = std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty());
    desktop_session()
        || offers_desktop(
            dirs.as_deref()
                .unwrap_or("/usr/local/share:/usr/share".as_ref()),
        )
}

/// Whether any of the data dirs `dirs` (`XDG_DATA_DIRS`, `:`-separated) holds a session a
/// display manager offers: a `.desktop` file in `xsessions` or `wayland-sessions`.
pub fn offers_desktop(dirs: &std::ffi::OsStr) -> bool {
    std::env::split_paths(dirs)
        .filter(|d| d.is_absolute())
        .flat_map(|d| [d.join("xsessions"), d.join("wayland-sessions")])
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "desktop"))
}

/// Start `mmrc menubar` at login (`on`) or not. On: its entry written ([`menubar_definition`])
/// and [`MENUBAR_OFF`] removed; with `start`, the item started now in this desktop session
/// (macOS: its job loaded into the GUI session, a loaded one unloaded first; elsewhere run
/// apart from this process unless one runs). Off: the entry removed and [`MENUBAR_OFF`]
/// written; a running item keeps running.
pub fn set_menubar_login(on: bool, start: bool) -> anyhow::Result<()> {
    let paths = config::paths();
    config::create_state_dir(&paths.dir)?;
    let dir = paths.dir.join(MENUBAR_DIR);
    std::fs::create_dir_all(&dir)?;
    let file = menubar_file();
    let off = dir.join(MENUBAR_OFF);
    if !on {
        if remove_login_entry()? {
            println!("mmrc: removed {}", file.display());
        }
        let _ = std::fs::remove_file(dir.join(MENUBAR_ENV));
        std::fs::write(&off, "")?;
        println!("mmrc: the menu bar item does not start at login");
        return Ok(());
    }
    let (body, env) = menubar_definition(&this_exe()?)?;
    if let Some((f, text)) = env {
        std::fs::write(f, text)?;
    }
    write_login_entry(&body)?;
    let _ = std::fs::remove_file(&off);
    println!("mmrc: wrote {}", file.display());
    if !start {
        return Ok(());
    }
    if dry_run() {
        println!("mmrc: dry run: no launchctl, the item is not started");
        return Ok(());
    }
    if !cfg!(target_os = "macos") {
        if !desktop_session() {
            println!("mmrc: no desktop session here: the tray icon starts at the next login");
            return Ok(());
        }
        let mut c = Command::new(this_exe()?);
        c.arg("menubar")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::{
                CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
            };
            c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
            crate::spawn::std_handles_not_inherited();
        }
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        c.spawn()?;
        println!("mmrc: started the tray icon");
        return Ok(());
    }
    let domain = launchd_domain();
    if !domain.starts_with("gui/") {
        println!("mmrc: no GUI login session: the menu bar item starts at the next login");
        return Ok(());
    }
    let _ = run(
        "launchctl",
        &["bootout", &format!("{domain}/{MENUBAR_LABEL}")],
    );
    run(
        "launchctl",
        &["bootstrap", &domain, &file.display().to_string()],
    )?;
    println!("mmrc: started the menu bar item ({MENUBAR_LABEL} in {domain})");
    Ok(())
}

/// Whether a process's executable `exe` (Linux: `/proc/<pid>/exe`) is a mmrc: its file is
/// named `mmrc`, also once replaced on disk (Linux then adds ` (deleted)`).
fn runs_mmrc(exe: &Path) -> bool {
    let Some(name) = exe.file_name() else {
        return false;
    };
    let name = name.to_string_lossy();
    let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
    crate::sys::fs::program_name(std::ffi::OsStr::new(name)).is_some_and(|n| n == "mmrc")
}

/// Quit the tray icon whose process id `paths`' state dir holds ([`MENUBAR_PID`]), if that
/// process still runs mmrc (Windows, Linux).
fn quit_tray(paths: &config::Paths) {
    let file = paths.dir.join(MENUBAR_DIR).join(MENUBAR_PID);
    let Some(pid) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| t.trim().parse::<crate::sys::Pid>().ok())
    else {
        return;
    };
    #[cfg(windows)]
    let exe = crate::sys::winproc::image_path(pid);
    #[cfg(unix)]
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    if exe.is_some_and(|e| runs_mmrc(&e)) && crate::sys::alive(pid) {
        let _ = crate::sys::terminate(pid);
    }
    let _ = std::fs::remove_file(file);
}

/// `mmrc uninstall`: the menu bar item quit (macOS: its job unloaded; elsewhere the running
/// tray icon ended), its entry and [`MENUBAR_OFF`] in `paths`' state dir removed. `Ok(true)`
/// if its entry was there.
pub fn uninstall_menubar(paths: &config::Paths) -> anyhow::Result<bool> {
    if dry_run() {
        println!("mmrc: dry run: no launchctl, the item is not quit");
    } else if cfg!(target_os = "macos") {
        for domain in domains() {
            let _ = run(
                "launchctl",
                &["bootout", &format!("{domain}/{MENUBAR_LABEL}")],
            );
        }
    } else {
        quit_tray(paths);
    }
    let _ = std::fs::remove_file(paths.dir.join(MENUBAR_DIR).join(MENUBAR_OFF));
    let _ = std::fs::remove_file(paths.dir.join(MENUBAR_DIR).join(MENUBAR_ENV));
    let removed = remove_login_entry()?;
    if removed {
        println!("mmrc: removed {}", menubar_file().display());
    }
    Ok(removed)
}

fn uninstall() -> anyhow::Result<()> {
    if cfg!(windows) {
        let _ = std::fs::remove_file(config::paths().dir.join(STAMP));
        let _ = std::fs::remove_file(config::paths().dir.join(DRY_LOADED));
        return windows::uninstall();
    }
    let file = service_file();
    let _ = std::fs::remove_file(config::paths().dir.join(STAMP));
    let _ = std::fs::remove_file(config::paths().dir.join(DRY_LOADED));
    if dry_run() {
        println!("mmrc: dry run: no launchctl or systemctl");
    } else if cfg!(target_os = "macos") {
        for domain in domains() {
            if run(
                "launchctl",
                &["bootout", &format!("{domain}/{LAUNCHD_LABEL}")],
            )
            .is_ok()
            {
                println!("mmrc: unloaded {LAUNCHD_LABEL} from {domain}");
            }
        }
    } else if run(
        "systemctl",
        &["--user", "disable", "--now", SYSTEMD_SOCKET, SYSTEMD_UNIT],
    )
    .is_ok()
    {
        println!("mmrc: disabled and stopped {SYSTEMD_SOCKET} and {SYSTEMD_UNIT}");
    }
    if !cfg!(target_os = "macos") {
        let _ = std::fs::remove_file(file.with_file_name(SYSTEMD_SOCKET));
    }
    match std::fs::remove_file(&file) {
        Ok(()) => println!("mmrc: removed {}", file.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!("mmrc: no service installed ({} absent)", file.display());
        }
        Err(e) => return Err(e.into()),
    }
    if !cfg!(target_os = "macos") && !dry_run() {
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A binary replaced while it runs is named by its path, where the new one is.
    #[test]
    fn replaced_binary_found_by_its_path() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("mmrc");
        let gone = d.path().join("mmrc (deleted)");
        assert_eq!(undeleted(gone.clone()), gone, "nothing took its place");
        std::fs::write(&exe, "").unwrap();
        assert_eq!(undeleted(gone.clone()), exe);
        assert_eq!(undeleted(exe.clone()), exe);
        // A file really named so.
        std::fs::write(&gone, "").unwrap();
        assert_eq!(undeleted(gone.clone()), gone);
    }

    fn env_of(pairs: Vec<(&'static str, &'static str)>) -> impl Fn(&str) -> Option<OsString> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn lingering_is_read_from_loginctl() {
        assert_eq!(lingers("Linger=yes\n"), Some(true));
        assert_eq!(lingers("Linger=no\n"), Some(false));
        assert_eq!(lingers(""), None, "no such user known to logind");
    }

    /// Each way to have no systemd user services names its own way out; `systemctl` is not
    /// asked where there is no systemd.
    #[cfg(unix)]
    #[test]
    fn a_missing_systemd_says_what_to_do() {
        let unasked = || -> Result<(), String> { panic!("asked") };
        let wsl = systemd_missing(false, true, &unasked).unwrap();
        assert!(wsl.contains("/etc/wsl.conf") && wsl.contains("systemd=true"));
        let container = systemd_missing(false, false, &unasked).unwrap();
        assert!(!container.contains("wsl"), "{container}");
        let no_bus = || Err("Failed to connect to bus".to_string());
        let su = systemd_missing(true, false, &no_bus).unwrap();
        assert!(su.contains("Failed to connect to bus") && su.contains("machinectl shell"));
        assert_eq!(systemd_missing(true, true, &|| Ok(())), None);
    }

    #[cfg(unix)]
    #[test]
    fn launchd_plist_has_socket_listener() {
        let env = vec![("MMRC_DIR".to_string(), "/Users/a b/&cache".to_string())];
        let p = launchd_plist(
            Path::new("/opt/bin/mmrc"),
            Path::new("/x/daemon.log"),
            Path::new("/x/state/daemon.sock"),
            &env,
        );
        assert!(p.contains("<string>dev.mmrc.daemon</string>"));
        assert!(p.contains("<string>/opt/bin/mmrc</string>\n        <string>daemon</string>"));
        assert!(
            p.contains(
                "<key>Sockets</key>\n    <dict>\n        <key>Listeners</key>\n        <dict>\n"
            ),
            "{p}"
        );
        assert!(
            p.contains(
                "<key>SockPathName</key>\n            <string>/x/state/daemon.sock</string>"
            ),
            "{p}"
        );
        assert!(p.contains("<key>SockPathMode</key>\n            <integer>384</integer>"));
        assert!(p.contains("<key>SockType</key>\n            <string>stream</string>"));
        assert!(p.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(p.contains("<key>KeepAlive</key>\n    <true/>"), "{p}");
        assert!(p.contains("<key>MMRC_DIR</key>\n        <string>/Users/a b/&amp;cache</string>"));
        assert!(p.contains("<key>StandardErrorPath</key>\n    <string>/x/daemon.log</string>"));
        // Compiles someone waits on: an app's limits (none); Standard and Adaptive run its
        // rustc at a lowered priority.
        assert!(p.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        // Launchd's default soft limit of 256 fds is far too low.
        let n = crate::daemon::server::nofile_target(u64::MAX);
        for k in ["SoftResourceLimits", "HardResourceLimits"] {
            assert!(
                p.contains(&format!(
                    "<key>{k}</key>\n    <dict>\n        <key>NumberOfFiles</key>\n        <integer>{n}</integer>\n    </dict>"
                )),
                "{p}"
            );
        }
        if cfg!(target_os = "macos") {
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("t.plist");
            std::fs::write(&f, &p).unwrap();
            let o = Command::new("plutil")
                .arg("-lint")
                .arg(&f)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
    }

    /// A stopping daemon drains for up to `DRAIN_MAX` (120 s): neither service manager may
    /// SIGKILL it before (launchd's default exit timeout is 20 s).
    #[cfg(unix)]
    #[test]
    fn service_stop_timeout_covers_drain() {
        let p = launchd_plist(
            Path::new("/opt/bin/mmrc"),
            Path::new("/x/daemon.log"),
            Path::new("/x/daemon.sock"),
            &[],
        );
        assert!(
            p.contains("<key>ExitTimeOut</key>\n    <integer>130</integer>"),
            "{p}"
        );
        let (_, svc) = systemd_units(Path::new("/x/mmrc"), Path::new("/x/d.sock"), &[]);
        assert!(svc.contains("\nTimeoutStopSec=130\n"), "{svc}");
        // The stop's SIGTERM goes to the daemon only (as launchd's does): its remote
        // jobs and peer forwards live through the drain; the rest is SIGKILLed only at the
        // timeout.
        assert!(
            svc.contains("\nKillMode=mixed\nOOMPolicy=continue\n"),
            "{svc}"
        );
    }

    /// The on-demand job is the service's definition under its own label, not kept alive, and
    /// reads back through `parse_plist`.
    #[cfg(unix)]
    #[test]
    fn ondemand_plist_reads_back() {
        let env = vec![("MMRC_DIR".to_string(), "/a b/&c".to_string())];
        let p = ondemand_plist(
            Path::new("/opt/bin/mm rc"),
            Path::new("/x/daemon.log"),
            Path::new("/x/daemon.sock"),
            &env,
        );
        assert!(p.contains("<key>KeepAlive</key>\n    <false/>"), "{p}");
        assert!(p.contains("<key>RunAtLoad</key>\n    <true/>"), "{p}");
        assert!(p.contains("<key>Sockets</key>"), "{p}");
        let job = parse_plist(&p);
        assert_eq!(job.label, ondemand_label(Path::new("/x/daemon.sock")));
        assert_eq!(job.program, ["/opt/bin/mm rc", "daemon"]);
        assert_eq!(job.env, env);
        assert_eq!(job.log, Some(PathBuf::from("/x/daemon.log")));
        if cfg!(target_os = "macos") {
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("t.plist");
            std::fs::write(&f, &p).unwrap();
            let o = Command::new("plutil")
                .arg("-lint")
                .arg(&f)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
    }

    #[cfg(unix)]
    #[test]
    fn systemd_socket_and_service() {
        let env = vec![("MMRC_DIR".to_string(), "/home/u/100% \"x\"".to_string())];
        let (sock, svc) = systemd_units(
            Path::new("/home/u/.cargo/bin/mm rc"),
            Path::new("/home/u/.cache/mmrc/daemon.sock"),
            &env,
        );
        assert!(
            sock.contains("\nListenStream=/home/u/.cache/mmrc/daemon.sock\n"),
            "{sock}"
        );
        assert!(sock.contains("\nSocketMode=0600\n"), "{sock}");
        assert!(sock.contains("\nBacklog=1024\n"), "{sock}");
        assert!(sock.contains("\nWantedBy=sockets.target\n"), "{sock}");
        assert!(
            svc.contains("\nExecStart=\"/home/u/.cargo/bin/mm rc\" daemon\n"),
            "{svc}"
        );
        assert!(
            svc.contains("\nEnvironment=\"MMRC_DIR=/home/u/100%% \\\"x\\\"\"\n"),
            "{svc}"
        );
        assert!(svc.contains("\nRestart=always\n"), "{svc}");
        assert!(svc.contains("\nLimitNOFILE=65536\n"), "{svc}");
        assert!(svc.contains("\nWantedBy=default.target\n"), "{svc}");
    }

    /// The program of a definition this module wrote reads back, quoting and all.
    #[cfg(unix)]
    #[test]
    fn definition_program_reads_back() {
        let exe = Path::new("/home/al ice/50%\"x\"&<y>/mmrc");
        let env = vec![("HOME".to_string(), "/home/al ice".to_string())];
        let plist = launchd_plist(exe, Path::new("/l/d.log"), Path::new("/s/d.sock"), &env);
        assert_eq!(definition_program(&plist).as_deref(), Some(exe));
        let (_, unit) = systemd_units(exe, Path::new("/s/d.sock"), &env);
        assert_eq!(definition_program(&unit).as_deref(), Some(exe));
        assert_eq!(definition_program("nothing here"), None);
    }

    /// A relative `MMRC_CONFIG` (or socket, or state dir) is named at install: the
    /// service has it resolved from the install's dir, everything else from its own.
    #[cfg(unix)]
    #[test]
    fn relative_mmrc_paths_warned() {
        let w = relative_env_warnings(&env_of(vec![
            ("MMRC_CONFIG", "rel/c.toml"),
            ("MMRC_SOCKET", "/abs/d.sock"),
            ("MMRC_DIR", ""),
        ]));
        assert_eq!(w.len(), 1, "{w:?}");
        let cwd = std::env::current_dir().unwrap();
        assert!(
            w[0].starts_with("MMRC_CONFIG is a relative path (rel/c.toml)"),
            "{w:?}"
        );
        assert!(
            w[0].contains(&cwd.join("rel/c.toml").display().to_string()),
            "{w:?}"
        );
    }

    /// A value that is not UTF-8 is an error naming the variable, never a lossy copy that
    /// would send the daemon to another dir.
    #[cfg(unix)]
    #[test]
    fn daemon_env_refuses_non_utf8() {
        use crate::sys::fs::OsStringExt;
        let bad = OsString::from_vec(b"/home/al\xffice".to_vec());
        for k in ["HOME", "MMRC_DIR", "RUSTUP_HOME"] {
            let getenv = |n: &str| (n == k).then(|| bad.clone());
            let e = daemon_env_with(&getenv, &[]).unwrap_err();
            assert!(e.starts_with(&format!("{k} is not valid UTF-8")), "{e}");
        }
    }

    /// Custom toolchain homes reach the daemon; the default ones are left out.
    #[cfg(unix)]
    #[test]
    fn daemon_env_carries_custom_toolchain_homes() {
        let keys = |vars: Vec<(&'static str, &'static str)>| -> Vec<(String, String)> {
            daemon_env_with(&env_of(vars), &[])
                .unwrap()
                .into_iter()
                .filter(|(k, _)| k == "RUSTUP_HOME" || k == "HOMEBREW_PREFIX" || k == "CARGO_HOME")
                .collect()
        };
        // CARGO_HOME too: the daemon reads cargo's config there for wrapper drift.
        assert_eq!(keys(vec![("HOME", "/h"), ("CARGO_HOME", "/h/.cargo")]), []);
        assert_eq!(
            keys(vec![("HOME", "/h"), ("CARGO_HOME", "/c")]),
            [("CARGO_HOME".to_string(), "/c".to_string())]
        );
        assert_eq!(
            keys(vec![
                ("HOME", "/h"),
                ("RUSTUP_HOME", "/h/.rustup"),
                ("HOMEBREW_PREFIX", "/opt/homebrew"),
            ]),
            []
        );
        assert_eq!(keys(vec![("HOMEBREW_PREFIX", "/usr/local")]), []);
        assert_eq!(
            keys(vec![
                ("HOME", "/h"),
                ("RUSTUP_HOME", "/tc/rustup"),
                ("HOMEBREW_PREFIX", "/home/linuxbrew/.linuxbrew"),
            ]),
            [
                ("RUSTUP_HOME".to_string(), "/tc/rustup".to_string()),
                (
                    "HOMEBREW_PREFIX".to_string(),
                    "/home/linuxbrew/.linuxbrew".to_string()
                ),
            ]
        );
    }

    /// Whoever starts the daemon, it gets this allowlist and nothing else from the
    /// starter's environment, with a fixed `PATH`.
    #[cfg(unix)]
    #[test]
    fn daemon_env_is_an_allowlist() {
        let getenv = env_of(vec![
            ("FOO_TOKEN", "secret"),
            ("DEVELOPER_DIR", "/Applications/Xcode.app"),
            ("SSH_AUTH_SOCK", "/tmp/agent.sock"),
            ("PATH", "/opt/homebrew/bin:/usr/bin"),
            ("MMRC_DIR", "/rf"),
            ("MMRC_TEST_X", "1"),
        ]);
        let want = |hooks: bool| {
            let mut v = vec![
                (
                    "PATH".to_string(),
                    "/usr/bin:/bin:/usr/sbin:/sbin".to_string(),
                ),
                ("MMRC_DIR".to_string(), "/rf".to_string()),
                (
                    "MMRC_CONFIG".to_string(),
                    config::config_path(&getenv).display().to_string(),
                ),
            ];
            if hooks {
                v.push(("MMRC_TEST_X".to_string(), "1".to_string()));
            }
            v
        };
        assert_eq!(daemon_env_with(&getenv, &[]), Ok(want(false)));
        // Under `test-hooks`, the process's `MMRC_TEST_*` names pass through.
        assert_eq!(
            daemon_env_with(&getenv, &["MMRC_TEST_X".to_string()]).unwrap(),
            want(true)
        );
        let mine = daemon_env(&getenv).unwrap();
        assert!(
            mine.iter()
                .all(|(k, _)| k != "FOO_TOKEN" && k != "DEVELOPER_DIR" && k != "SSH_AUTH_SOCK")
        );

        // The rest of the allowlist, when set.
        let env = daemon_env_with(
            &env_of(vec![
                ("HOME", "/h"),
                // The service manager's to give, never the caller's.
                ("USER", "u"),
                ("LOGNAME", "u"),
                ("TMPDIR", "/t"),
                ("MMRC_DIR", "/rf"),
                ("MMRC_SOCKET", "/s/d.sock"),
                ("MMRC_CONFIG", "/x/c.toml"),
                ("MMRC_LOG", "debug"),
            ]),
            &[],
        )
        .unwrap();
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "PATH",
                "HOME",
                "MMRC_DIR",
                "MMRC_SOCKET",
                "MMRC_CONFIG",
                "MMRC_LOG"
            ]
        );
    }

    /// The service daemon reads the same config file as `mmrc config` and doctor, and
    /// serves the state dir the shell resolves.
    #[cfg(unix)]
    #[test]
    fn daemon_env_paths_are_absolute() {
        let get = |env: &[(String, String)], k: &str| {
            env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let cwd = std::env::current_dir().unwrap();
        let env = daemon_env_with(
            &env_of(vec![
                ("HOME", "/h"),
                ("MMRC_CONFIG", "rel/c.toml"),
                ("MMRC_SOCKET", "rel/d.sock"),
            ]),
            &[],
        )
        .unwrap();
        let rel = |p: &str| Some(cwd.join(p).display().to_string());
        assert_eq!(get(&env, "MMRC_CONFIG"), rel("rel/c.toml"));
        assert_eq!(get(&env, "MMRC_SOCKET"), rel("rel/d.sock"));
        // Unset: the resolved state dir all the same (the daemon's environment may lack
        // `XDG_CACHE_HOME`).
        let dir = get(&env, "MMRC_DIR").unwrap();
        assert!(dir.starts_with('/') && dir.ends_with("mmrc"), "{dir}");
        // Unset or empty: the socket is not passed (the daemon puts it in the state dir it is
        // given); the config file is, resolved as the shell does.
        for pairs in [
            vec![("HOME", "/h")],
            vec![("HOME", "/h"), ("MMRC_CONFIG", ""), ("MMRC_SOCKET", "")],
        ] {
            let want = config::config_path(&env_of(pairs.clone()));
            let env = daemon_env_with(&env_of(pairs), &[]).unwrap();
            assert_eq!(
                get(&env, "MMRC_CONFIG"),
                Some(want.display().to_string()),
                "{env:?}"
            );
            assert!(get(&env, "MMRC_SOCKET").is_none(), "{env:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn stop_autostarted_without_a_daemon() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().to_path_buf(),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        let settle = std::time::Duration::from_millis(300);
        assert!(!stop_autostarted(&paths, settle).unwrap());
        // A stale socket file is removed for the service's socket.
        drop(crate::sys::net::UnixListener::bind(&paths.socket).unwrap());
        // On macOS a concurrent test's child can hold the dropped listener until it execs.
        assert!(crate::cli::wait_until_gone(&paths.socket));
        assert!(!stop_autostarted(&paths, settle).unwrap());
        assert!(!paths.socket.exists());
    }

    /// A daemon (it holds `daemon.lock`) that closes the connection instead of answering its
    /// `Shutdown` (an older build exits first) is stopping, not a failure: once its lock is
    /// free it is stopped. A close with no lock held is asked again: a socket that then goes
    /// (launchd's, being torn down after a bootout) leaves nothing to stop; one that keeps
    /// hanging up is not a daemon.
    #[cfg(unix)]
    #[test]
    fn stop_autostarted_takes_a_closing_daemon_as_stopping() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().to_path_buf(),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        let settle = std::time::Duration::from_secs(5);
        let closing = |lock: Option<std::fs::File>| {
            let l = crate::sys::net::UnixListener::bind(&paths.socket).unwrap();
            std::thread::spawn(move || {
                let (mut c, _) = l.accept().unwrap();
                let mut buf = [0u8; 64];
                let _ = std::io::Read::read(&mut c, &mut buf);
                drop(c);
                // The daemon lets go of its lock as it exits.
                std::thread::sleep(std::time::Duration::from_millis(100));
                drop(lock);
            })
        };
        // No lock, one hang-up, then the socket is gone (removed as launchd's is torn down:
        // a dropped listener can live on in a concurrent test's child): nothing left to stop.
        let l = crate::sys::net::UnixListener::bind(&paths.socket).unwrap();
        let sock = paths.socket.clone();
        let t = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = [0u8; 64];
            let _ = std::io::Read::read(&mut c, &mut buf);
            std::fs::remove_file(&sock).unwrap();
            drop(c);
        });
        assert!(!stop_autostarted(&paths, settle).unwrap());
        t.join().unwrap();
        // No lock, and it keeps hanging up: not a daemon.
        let l = crate::sys::net::UnixListener::bind(&paths.socket).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s2 = stop.clone();
        let t = std::thread::spawn(move || {
            l.set_nonblocking(true).unwrap();
            while !s2.load(std::sync::atomic::Ordering::Relaxed) {
                if let Ok((c, _)) = l.accept() {
                    drop(c);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let started = std::time::Instant::now();
        assert!(stop_autostarted(&paths, settle).is_err());
        assert!(started.elapsed() >= CLOSING_PATIENCE);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().unwrap();
        std::fs::remove_file(&paths.socket).unwrap();
        // A daemon's lock, held until it exits.
        let lock =
            std::fs::File::create(d.path().join(crate::daemon::server::DAEMON_LOCK)).unwrap();
        // SAFETY: flock on a descriptor we own; dropping it releases the lock.
        assert_eq!(crate::sys::flock_rc(&lock, crate::sys::LOCK_EX), 0);
        let t = closing(Some(lock));
        assert!(stop_autostarted(&paths, settle).unwrap());
        t.join().unwrap();
    }

    /// A daemon draining after launchd's bootout holds its lock and its socket but accepts
    /// nothing: it is taken as stopping, and waited for until its lock is let go.
    #[cfg(unix)]
    #[test]
    fn stop_autostarted_waits_for_a_draining_daemon() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().to_path_buf(),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        let lock =
            std::fs::File::create(d.path().join(crate::daemon::server::DAEMON_LOCK)).unwrap();
        // SAFETY: flock on a descriptor we own; dropping it releases the lock.
        assert_eq!(crate::sys::flock_rc(&lock, crate::sys::LOCK_EX), 0);
        let l = crate::sys::net::UnixListener::bind(&paths.socket).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(SHUTDOWN_ANSWER + std::time::Duration::from_secs(1));
            drop(lock);
            drop(l);
        });
        assert!(stop_autostarted(&paths, std::time::Duration::from_secs(30)).unwrap());
        t.join().unwrap();
    }

    /// The socket a written definition listens on reads back, escapes and all.
    #[cfg(unix)]
    #[test]
    fn definition_socket_reads_back() {
        let sock = Path::new("/home/u/a b/100% &x/daemon.sock");
        let plist = launchd_plist(Path::new("/x/mmrc"), Path::new("/x/log"), sock, &[]);
        assert_eq!(plist_socket(&plist).as_deref(), Some(sock));
        let (unit, _) = systemd_units(Path::new("/x/mmrc"), sock, &[]);
        assert_eq!(unit_socket(&unit).as_deref(), Some(sock));
        assert_eq!(plist_socket(""), None);
        assert_eq!(unit_socket(""), None);
    }

    /// Without a GUI login session the jobs go to launchd's
    /// `user/<uid>` domain, with a warning that they run only while a session exists.
    #[cfg(unix)]
    #[test]
    fn launchd_domain_falls_back_to_the_user_domain() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let fake = |code: i32| {
            let p = td.path().join(format!("launchctl-{code}"));
            std::fs::write(&p, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let [gui, user] = domains();
        assert!(gui.starts_with("gui/") && user.starts_with("user/"));
        assert_eq!(launchd_domain_with(&fake(0)), gui);
        assert_eq!(launchd_domain_with(&fake(112)), user);
        assert_eq!(launchd_domain_with(&td.path().join("missing")), user);
        assert_eq!(session_note(&gui), None);
        let note = session_note(&user).unwrap();
        assert!(
            note.contains("only while this user has a session"),
            "{note}"
        );
        assert!(note.contains(&user), "{note}");
    }

    /// A socket reached through a symlinked dir (`/tmp` vs `/private/tmp`
    /// on macOS, a dotfiles link) is the socket the definition names; another file is not.
    #[cfg(unix)]
    #[test]
    fn same_socket_through_a_symlinked_dir() {
        let td = tempfile::tempdir().unwrap();
        let real = td.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = td.path().join("link");
        crate::sys::fs::symlink(&real, &link).unwrap();
        assert!(same_socket(&real.join("d.sock"), &link.join("d.sock")));
        assert!(same_socket(&link.join("d.sock"), &link.join("d.sock")));
        assert!(!same_socket(&real.join("d.sock"), &link.join("e.sock")));
        // Neither there yet (the service's socket before it is loaded): by spelling.
        assert!(same_socket(
            Path::new("/nonexistent/d.sock"),
            Path::new("/nonexistent/d.sock")
        ));
        assert!(!same_socket(
            Path::new("/nonexistent/d.sock"),
            Path::new("/other/d.sock")
        ));
    }

    /// A tray is known as mmrc by its executable's name, also after an upgrade replaced it.
    #[cfg(unix)]
    #[test]
    fn tray_executable_named_mmrc() {
        assert!(runs_mmrc(Path::new("/home/u/.cargo/bin/mmrc")));
        assert!(runs_mmrc(Path::new("/home/u/.cargo/bin/mmrc (deleted)")));
        assert!(!runs_mmrc(Path::new("/usr/bin/bash")));
        assert!(!runs_mmrc(Path::new("/usr/bin/bash (deleted)")));
        assert!(!runs_mmrc(Path::new("/")));
        if cfg!(windows) {
            assert!(runs_mmrc(Path::new(r"C:\u\.cargo\bin\mmrc.exe")));
        }
    }

    /// Uninstall looks for the on-demand daemon's definition where this OS's wrapper writes
    /// it: the launchd plist, or on Windows the task's definition.
    #[cfg(unix)]
    #[test]
    fn ondemand_definition_is_where_the_wrapper_writes_it() {
        let paths = config::Paths {
            dir: PathBuf::from("/s/state"),
            socket: PathBuf::from("/s/state/daemon.sock"),
            config_file: PathBuf::from("/s/c.toml"),
        };
        let def = ondemand_definition(&paths);
        assert_eq!(def.parent(), Some(paths.dir.join(ONDEMAND_DIR).as_path()));
        if cfg!(windows) {
            assert_eq!(def, windows::ondemand_definition(&paths));
            assert_eq!(def.file_name().unwrap(), "daemon.xml");
        } else {
            assert_eq!(def.file_name().unwrap(), ONDEMAND_PLIST);
        }
    }

    /// Each socket has its own on-demand job and unit; both read as on-demand, the
    /// service's label does not.
    #[cfg(unix)]
    #[test]
    fn ondemand_names_per_socket() {
        let (a, b) = (Path::new("/s/a/daemon.sock"), Path::new("/s/b/daemon.sock"));
        assert_ne!(ondemand_label(a), ondemand_label(b));
        assert_ne!(ondemand_unit(a), ondemand_unit(b));
        assert_eq!(ondemand_label(a), ondemand_label(a));
        assert!(ondemand_label(a).starts_with("dev.mmrc.ondemand."));
        assert!(ondemand_unit(a).starts_with("mmrc-ondemand-"));
        assert!(is_ondemand_label(&ondemand_label(a)));
        assert!(!is_ondemand_label(ONDEMAND_LABEL));
        assert!(!is_ondemand_label(LAUNCHD_LABEL));
        assert!(!is_ondemand_label("dev.mmrc.ondemandx"));
    }

    /// The on-demand unit is stopped like the service: SIGTERM to the daemon only, and
    /// not SIGKILLed before its drain is over.
    #[cfg(unix)]
    #[test]
    fn ondemand_unit_stops_like_the_service() {
        let sock = Path::new("/s/daemon.sock");
        let env = vec![("MMRC_DIR".to_string(), "/s".to_string())];
        let args: Vec<String> = ondemand_run_args(sock, Path::new("/x/mmrc"), &env)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let unit = ondemand_unit(sock);
        assert_eq!(args[..4], ["--user", "--unit", unit.as_str(), "--collect"]);
        assert!(
            args.contains(&"--property=KillMode=mixed".to_string()),
            "{args:?}"
        );
        assert!(
            args.contains(&format!("--property=TimeoutStopSec={STOP_TIMEOUT_SECS}")),
            "{args:?}"
        );
        assert!(
            args.contains(&"--setenv=MMRC_DIR=/s".to_string()),
            "{args:?}"
        );
        assert_eq!(args[args.len() - 2..], ["/x/mmrc", "daemon"]);
    }

    /// A symlink to this binary that a package manager keeps stable (its `bin` link into
    /// a versioned dir) is kept; a path to another file, a relative or `..` path is not.
    #[cfg(unix)]
    #[test]
    fn stable_path_keeps_a_symlink_to_the_binary() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let real = root.join("Cellar/mmrc/1.0/bin/mmrc");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "").unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let link = root.join("bin/mmrc");
        crate::sys::fs::symlink("../Cellar/mmrc/1.0/bin/mmrc", &link).unwrap();
        let other = root.join("other");
        std::fs::write(&other, "").unwrap();
        assert_eq!(stable_path(&real, [real.clone(), link.clone()]), link);
        assert_eq!(stable_path(&real, [other.clone(), link.clone()]), link);
        let dotted = root.join("bin/../bin/mmrc");
        assert_eq!(stable_path(&real, [dotted, other]), real);
        assert_eq!(stable_path(&real, [PathBuf::from("bin/mmrc")]), real);
        assert_eq!(stable_path(&real, []), real);
        // A link that runs this binary as another tool (`cli::by_name`: the rustdoc
        // shim) is never the daemon's program, which would then run as that tool.
        let rustdoc = root.join("bin/mmrc-rustdoc");
        crate::sys::fs::symlink(&real, &rustdoc).unwrap();
        assert_eq!(stable_path(&real, [rustdoc.clone()]), real);
        assert_eq!(stable_path(&real, [rustdoc, link.clone()]), link);
    }

    /// With `XDG_CONFIG_HOME` set in the shell (a dotfiles layout), the
    /// daemon still reads the config file setup, `mmrc config` and doctor use, which is
    /// under it on Linux: the daemon's environment has no `XDG_CONFIG_HOME` to find it by.
    #[cfg(unix)]
    #[test]
    fn daemon_env_names_the_config_file_the_shell_resolves() {
        let vars = vec![("HOME", "/h"), ("XDG_CONFIG_HOME", "/x/cfg")];
        let env = daemon_env_with(&env_of(vars.clone()), &[]).unwrap();
        let want = config::config_path(&env_of(vars)).display().to_string();
        let got = env.iter().find(|(k, _)| k == "MMRC_CONFIG");
        assert_eq!(got.map(|(_, v)| v.as_str()), Some(want.as_str()), "{env:?}");
        assert!(env.iter().all(|(k, _)| k != "XDG_CONFIG_HOME"), "{env:?}");
    }

    /// The units go where the systemd user manager looks, which a
    /// `XDG_CONFIG_HOME` set only in a shell's rc file does not move.
    #[cfg(unix)]
    #[test]
    fn systemd_units_live_where_the_user_manager_looks() {
        let dir = systemd_unit_dir(&env_of(vec![("HOME", "/h"), ("XDG_CONFIG_HOME", "/x/cfg")]));
        assert_eq!(dir, Path::new("/h/.config/systemd/user"));
        let dir = systemd_unit_dir(&env_of(vec![("HOME", "/h")]));
        assert_eq!(dir, Path::new("/h/.config/systemd/user"));
    }

    /// Linux's autostart entry runs `mmrc menubar` with mmrc's paths, quoted as the Desktop
    /// Entry spec quotes `Exec` arguments; Windows' Run value runs it by its quoted path.
    #[cfg(unix)]
    #[test]
    fn tray_login_entries() {
        let env = vec![(
            "MMRC_DIR".to_string(),
            "/h/my \"cache\" $x 100%".to_string(),
        )];
        let e = menubar_desktop_entry(Path::new("/opt/bin/mmrc"), &env);
        assert!(e.starts_with("[Desktop Entry]\nType=Application\n"), "{e}");
        assert!(
            e.contains(
                "\nExec=env \"MMRC_DIR=/h/my \\\\\"cache\\\\\" \\\\$x 100%%\" \"/opt/bin/mmrc\" \
                 menubar\n"
            ),
            "{e}"
        );
        let e = menubar_desktop_entry(Path::new("/opt/bin/mmrc"), &[]);
        assert!(e.contains("\nExec=\"/opt/bin/mmrc\" menubar\n"), "{e}");
        let exe = Path::new(r"C:\Users\a b\.cargo\bin\mmrc.exe");
        let env_file = Path::new(r"C:\Users\a b\mmrc state\menubar\login.env");
        let value = menubar_run_value(exe, env_file);
        assert_eq!(
            value,
            r#""C:\Users\a b\.cargo\bin\mmrc.exe" menubar --env-file "C:\Users\a b\mmrc state\menubar\login.env""#
        );
        assert_eq!(
            windows::split_args(&value),
            [
                exe.to_str().unwrap(),
                "menubar",
                "--env-file",
                env_file.to_str().unwrap()
            ]
        );
    }

    /// A machine offers a desktop when a data dir holds an X11 or Wayland session's
    /// `.desktop` file; other files, other dirs and relative dirs are not one.
    #[cfg(unix)]
    #[test]
    fn a_display_managers_session_is_a_desktop() {
        let d = tempfile::tempdir().unwrap();
        let (none, x, wl) = (
            d.path().join("none"),
            d.path().join("x"),
            d.path().join("wl"),
        );
        std::fs::create_dir_all(none.join("xsessions")).unwrap();
        std::fs::write(none.join("xsessions/README"), "").unwrap();
        std::fs::create_dir_all(none.join("applications")).unwrap();
        std::fs::write(none.join("applications/a.desktop"), "").unwrap();
        std::fs::create_dir_all(x.join("xsessions")).unwrap();
        std::fs::write(x.join("xsessions/xfce.desktop"), "").unwrap();
        std::fs::create_dir_all(wl.join("wayland-sessions")).unwrap();
        std::fs::write(wl.join("wayland-sessions/plasma.desktop"), "").unwrap();
        let dirs = |ds: &[&Path]| std::env::join_paths(ds).unwrap();
        assert!(!offers_desktop(&dirs(&[&none, &d.path().join("gone")])));
        assert!(offers_desktop(&dirs(&[&none, &x])));
        assert!(offers_desktop(&dirs(&[&wl])));
        assert!(!offers_desktop(std::ffi::OsStr::new("")));
        // A relative dir is not one, wherever this runs.
        let rel = wl.strip_prefix(d.path()).unwrap();
        assert!(!offers_desktop(&dirs(&[rel])));
    }

    /// The menu bar item's plist runs `mmrc menubar` with the daemon's environment, at login
    /// in a GUI session, again after a crash but not after Quit; it reads back and lints.
    #[cfg(unix)]
    #[test]
    fn menubar_plist_runs_the_menubar_at_login() {
        let env = vec![("MMRC_DIR".to_string(), "/Users/a b/&cache".to_string())];
        let p = menubar_plist(
            Path::new("/opt/bin/mmrc"),
            Path::new("/x/menubar/menubar.log"),
            &env,
        );
        let job = parse_plist(&p);
        assert_eq!(job.label, MENUBAR_LABEL);
        assert_eq!(job.program, ["/opt/bin/mmrc", "menubar"]);
        assert_eq!(job.env, env);
        assert_eq!(
            job.log.as_deref(),
            Some(Path::new("/x/menubar/menubar.log"))
        );
        assert!(p.contains("<key>RunAtLoad</key>\n    <true/>"), "{p}");
        assert!(
            p.contains("<key>LimitLoadToSessionType</key>\n    <string>Aqua</string>"),
            "{p}"
        );
        assert!(
            p.contains(
                "<key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        \
                 <false/>\n    </dict>"
            ),
            "{p}"
        );
        assert!(!p.contains("Sockets"), "{p}");
        assert_eq!(definition_program(&p).unwrap(), Path::new("/opt/bin/mmrc"));
        if cfg!(target_os = "macos") {
            assert!(menubar_file().ends_with("Library/LaunchAgents/dev.mmrc.menubar.plist"));
        }
        if cfg!(target_os = "macos") {
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("t.plist");
            std::fs::write(&f, &p).unwrap();
            let o = Command::new("plutil")
                .arg("-lint")
                .arg(&f)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
        }
    }

    #[cfg(unix)]
    #[test]
    fn service_file_location() {
        let f = service_file();
        if cfg!(target_os = "macos") {
            assert!(f.ends_with("Library/LaunchAgents/dev.mmrc.daemon.plist"));
        } else {
            assert!(f.ends_with("systemd/user/mmrc.service"));
        }
    }
}
