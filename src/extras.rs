//! The tools mmrc works better with and does not bring: what links for other platforms, what runs
//! their programs, a test runner that commands ask for. `mmrc install` adds those that are
//! missing. With `auto_install = true` mmrc adds them itself: one a command needs before it runs,
//! the rest in the background. What needs root is only ever run by `mmrc install` and `mmrc
//! setup`, for a user who agreed.

#[cfg(not(feature = "test-hooks"))]
use crate::cross;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// `<state dir>/<TOOLS_DIR>`: the zig mmrc installed, and what it notes of its installs.
pub const TOOLS_DIR: &str = "tools";

/// The longest one step may take.
const STEP_MAX: Duration = Duration::from_secs(55 * 60);

/// An install that failed is not tried again by itself for this long.
const FAILED_FOR: Duration = Duration::from_secs(24 * 3600);

/// How often the daemon looks for something missing.
const LOOK_EVERY: Duration = Duration::from_secs(24 * 3600);

/// What `cargo install` is run without: they are the build's that asked.
const NOT_ITS: [&str; 7] = [
    "RUSTC",
    "RUSTDOC",
    "RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "CARGO_ENCODED",
    "CARGO_BUILD_",
    "CARGO_TARGET_",
];

/// A tool that is missing here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Extra {
    pub name: &'static str,
    /// What it is for.
    pub what: &'static str,
    pub steps: Vec<Step>,
}

/// One step of an [`Extra`]'s install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// The official zig, into mmrc's own dir.
    Zig,
    /// `cargo install --locked` of this crate.
    Crate(&'static str),
    /// One of [`crate::buildtools::download`], into mmrc's own dir.
    Tool(&'static str),
    /// A command that needs root.
    Root(Vec<&'static str>),
    /// A package manager that needs none, but whose packages are the user's to agree to.
    User(Vec<&'static str>),
}

impl Step {
    pub fn text(&self) -> String {
        match self {
            Step::Zig => format!("download zig {ZIG} from ziglang.org into mmrc's folder"),
            Step::Crate(c) => format!("cargo install --locked {c}"),
            Step::Tool(name) => crate::buildtools::download::text(name),
            Step::Root(words) => format!("sudo {}", words.join(" ")),
            Step::User(words) => words.join(" "),
        }
    }
}

impl Extra {
    /// Whether mmrc may install it with nobody asked: no root.
    pub fn by_itself(&self) -> bool {
        (self.steps.iter()).all(|s| matches!(s, Step::Zig | Step::Crate(_) | Step::Tool(_)))
    }
}

/// The names `mmrc install` takes.
pub const NAMES: [&str; 6] = [NEXTEST, ZIGBUILD, XWIN, "qemu", "sqlite3", "c-compiler"];
const NEXTEST: &str = "cargo-nextest";
pub const ZIGBUILD: &str = "cargo-zigbuild";
pub const XWIN: &str = "cargo-xwin";

// ---- What is missing ----

/// The system's package manager: its install command, and the packages by [`NAMES`].
type Packages = (&'static str, &'static [&'static str], [&'static str; 2]);

/// By program: how it installs, then its packages for a C compiler and for sqlite3.
const MANAGERS: [Packages; 5] = [
    (
        "apt-get",
        &["install", "-y"],
        ["build-essential", "sqlite3"],
    ),
    ("dnf", &["install", "-y"], ["gcc", "sqlite"]),
    (
        "zypper",
        &["--non-interactive", "install"],
        ["gcc", "sqlite3"],
    ),
    (
        "pacman",
        &["-S", "--needed", "--noconfirm"],
        ["base-devel", "sqlite"],
    ),
    ("apk", &["add"], ["build-base", "sqlite"]),
];

/// The packages that run the programs of the other CPU: (manager, this machine's CPU, them). Only
/// where the system has that CPU's C library too.
const EMULATORS: [(&str, &str, &[&str]); 3] = [
    (
        "apt-get",
        "x86_64",
        &[
            "qemu-user-static",
            "libc6-arm64-cross",
            "libgcc-s1-arm64-cross",
        ],
    ),
    (
        "apt-get",
        "aarch64",
        &[
            "qemu-user-static",
            "libc6-amd64-cross",
            "libgcc-s1-amd64-cross",
        ],
    ),
    (
        "pacman",
        "x86_64",
        &[
            "qemu-user-static",
            "qemu-user-static-binfmt",
            "aarch64-linux-gnu-gcc",
        ],
    ),
];

/// What a machine of host `host`, which also runs the programs of `runs`, is missing, where `has`
/// says whether a program is there.
fn missing_on(host: &str, runs: &[String], has: &dyn Fn(&str) -> bool) -> Vec<Extra> {
    let mut out = Vec::new();
    let mut add = |name, what, steps: Vec<Step>| out.push(Extra { name, what, steps });
    if !has(NEXTEST) {
        add(
            NEXTEST,
            "runs `cargo nextest` commands, those of the farm's other machines too",
            vec![Step::Crate(NEXTEST)],
        );
    }
    let zig = ["zig", "python-zig", "ziglang"].into_iter().any(has);
    if (zig || zig_for(host).is_some()) && !(zig && has(ZIGBUILD)) {
        let mut steps = Vec::new();
        if !zig {
            steps.push(Step::Zig);
        }
        if !has(ZIGBUILD) {
            steps.push(Step::Crate(ZIGBUILD));
        }
        let what = "builds for every Linux (and MinGW Windows) from here";
        add(ZIGBUILD, what, steps);
    }
    if !host.ends_with("-windows-msvc") && !has(XWIN) {
        let what = "builds for Windows (MSVC) from here";
        add(XWIN, what, vec![Step::Crate(XWIN)]);
    }
    let manager = MANAGERS.iter().find(|(m, ..)| has(m));
    let Some((manager, install, [cc, sqlite])) = manager.filter(|_| host.contains("-linux-"))
    else {
        return out;
    };
    let packages = |p: &[&'static str]| {
        let words = [&[*manager], *install, p].concat();
        vec![Step::Root(words)]
    };
    let cpu = host.split('-').next().unwrap_or_default();
    let emulator = (EMULATORS.iter()).find(|(m, c, _)| m == manager && *c == cpu);
    if let Some((.., p)) = emulator.filter(|_| runs.is_empty() && host.ends_with("-gnu")) {
        let what = "runs the other CPU's tests (arm64 on x86_64, x86_64 on arm64), emulated";
        add("qemu", what, packages(p));
    }
    if !has("sqlite3") {
        let what = "lets pooled cargo runs share cargo's record of used crates";
        add("sqlite3", what, packages(&[sqlite]));
    }
    if !["cc", "gcc", "clang"].into_iter().any(has) {
        add("c-compiler", "links every Rust program", packages(&[cc]));
    }
    out
}

/// Whether program `p` is here. A test sees only what it says is missing
/// (`MMRC_TEST_EXTRAS`), and only where it is installed.
fn is_here(p: &str) -> bool {
    #[cfg(feature = "test-hooks")]
    {
        let set = std::env::var("MMRC_TEST_EXTRAS").unwrap_or_default();
        let exe = crate::sys::fs::exe_name(p);
        let bin = crate::fetch::real_cargo_home(&crate::fetch::env).join("bin");
        !set.split(',').any(|m| m == p)
            || bin.join(&exe).is_file()
            || (p == "zig" && zig_dir().join(exe).is_file())
    }
    #[cfg(not(feature = "test-hooks"))]
    cross::is_here(p)
}

/// What this machine is missing.
pub fn missing() -> Vec<Extra> {
    #[cfg(feature = "test-hooks")]
    {
        missing_on("x86_64-unknown-linux-gnu", &["emulated".into()], &is_here)
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let host = crate::remote::server::host_triple();
        let runs = crate::remote::server::runs_hosts(&host);
        missing_on(&host, &runs, &is_here)
    }
}

/// Those of [`missing`] to offer or install unnamed: not what the config skips, nor what runs
/// programs that another machine of the farm runs already.
pub fn wanted(cfg: &crate::config::Config) -> Vec<Extra> {
    let mut farm = None;
    not_had(missing(), &cfg.skip_tools, &mut |host| {
        (farm
            .get_or_insert_with(crate::cli::elsewhere::machines)
            .iter())
        .any(|m| m.takes && (m.host == host || m.runs.iter().any(|r| r == host)))
    })
}

fn not_had(all: Vec<Extra>, skip: &[String], farm: &mut dyn FnMut(&str) -> bool) -> Vec<Extra> {
    let mut had = |e: &Extra| match e.name {
        "qemu" if cfg!(target_arch = "x86_64") => farm("aarch64-unknown-linux-gnu"),
        "qemu" => farm("x86_64-unknown-linux-gnu"),
        _ => false,
    };
    (all.into_iter())
        .filter(|e| !skip.iter().any(|s| s == e.name) && !had(e))
        .collect()
}

/// The missing tool that cargo subcommand `sub` is a program of.
pub fn for_subcommand(sub: &str) -> Option<Extra> {
    let name = match sub {
        "nextest" => NEXTEST,
        "zigbuild" => ZIGBUILD,
        "xwin" => XWIN,
        _ => return None,
    };
    // Looked for alone first: every nextest run asks.
    (!is_here(name))
        .then(missing)?
        .into_iter()
        .find(|e| e.name == name)
}

/// How to get tool `name`, for a line that says it is missing.
pub fn how(name: &str) -> String {
    format!("`mmrc install {name}` adds it (`mmrc install --auto`: mmrc adds such tools itself)")
}

// ---- Installing ----

/// The zig that is installed where there is none.
const ZIG: &str = "0.17.1";

/// Its official archives: the host they are for, their name in the download, and SHA-256.
const ZIGS: [(&str, &str, &str); 8] = [
    (
        "aarch64-apple-darwin",
        "aarch64-macos",
        "75f1bc7a1e9852f17ec9a0c1895f767c4ec56d46bc8a834920eece1d0359dd8d",
    ),
    (
        "x86_64-apple-darwin",
        "x86_64-macos",
        "9af07b20319fbd0c92ee46ad23e81d6a782b1aaea2cfb8dcbff35f1d2c7ddbb7",
    ),
    (
        "x86_64-unknown-linux",
        "x86_64-linux",
        "3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a",
    ),
    (
        "aarch64-unknown-linux",
        "aarch64-linux",
        "a1546d5646eb184437918d6635ca6b762a0e889eac09cef720ee7a1ed3fe7795",
    ),
    (
        "riscv64gc-unknown-linux",
        "riscv64-linux",
        "b31a3fd8b42b614cb68f93f18aab11c1721336654a9c8dd389ff7bab3a6827dc",
    ),
    (
        "powerpc64le-unknown-linux",
        "powerpc64le-linux",
        "f06911010b44fa4fdd8e8775669acf499310ff18e209bb392f2eb2428dccc05e",
    ),
    (
        "x86_64-pc-windows",
        "x86_64-windows",
        "b03f477a1943673e02aca0f570e8030dffd536ce1f45cbc4d3326ec31159562e",
    ),
    (
        "aarch64-pc-windows",
        "aarch64-windows",
        "4789895bdb1e312a2ea73b2a7c0a0cc8d2ab62ba6976e834a7c54cf443377c15",
    ),
];

/// The archive of zig for a machine of host `host`: its address and SHA-256.
fn zig_for(host: &str) -> Option<(String, String)> {
    #[cfg(feature = "test-hooks")]
    if let Ok(z) = std::env::var("MMRC_TEST_ZIG") {
        let (url, sha) = z.split_once(' ')?;
        return Some((url.into(), sha.into()));
    }
    let (_, name, sha) = ZIGS.iter().find(|(h, ..)| host.starts_with(h))?;
    let ending = if name.ends_with("windows") {
        "zip"
    } else {
        "tar.xz"
    };
    let url = format!("https://ziglang.org/download/{ZIG}/zig-{name}-{ZIG}.{ending}");
    Some((url, sha.to_string()))
}

/// mmrc's own folder for them.
pub(crate) fn tools() -> PathBuf {
    crate::config::paths().dir.join(TOOLS_DIR)
}

/// The dir of the zig mmrc installed (there or not).
pub fn zig_dir() -> PathBuf {
    tools().join(format!("zig-{ZIG}"))
}

/// Who is there while something is installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// Nobody was asked.
    Nobody,
    /// The user, at this terminal.
    Here,
    /// A user who said yes at another machine: a password can't be typed.
    Away,
}

/// Install `e`, `say` told each step. One that another process is installing is waited for.
/// Never asks: only [`Extra::by_itself`] ones, unless the user `agreed` to the rest.
pub fn install(e: &Extra, agreed: bool, say: &dyn Fn(&str)) -> Result<(), String> {
    install_for(e, if agreed { Who::Here } else { Who::Nobody }, say)
}

/// [`install`] for a user who agreed at another machine: what needs root is run only where the
/// system asks for no password.
pub fn install_unseen(e: &Extra, say: &dyn Fn(&str)) -> Result<(), String> {
    install_for(e, Who::Away, say)
}

fn install_for(e: &Extra, who: Who, say: &dyn Fn(&str)) -> Result<(), String> {
    if who == Who::Nobody && !e.by_itself() {
        let steps: Vec<String> = e.steps.iter().map(|s| format!("`{}`", s.text())).collect();
        return Err(format!("{} needs you: {}", e.name, steps.join(", ")));
    }
    let dir = tools();
    crate::sys::fs::create_private(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let lock = crate::pool::open_lock(&dir.join(format!("{}.lock", e.name)))
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    crate::pool::flock(&lock, crate::sys::LOCK_EX);
    let failed = dir.join(format!("{}.failed", e.name));
    // Another may have installed it, or part of it, meanwhile.
    let left = match crate::buildtools::item(e.name) {
        Some(_) => crate::buildtools::to_install(&[e.name.to_string()]).0,
        None => missing(),
    };
    let Some(left) = left.into_iter().find(|m| m.name == e.name) else {
        return Ok(());
    };
    let mut done = Ok(());
    for s in &left.steps {
        say(&s.text());
        done = run(s, e.name, who);
        if done.is_err() {
            break;
        }
    }
    match &done {
        Ok(()) => {
            let _ = std::fs::remove_file(&failed);
        }
        Err(why) => {
            let _ = std::fs::write(&failed, why);
        }
    }
    done
}

/// Why the last install of `name` failed, if that was within [`FAILED_FOR`].
pub(crate) fn failed_lately(name: &str) -> Option<String> {
    let f = tools().join(format!("{name}.failed"));
    let age = f.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    (age < FAILED_FOR)
        .then(|| std::fs::read_to_string(&f).ok())
        .flatten()
}

/// Install `e` before the command that needs it, saying so. Whether it is here now.
pub fn before_a_command(e: &Extra) -> bool {
    let cfg = crate::config::Config::load_or_last_good(&crate::config::paths()).0;
    // Another machine's command gets what it needs as it gets its toolchain.
    let away = std::env::var_os(crate::remote::run::AWAY_ENV).is_some();
    let on = (cfg.auto_install).unwrap_or_else(|| away && cfg.accept_toolchain_installs());
    if !on || !e.by_itself() {
        return false;
    }
    if let Some(why) = failed_lately(e.name) {
        eprintln!("mmrc: {} could not be installed: {why}", e.name);
        return false;
    }
    eprintln!("mmrc: installing {}, which this needs", e.name);
    match install(e, false, &|step| eprintln!("mmrc: {step}")) {
        Ok(()) => true,
        Err(why) => {
            eprintln!("mmrc: {why}");
            false
        }
    }
}

fn run(s: &Step, name: &str, who: Who) -> Result<(), String> {
    use crate::setup::Changes;
    let undone = |words: &[&str]| {
        if let Some(undo) = undo_of(words) {
            Changes::note(|r| r.did(&format!("`{}`", s.text()), &format!("`{undo}`")));
        }
    };
    match s {
        Step::Zig => {
            install_zig()?;
            Ok(())
        }
        Step::Crate(c) => {
            cargo_install(c)?;
            Changes::note(|r| {
                r.did(
                    &format!("`cargo install --locked {c}`"),
                    &format!("`cargo uninstall {c}`"),
                );
            });
            Ok(())
        }
        Step::Tool(tool) => crate::buildtools::download::install(tool),
        Step::User(words) => {
            let program = crate::buildtools::manager_program(words[0])
                .ok_or_else(|| format!("no {} here", words[0]))?;
            if who == Who::Away {
                let mut all: Vec<&OsStr> = vec![program.as_os_str()];
                all.extend(words[1..].iter().map(OsStr::new));
                quietly(&all, with_own_dir(&program))?;
            } else {
                let mut c = std::process::Command::new(&program);
                c.args(&words[1..]);
                for_the_user(c, &s.text())?;
            }
            undone(words);
            Ok(())
        }
        Step::Root(words) if who == Who::Away => {
            as_root_unseen(words, name)?;
            undone(words);
            Ok(())
        }
        Step::Root(words) => {
            let sudo = crate::setup::sudo_program().ok_or("no sudo here")?;
            let root = crate::sys::euid() == 0;
            if !root && !sudo.is_file() {
                return Err(format!("no sudo here: run `{}` as root", words.join(" ")));
            }
            let mut c = if root {
                std::process::Command::new(words[0])
            } else {
                let mut c = std::process::Command::new(sudo);
                c.arg(words[0]);
                c
            };
            c.args(&words[1..]);
            for_the_user(c, &s.text()).map_err(|e| match words[0] {
                "apt-get" => format!(
                    "{e}; a system that never fetched its package lists needs `sudo apt-get \
                     update` first"
                ),
                _ => e,
            })?;
            undone(words);
            Ok(())
        }
    }
}

/// This process's environment with the dir of `program` on its `PATH`: a package manager runs
/// programs of its own, and a service's `PATH` has none of them.
fn with_own_dir(program: &Path) -> Vec<(OsString, OsString)> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let own = program.parent().map(Path::to_path_buf);
    let dirs = own.into_iter().chain(std::env::split_paths(&path));
    let path = std::env::join_paths(dirs).unwrap_or(path);
    (std::env::vars_os().filter(|(k, _)| !is_path(k)))
        .chain([("PATH".into(), path)])
        .collect()
}

/// Whether the variable `k` is the `PATH`, which Windows spells `Path`.
pub(crate) fn is_path(k: &OsStr) -> bool {
    k == "PATH" || (cfg!(windows) && k.eq_ignore_ascii_case("PATH"))
}

/// Run `words`, which install `name`, as root with nobody at the terminal: only where this
/// account needs no password for it.
fn as_root_unseen(words: &[&str], name: &str) -> Result<(), String> {
    let program = crate::buildtools::manager_program(words[0])
        .ok_or_else(|| format!("no {} here", words[0]))?;
    let sudo = crate::setup::sudo_program().filter(|s| s.is_file());
    let root = crate::sys::euid() == 0;
    let as_root = |args: &[&str]| {
        let mut all: Vec<&OsStr> = Vec::new();
        match &sudo {
            _ if root => {}
            // `-n`: fails where it would ask.
            Some(s) => all.extend([s.as_os_str(), "-n".as_ref()]),
            None => return Err(crate::buildtools::wants_password(name)),
        }
        all.push(program.as_os_str());
        all.extend(args.iter().map(OsStr::new));
        quietly(&all, std::env::vars_os().collect())
    };
    let asks = |why: &str| why.contains("password") || why.contains("a terminal is required");
    let run = |args: &[&str]| {
        as_root(args).map_err(|why| match asks(&why) {
            true => crate::buildtools::wants_password(name),
            false => why,
        })
    };
    let first = run(&words[1..]);
    // Its lists may be old, or were never fetched.
    if first.is_err() && words[0] == "apt-get" && run(&["update"]).is_ok() {
        return run(&words[1..]);
    }
    first
}

/// The command that takes out the packages `words` (a [`Step::Root`] or [`Step::User`])
/// installed.
fn undo_of(words: &[&str]) -> Option<String> {
    if let ["brew", "install", packages @ ..] = words {
        return Some(format!("brew uninstall {}", packages.join(" ")));
    }
    let (manager, install, _) = MANAGERS.iter().find(|(m, ..)| words.first() == Some(m))?;
    let packages = words.get(1 + install.len()..)?.join(" ");
    let remove = match *manager {
        "pacman" => "-R",
        "apk" => "del",
        _ => "remove",
    };
    Some(format!("sudo {manager} {remove} {packages}"))
}

/// Run `c` on the user's terminal.
fn for_the_user(mut c: std::process::Command, text: &str) -> Result<(), String> {
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_SUDO").is_none() {
        return Err(format!("{text}: not in a test"));
    }
    match c.status() {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(format!("`{text}` failed ({st})")),
        Err(e) => Err(format!("`{text}`: {e}")),
    }
}

/// Run `words` (a program and its arguments) quietly in a dir of no project.
fn quietly(words: &[&OsStr], env: Vec<(OsString, OsString)>) -> Result<(), String> {
    let spec = crate::spawn::Spec {
        program: words[0].into(),
        args: words[1..].iter().map(Into::into).collect(),
        env,
        cwd: Some(PathBuf::from("/")),
    };
    let program = Path::new(words[0]).file_name().unwrap_or_default();
    let verb = words[1..]
        .first()
        .filter(|w| !w.to_string_lossy().starts_with('-'));
    let name: Vec<_> = [Some(&program), verb, words.last()]
        .into_iter()
        .flatten()
        .collect();
    let name: Vec<_> = name.iter().map(|w| w.to_string_lossy()).collect();
    let name = format!("`{}`", name.join(" "));
    let out = crate::spawn::output_or_kill(&spec, crate::spawn::Io::Null, STEP_MAX)
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => format!(
                "{} is not installed here: install it, then try again",
                program.to_string_lossy()
            ),
            _ => format!("{name}: {e}"),
        })?
        .ok_or_else(|| format!("{name} did not end: stopped"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // What went wrong is the first `error:`; what follows is where.
    let line = (err.lines().find(|l| l.starts_with("error")))
        .or_else(|| err.lines().rev().find(|l| !l.trim().is_empty()))
        .unwrap_or("no reason given");
    Err(format!("{name} failed: {}", line.trim()))
}

/// `cargo install --locked` of `krate` with the default toolchain, into cargo's own dir.
fn cargo_install(krate: &str) -> Result<(), String> {
    #[cfg(feature = "test-hooks")]
    let cargo = std::env::var_os("MMRC_TEST_CARGO").map(PathBuf::from);
    #[cfg(not(feature = "test-hooks"))]
    let cargo = crate::cli::cargo::real_on_path();
    let cargo = cargo.ok_or("no cargo here: install Rust (rustup.rs) first")?;
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| {
            let k = k.to_string_lossy();
            k != "PATH" && !NOT_ITS.iter().any(|n| k.starts_with(n))
        })
        .collect();
    // The rustc beside that cargo first: a service's `PATH` may have none.
    let beside = cargo.parent().map(Path::to_path_buf);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(beside.into_iter().chain(std::env::split_paths(&path)))
        .unwrap_or(path);
    env.push(("PATH".into(), path));
    let root = crate::fetch::real_cargo_home(&crate::fetch::env);
    let words: [&OsStr; 6] = [
        cargo.as_os_str(),
        "install".as_ref(),
        "--locked".as_ref(),
        "--root".as_ref(),
        root.as_os_str(),
        krate.as_ref(),
    ];
    quietly(&words, env)
}

/// The name prefix of the dir a zig is unpacked in, before its process's id.
const UNFINISHED: &str = "zig.new.";

/// Remove from `dir` what installs that were killed left ([`UNFINISHED`]): the caller holds the
/// lock of the only one that may run.
fn remove_unfinished(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(UNFINISHED) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The `tar` that unpacks a zig: on Windows its own, which reads zip files; Git's, first on the
/// `PATH` of Git Bash, does not, and takes `C:` for another machine.
fn tar_program() -> PathBuf {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let own = Path::new(&root).join("System32").join("tar.exe");
        if own.is_file() {
            return own;
        }
    }
    "tar".into()
}

/// Whether program `p` is on this process's `PATH`.
fn on_path(p: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| d.join(crate::sys::fs::exe_name(p)).is_file())
}

/// Download the official zig and put it at [`zig_dir`], whole or not at all.
fn install_zig() -> Result<(), String> {
    let host = crate::remote::server::host_triple();
    let (url, sha) = zig_for(&host).ok_or_else(|| format!("no official zig for {host}"))?;
    let at = zig_dir();
    let new = tools().join(format!("{UNFINISHED}{}", std::process::id()));
    let text = |e: io::Error| format!("{}: {e}", new.display());
    remove_unfinished(&tools());
    std::fs::create_dir_all(&new).map_err(text)?;
    let got = (|| {
        let archive = download(&url, &sha, &new, "zig")?;
        // Unpacked beside the archive, in a dir named after it.
        untar(&archive, &new)?;
        let zig = crate::sys::fs::exe_name("zig");
        let dir = (std::fs::read_dir(&new).map_err(text)?.flatten())
            .map(|e| e.path())
            .find(|p| p.join(&zig).is_file())
            .ok_or_else(|| format!("{url} has no {zig}"))?;
        let _ = std::fs::remove_dir_all(&at);
        std::fs::rename(dir, &at).map_err(text)
    })();
    let _ = std::fs::remove_dir_all(&new);
    got
}

/// Fetch the archive at `url` into dir `new`, and only if its SHA-256 is `sha`: `what` it is,
/// for the error.
pub(crate) fn download(url: &str, sha: &str, new: &Path, what: &str) -> Result<PathBuf, String> {
    use sha2::Digest;
    let text = |e: io::Error| format!("{}: {e}", new.display());
    let archive = new.join(url.rsplit('/').next().unwrap_or(what));
    let curl: [&OsStr; 9] = [
        "curl".as_ref(),
        "-fsSL".as_ref(),
        "--retry".as_ref(),
        "3".as_ref(),
        "--connect-timeout".as_ref(),
        "20".as_ref(),
        "-o".as_ref(),
        archive.as_os_str(),
        url.as_ref(),
    ];
    quietly(&curl, std::env::vars_os().collect())?;
    let mut h = sha2::Sha256::new();
    let mut f = std::fs::File::open(&archive).map_err(text)?;
    io::copy(&mut f, &mut h).map_err(text)?;
    let is: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if is != sha {
        return Err(format!(
            "{url} is not the {what} it should be (SHA-256 {is})"
        ));
    }
    Ok(archive)
}

/// Unpack `archive` into dir `to` with the system's tar.
pub(crate) fn untar(archive: &Path, to: &Path) -> Result<(), String> {
    let program = tar_program();
    let tar: [&OsStr; 5] = [
        program.as_os_str(),
        "-C".as_ref(),
        to.as_os_str(),
        "-xf".as_ref(),
        archive.as_os_str(),
    ];
    quietly(&tar, std::env::vars_os().collect()).map_err(|e| {
        let xz = archive.extension().is_some_and(|x| x == "xz");
        if cfg!(target_os = "linux") && xz && !on_path("xz") {
            format!("{e}; tar may need `xz`: install it (xz-utils or xz), then try again")
        } else {
            e
        }
    })
}

// ---- The daemon ----

/// The daemon's part: what is missing installed in the background, with `auto_install` on.
#[derive(Debug, Default)]
pub struct Background {
    /// When it last looked (`None`: `auto_install` was off, or it never did).
    looked: Mutex<Option<Instant>>,
    busy: Mutex<()>,
}

impl Background {
    /// Whether to look now. At most one look a [`LOOK_EVERY`] while `on`, the first at once when
    /// it is turned on.
    pub fn due(&self, on: bool) -> bool {
        let mut at = self.looked.lock().unwrap_or_else(|p| p.into_inner());
        if !on {
            *at = None;
            return false;
        }
        if at.is_some_and(|t| t.elapsed() < LOOK_EVERY) {
            return false;
        }
        *at = Some(Instant::now());
        true
    }

    /// Install what can be with nobody asked, leaving out what failed lately unless `again`.
    /// What each came to, for the log. Takes as long as the installs do.
    pub fn install(&self, skip: &[String], again: bool) {
        let Ok(_one) = self.busy.try_lock() else {
            return;
        };
        for e in missing().iter().filter(|e| e.by_itself()) {
            if skip.iter().any(|s| s == e.name) {
                continue;
            }
            if !again && failed_lately(e.name).is_some() {
                continue;
            }
            tracing::info!("installing {}: it {}", e.name, e.what);
            match install(e, false, &|step| tracing::info!("{step}")) {
                Ok(()) => tracing::info!("installed {}", e.name),
                Err(why) => tracing::warn!("{} not installed: {why}", e.name),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "aarch64-apple-darwin";
    const LINUX: &str = "x86_64-unknown-linux-gnu";

    fn of(host: &str, have: &[&str]) -> Vec<String> {
        missing_on(host, &[], &|p| have.contains(&p))
            .into_iter()
            .map(|e| {
                let steps: Vec<String> = e.steps.iter().map(Step::text).collect();
                format!("{}: {}", e.name, steps.join("; "))
            })
            .collect()
    }

    #[test]
    fn what_is_missing_comes_with_how_to_get_it() {
        let zig = format!("download zig {ZIG} from ziglang.org into mmrc's folder");
        assert_eq!(
            of(MAC, &[]),
            [
                "cargo-nextest: cargo install --locked cargo-nextest".to_string(),
                format!("cargo-zigbuild: {zig}; cargo install --locked cargo-zigbuild"),
                "cargo-xwin: cargo install --locked cargo-xwin".into(),
            ]
        );
        let tools = [NEXTEST, "zig", ZIGBUILD, XWIN, "cc", "sqlite3"];
        assert_eq!(of("x86_64-apple-darwin", &tools), Vec::<String>::new());
        // Only the part that is missing.
        let some = [NEXTEST, "zig", XWIN];
        assert_eq!(
            of("x86_64-apple-darwin", &some),
            ["cargo-zigbuild: cargo install --locked cargo-zigbuild"]
        );
    }

    #[test]
    fn packages_come_from_the_systems_own_manager() {
        let tools = [NEXTEST, "zig", ZIGBUILD, XWIN];
        let with = |more: &[&'static str]| [&tools[..], more].concat();
        assert_eq!(
            of(LINUX, &with(&["apt-get", "cc"])),
            [
                "qemu: sudo apt-get install -y qemu-user-static libc6-arm64-cross \
                 libgcc-s1-arm64-cross",
                "sqlite3: sudo apt-get install -y sqlite3",
            ]
        );
        assert_eq!(
            of(LINUX, &with(&["dnf"])),
            [
                "sqlite3: sudo dnf install -y sqlite",
                "c-compiler: sudo dnf install -y gcc",
            ]
        );
        assert_eq!(
            of("aarch64-unknown-linux-musl", &with(&["apk", "sqlite3"])),
            ["c-compiler: sudo apk add build-base"]
        );
        assert_eq!(
            of(LINUX, &with(&[])),
            Vec::<String>::new(),
            "no manager it knows"
        );
    }

    #[test]
    fn windows_needs_no_xwin_and_every_name_can_be_given() {
        let names = |host: &str, have: &[&str]| -> Vec<&'static str> {
            (missing_on(host, &[], &|p| have.contains(&p)).iter())
                .map(|e| e.name)
                .collect()
        };
        assert_eq!(names("aarch64-pc-windows-msvc", &[]), [NEXTEST, ZIGBUILD]);
        assert_eq!(names("sparc64-unknown-linux-gnu", &[]), [NEXTEST, XWIN]);
        let all = [names(MAC, &[]), names(LINUX, &["apt-get"])].concat();
        assert!(all.iter().all(|n| NAMES.contains(n)));
        assert!(NAMES.iter().all(|n| all.contains(n)));
    }

    #[test]
    fn what_the_farm_or_the_user_goes_without_is_not_offered() {
        let of = |skip: &[&str], farm: bool| -> Vec<&'static str> {
            let skip: Vec<String> = skip.iter().map(|s| s.to_string()).collect();
            let all = missing_on(LINUX, &[], &|p| {
                ["zig", ZIGBUILD, "apt-get", "cc"].contains(&p)
            });
            (not_had(all, &skip, &mut |_| farm).iter())
                .map(|e| e.name)
                .collect()
        };
        assert_eq!(of(&[], false), [NEXTEST, XWIN, "qemu", "sqlite3"]);
        assert_eq!(of(&[], true), [NEXTEST, XWIN, "sqlite3"]);
        assert_eq!(of(&["qemu", XWIN], false), [NEXTEST, "sqlite3"]);
    }

    /// Nothing that needs root is installed with nobody asked.
    #[test]
    fn what_needs_the_user_is_left_to_the_user() {
        for host in [MAC, LINUX] {
            for e in missing_on(host, &[], &|p| p == "apt-get") {
                let own = ["cargo-nextest", "cargo-zigbuild", "cargo-xwin"].contains(&e.name);
                assert_eq!(e.by_itself(), own, "{}", e.name);
                if !own {
                    let why = install(&e, false, &|_| panic!("run")).unwrap_err();
                    assert!(why.contains(&e.steps[0].text()), "{why}");
                }
            }
        }
    }

    /// What root installed is taken out again by the command an uninstall names.
    #[test]
    fn each_package_managers_install_has_its_undo() {
        let mut undone = Vec::new();
        for (manager, install, [cc, _]) in &MANAGERS {
            let words = [&[*manager], *install, &[*cc, "x"]].concat();
            undone.push(undo_of(&words).unwrap());
        }
        assert_eq!(
            undone,
            [
                "sudo apt-get remove build-essential x",
                "sudo dnf remove gcc x",
                "sudo zypper remove gcc x",
                "sudo pacman -R base-devel x",
                "sudo apk del build-base x",
            ]
        );
        assert_eq!(undo_of(&["true"]), None);
    }

    /// A program that is not here (curl on a minimal system) is named, with what to do.
    #[test]
    fn a_missing_program_is_named() {
        let why = quietly(&[OsStr::new("mmrc-no-such-program")], Vec::new()).unwrap_err();
        assert!(
            why.starts_with("mmrc-no-such-program is not installed"),
            "{why}"
        );
    }

    /// What a killed install left goes at the next one; the zig that is there stays.
    #[test]
    fn unfinished_installs_are_removed() {
        let d = tempfile::tempdir().unwrap();
        for sub in ["zig.new.1/zig", "zig.new.77", "zig-1"] {
            std::fs::create_dir_all(d.path().join(sub)).unwrap();
        }
        remove_unfinished(d.path());
        let left: Vec<_> = (std::fs::read_dir(d.path()).unwrap().flatten())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, ["zig-1"]);
    }

    #[test]
    fn the_daemon_looks_once_a_day_while_it_is_on() {
        let b = Background::default();
        assert!(!b.due(false));
        assert!(b.due(true), "at once when turned on");
        assert!(!b.due(true));
        assert!(!b.due(false));
        assert!(b.due(true), "turned on again");
    }

    #[test]
    fn each_zig_is_named_as_it_is_published() {
        #[cfg(feature = "test-hooks")]
        assert!(std::env::var_os("MMRC_TEST_ZIG").is_none());
        let (url, sha) = zig_for("x86_64-unknown-linux-musl").unwrap();
        assert_eq!(
            url,
            format!("https://ziglang.org/download/{ZIG}/zig-x86_64-linux-{ZIG}.tar.xz")
        );
        assert_eq!(sha.len(), 64);
        assert!(
            zig_for("x86_64-pc-windows-gnu")
                .unwrap()
                .0
                .ends_with(".zip")
        );
        assert_eq!(zig_for("mips-unknown-linux-gnu"), None);
    }
}
