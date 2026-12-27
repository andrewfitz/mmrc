//! The end-to-end harness shared by the integration tests (moved out of `tests/e2e.rs`): real
//! `cargo` with `RUSTC_WRAPPER` = the built `mmrc`, against daemons the tests start
//! themselves.

use super::scratch::Scratch;
#[cfg(windows)]
use mmrc::spawn::RawFd;
use mmrc::spawn::{Io, LongChild, OwnedIo, Spec, spawn_long_lived};
use mmrc::sys::Pid;
use mmrc::sys::net::{UnixListener, UnixStream};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const BIN: &str = env!("CARGO_BIN_EXE_mmrc");
/// Upper bound for any one cargo command.
pub const PATIENCE: Duration = Duration::from_secs(1200);
/// Upper bound for a daemon to come up or answer.
pub const DAEMON_PATIENCE: Duration = Duration::from_secs(120);
/// Units rustc compiles for `cargo build -p app`: macros, ext, gen's build script, gen,
/// core_lib, app.
pub const APP_UNITS: u64 = 6;

pub struct World {
    _tmp: Scratch,
    pub root: PathBuf,
}

impl World {
    pub fn new() -> World {
        let tmp = Scratch::new("rfe");
        let root = tmp.path().to_path_buf();
        copy_tree(&fixtures().join("vendor"), &root.join("vendor"));
        World { _tmp: tmp, root }
    }

    /// A fresh copy of the fixture workspace at `<root>/<name>` (siblings share `vendor/`).
    pub fn checkout(&self, name: &str) -> PathBuf {
        let ws = self.root.join(name);
        copy_tree(&fixtures().join("ws"), &ws);
        ws
    }

    pub fn target(&self, name: &str) -> PathBuf {
        self.root.join("t").join(name)
    }

    /// A mmrc state dir (`MMRC_DIR`).
    pub fn rf_dir(&self, name: &str) -> PathBuf {
        let d = self.root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// The name the fixture crates' manifests have in the repository: as `Cargo.toml` each would
/// make `cargo package` leave its whole dir out of the published crate (a nested package).
/// [`copy_tree`] gives them their real name.
pub const FIXTURE_MANIFEST: &str = "Cargo.toml.fixture";

/// Copy the fixture tree `src` to `dst` (no `target` or `Cargo.lock`), each
/// [`FIXTURE_MANIFEST`] as `Cargo.toml`.
pub fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let name = e.file_name();
        if name == "target" || name == "Cargo.lock" {
            continue;
        }
        let to = if name == FIXTURE_MANIFEST {
            dst.join("Cargo.toml")
        } else {
            dst.join(&name)
        };
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), &to).unwrap();
        }
    }
}

/// `cp -R src dst` (`dst` not there yet), cloning files where the file system can: `cp -c` on
/// macOS (APFS), `--reflink=auto` elsewhere (GNU cp: Btrfs, XFS), else a plain copy.
pub fn clone_dir(src: &Path, dst: &Path) {
    if cfg!(windows) {
        copy_dir(src, dst);
    } else if cfg!(target_os = "macos") {
        cp_first(src, dst, &[&["-cR"], &["-R"]]);
    } else {
        cp_first(src, dst, &[&["-R", "--reflink=auto"], &["-R"]]);
    }
}

/// A copy at `dst` of `src`, a tree the tests made themselves (never a real toolchain), for a
/// test that reads its files and may add files or replace them (unlink, then write), never
/// write through one: on Linux, hard links where `src` and `dst` share a file system (`cp
/// -al`; most Linux file systems cannot clone, and a sysroot is hundreds of MB), on Windows
/// hard links file by file (a copy where one can't be made), else [`clone_dir`]'s copy.
pub fn link_dir(src: &Path, dst: &Path) {
    if cfg!(windows) {
        hard_link_dir(src, dst);
    } else if cfg!(target_os = "macos") {
        clone_dir(src, dst);
    } else {
        cp_first(src, dst, &[&["-al"], &["-R", "--reflink=auto"], &["-R"]]);
    }
}

/// The tree `src` at `dst` (not there yet): its dirs made, each file a hard link to `src`'s (a
/// copy where one can't be made), symlinks as symlinks.
fn hard_link_dir(src: &Path, dst: &Path) {
    std::fs::create_dir(dst).unwrap_or_else(|e| panic!("mkdir {}: {e}", dst.display()));
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type().unwrap();
        if ft.is_symlink() {
            let target = std::fs::read_link(&from).unwrap();
            mmrc::sys::fs::symlink(&target, &to)
                .unwrap_or_else(|e| panic!("symlink {}: {e}", to.display()));
        } else if ft.is_dir() {
            hard_link_dir(&from, &to);
        } else if std::fs::hard_link(&from, &to).is_err() {
            std::fs::copy(&from, &to).unwrap_or_else(|e| panic!("copy {}: {e}", from.display()));
        }
    }
}

/// A copy of the tree `src` at `dst` (not there yet), file by file, symlinks as symlinks.
fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir(dst).unwrap_or_else(|e| panic!("mkdir {}: {e}", dst.display()));
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let (from, to) = (e.path(), dst.join(e.file_name()));
        let ft = e.file_type().unwrap();
        if ft.is_symlink() {
            let target = std::fs::read_link(&from).unwrap();
            mmrc::sys::fs::symlink(&target, &to)
                .unwrap_or_else(|e| panic!("symlink {}: {e}", to.display()));
        } else if ft.is_dir() {
            copy_dir(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap_or_else(|e| panic!("copy {}: {e}", from.display()));
        }
    }
}

/// `cp <flags> src dst` with the first of `attempts` that works, each after removing what the
/// one before left at `dst`.
fn cp_first(src: &Path, dst: &Path, attempts: &[&[&str]]) {
    for (i, flags) in attempts.iter().enumerate() {
        if i > 0 {
            match std::fs::symlink_metadata(dst) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(dst).unwrap(),
                Ok(_) => std::fs::remove_file(dst).unwrap(),
                Err(_) => {}
            }
        }
        let copied = Command::new("cp")
            .args(*flags)
            .arg(src)
            .arg(dst)
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if copied {
            return;
        }
    }
    panic!("cp -R {} {} failed", src.display(), dst.display());
}

/// Drop everything the outer `cargo test` (or the user's shell) put in the environment that
/// would change what the inner cargo or mmrc does: every `MMRC_*` (a `MMRC_CONFIG`
/// exported in the shell would hand the daemon the developer's config), the `XDG_*_HOME`
/// dirs (the config and service files live there on Linux: under the test's `HOME` instead),
/// `CARGO*`, `RUSTC*`, the flags, and `RUST_TEST_THREADS`; on Windows `APPDATA` and `LOCALAPPDATA` (the config and
/// state dirs: under the test's `HOME` instead). `HOME` becomes [`test_default_home`] and `CARGO_HOME`
/// [`test_cargo_home`] (no test may lock or write the developer's real one),
/// unless the test gives its own; `RUSTUP_HOME` stays the developer's, so toolchains still
/// resolve (see [`developer_rustup_home`]). `MMRC_TEST_REAL_CARGO_HOME` names the
/// developer's cargo home ([`developer_cargo_home`]), over which a `test-hooks` mmrc
/// refuses to make an overlay, and `MMRC_TEST_ROOTS` the temp roots ([`test_roots`]): a
/// `test-hooks` mmrc whose `HOME`, cargo home, state dir, config, socket or `XDG_*_HOME`
/// lies outside them refuses to run (`mmrc::daemon::hooks::guard_test_roots`).
pub fn scrub(c: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        if scrubbed(&k) {
            c.env_remove(&k);
        }
    }
    for (k, v) in scrub_set() {
        c.env(k, v);
    }
    c
}

/// The `CARGO_HOME` every command the harness runs gets unless the test gives its own: under
/// cargo's temp dir for tests, never the developer's.
pub fn test_cargo_home() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("test-cargo-home")
}

/// The `HOME` every command the harness runs gets unless the test gives its own: under cargo's
/// temp dir for tests, never the developer's.
pub fn test_default_home() -> PathBuf {
    let h = Path::new(env!("CARGO_TARGET_TMPDIR")).join("test-home");
    std::fs::create_dir_all(&h).unwrap();
    h
}

/// The temp roots every path a test hands mmrc or cargo as state must lie under: the
/// system temp dir (where every test's `tempfile` dirs are) and cargo's temp dir for tests.
pub fn test_roots() -> OsString {
    std::env::join_paths([
        std::env::temp_dir(),
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")),
    ])
    .unwrap()
}

/// Panic unless the whole environment `env` keeps every state path inside [`test_roots`] (if
/// it was scrubbed, so names them): the check a `test-hooks` mmrc makes at startup, made
/// here for every command the harness runs (cargo included), so the test fails before it
/// starts anything.
pub fn assert_isolated(env: &[(OsString, OsString)], what: &str) {
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(have, _)| have == k)
            .map(|(_, v)| v.clone())
    };
    if let Some(bad) = mmrc::daemon::hooks::outside_test_roots(&get) {
        panic!("{what}: {bad} is outside the test's temp roots: a test must not touch real state");
    }
    // The one real dir a command may name is the developer's rustup home.
    let rustup = get("RUSTUP_HOME").filter(|v| !v.is_empty());
    if let (Some(r), Some(roots)) = (rustup, get("MMRC_TEST_ROOTS"))
        && developer_rustup_home().is_none_or(|d| d != Path::new(&r))
    {
        // The guard's test for a state dir, given the rustup home as `HOME`.
        let as_home = |k: &str| match k {
            "MMRC_TEST_ROOTS" => Some(roots.clone()),
            "HOME" => Some(r.clone()),
            _ => None,
        };
        if mmrc::daemon::hooks::outside_test_roots(&as_home).is_some() {
            panic!(
                "{what}: RUSTUP_HOME={} is neither the developer's nor inside the test's temp \
                 roots: a test must not touch real state",
                Path::new(&r).display()
            );
        }
    }
}

/// Panic unless `p` (a file a test is about to write) lies inside [`test_roots`].
pub fn assert_in_temp(p: &Path) {
    let env = [
        ("MMRC_TEST_ROOTS".into(), test_roots()),
        ("HOME".into(), p.as_os_str().to_owned()),
    ];
    assert_isolated(&env, "a test file");
}

/// The developer's real `RUSTUP_HOME` (where the toolchains are): commands with a test `HOME`
/// keep it, explicitly ([`scrub`], [`test_home`]), and so does every daemon they autostart
/// (`service::daemon_env` passes a `RUSTUP_HOME` other than `$HOME/.rustup` on).
/// It is the one real dir a test may name ([`assert_isolated`]), and it is only read: a
/// mmrc writes a rustup home only through `rustup toolchain install` (setup's toolchain
/// sync) and `uninstall` (the janitor, of toolchains its own state dir records it installed),
/// and the tests that reach those give a temp `RUSTUP_HOME` and a fake `rustup`
/// (`tests/setup.rs`, `tests/tidy.rs`, [`crate::common::fakes`]).
pub fn developer_rustup_home() -> Option<PathBuf> {
    std::env::var_os("RUSTUP_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".rustup")))
}

/// The developer's real `CARGO_HOME`, as the outer `cargo test` was given it: no test may lock
/// or write it. Under a pooled outer run (`mmrc cargo test`, or the shim) `CARGO_HOME` is
/// the slot's link and `MMRC_CARGO_HOME_REAL` the real one.
pub fn developer_cargo_home() -> Option<PathBuf> {
    std::env::var_os("MMRC_CARGO_HOME_REAL")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("CARGO_HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")))
}

/// What [`scrub`] sets: [`SCRUB_SET`], the default `HOME` and `CARGO_HOME`, the developer's
/// `RUSTUP_HOME` and `CARGO_HOME`, the temp roots, and this process as the one a daemon
/// started under it ends with (`MMRC_TEST_PARENT`).
fn scrub_set() -> Vec<(OsString, OsString)> {
    let mut v: Vec<(OsString, OsString)> = SCRUB_SET
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    v.push(("HOME".into(), test_default_home().into()));
    v.push(("CARGO_HOME".into(), test_cargo_home().into()));
    v.push(("MMRC_TEST_ROOTS".into(), test_roots()));
    // A daemon started under it, by the harness or a wrapper's autostart, ends with this
    // process.
    v.push((
        "MMRC_TEST_PARENT".into(),
        std::process::id().to_string().into(),
    ));
    if let Some(r) = developer_rustup_home() {
        v.push(("RUSTUP_HOME".into(), r.into()));
    }
    if let Some(h) = developer_cargo_home() {
        v.push(("MMRC_TEST_REAL_CARGO_HOME".into(), h.into()));
    }
    v
}

/// Constant part of what [`scrub`] sets. Daemons see 1 TiB of memory free (`MMRC_TEST_MEM`) and
/// as much on every volume (`MMRC_TEST_FREE_BYTES`), whatever this machine has now: tests admit
/// by tokens alone, and stores keep what they hold, unless they set either themselves.
const SCRUB_SET: [(&str, &str); 5] = [
    ("CARGO_INCREMENTAL", "0"),
    ("CARGO_TERM_COLOR", "never"),
    ("CARGO_TERM_PROGRESS_WHEN", "never"),
    ("MMRC_TEST_MEM", PLENTY_OF_MEMORY),
    ("MMRC_TEST_FREE_BYTES", "1099511627776"),
];

/// `MMRC_TEST_MEM` for 1 TiB available of 1 TiB, normal pressure.
pub const PLENTY_OF_MEMORY: &str = "1099511627776,1099511627776,normal";

/// Whether [`scrub`] drops variable `k`.
pub fn scrubbed(k: &OsStr) -> bool {
    let k = k.to_string_lossy();
    k.starts_with("CARGO")
        || k.starts_with("RUSTC")
        || k.starts_with("MMRC")
        || k.starts_with("__CARGO")
        // A git command or hook that runs the tests sets `GIT_DIR` and the like, which win over
        // the dir a test's git runs in.
        || k.starts_with("GIT_")
        || matches!(
            &*k,
            "RUSTFLAGS"
                | "RUSTDOCFLAGS"
                | "MAKEFLAGS"
                | "MFLAGS"
                | "OUT_DIR"
                // mmrc's runner sets it on the outer test binary: here it would pass for the
                // user's own and win over the inner mmrc's share.
                | "RUST_TEST_THREADS"
                | "XDG_CONFIG_HOME"
                | "XDG_CACHE_HOME"
                | "XDG_DATA_HOME"
                | "XDG_STATE_HOME"
                | "ZDOTDIR"
        )
        || (cfg!(windows) && matches!(&*k, "APPDATA" | "LOCALAPPDATA"))
}

/// Our environment as [`scrub`] leaves it, as a whole environment for a [`Spec`].
pub fn scrubbed_env() -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = (std::env::vars_os())
        .filter(|(k, _)| !scrubbed(k))
        .collect();
    for (k, v) in scrub_set() {
        set_env(&mut env, k, v);
    }
    env
}

/// Set `k` = `v` in the whole environment `env`.
pub fn set_env(env: &mut Vec<(OsString, OsString)>, k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) {
    let k = k.as_ref();
    env.retain(|(have, _)| have != k);
    env.push((k.to_owned(), v.as_ref().to_owned()));
}

/// Start a long-lived process (a daemon) with `spec`, stdin null and stdout and stderr to
/// `log`, through [`spawn_long_lived`]: it gets those, `keep`, and no other descriptor, never
/// the output pipe of a command another test thread runs.
pub fn spawn_logged(spec: &Spec, log: std::fs::File, keep: &[(RawFd, RawFd)]) -> LongChild {
    assert_isolated(&spec.env, &spec.program.display().to_string());
    let out = OwnedIo::from(log.try_clone().unwrap());
    spawn_long_lived(
        spec,
        [Io::Null, Io::Fd(out), Io::Fd(log.into())],
        keep,
        false,
    )
    .unwrap_or_else(|e| panic!("spawning {}: {e}", spec.program.display()))
}

/// Give `c` the test `HOME` `home`, so no mmrc it runs (or daemon it autostarts) sees the
/// developer's service install or `~/.config/mmrc/config.toml`. `CARGO_HOME` is
/// `<home>/.cargo` (never the developer's; the fixture has only path dependencies);
/// `RUSTUP_HOME` stays pinned to the real one, so toolchains still resolve.
pub fn test_home<'a>(c: &'a mut Command, home: &Path) -> &'a mut Command {
    if let Some(v) = developer_rustup_home() {
        c.env("RUSTUP_HOME", v);
    }
    c.env("CARGO_HOME", home.join(".cargo")).env("HOME", home)
}

/// The config file an mmrc with `HOME` = `home` reads when nothing else names one:
/// `<home>/.config/mmrc/config.toml`, or on Windows `<home>\AppData\Roaming\mmrc\config.toml`
/// ([`scrub`] drops `APPDATA`).
pub fn config_in(home: &Path) -> PathBuf {
    mmrc::config::config_path(&|k| (k == "HOME").then(|| home.as_os_str().to_owned()))
}

/// [`config_in`] `home`, holding `text` (its dir made).
pub fn write_config_in(home: &Path, text: &str) -> PathBuf {
    let file = config_in(home);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, text).unwrap();
    file
}

/// `mmrc <args>` for state dir `dir` (also its `HOME`, as for [`start_daemon`]).
pub fn rf(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(BIN);
    scrub(&mut c);
    test_home(&mut c, dir);
    c.args(args).env("MMRC_DIR", dir).current_dir(dir);
    c
}

/// Plain `cargo <args>` in `ws` with target dir `target`: no mmrc, bypassed on purpose
/// (`MMRC_DISABLE=1`), so no daemon counts its compiles as run outside mmrc.
pub fn plain_cargo(ws: &Path, target: &Path, args: &[&str]) -> Command {
    let mut c = plain_cargo_at(Path::new("cargo"), ws, target, args);
    c.env("MMRC_DISABLE", "1");
    c
}

/// [`plain_cargo`] with the cargo at `cargo`.
pub fn plain_cargo_at(cargo: &Path, ws: &Path, target: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(cargo);
    scrub(&mut c);
    c.args(args)
        .current_dir(ws)
        .env("CARGO_HOME", target.with_extension("cargo-home"))
        .env("CARGO_TARGET_DIR", target)
        .env("RUSTC_WRAPPER", "");
    c
}

/// `cargo <args>` through mmrc (daemon state dir `dir`, also the test `HOME`; no
/// autostart).
pub fn cargo(ws: &Path, target: &Path, dir: &Path, args: &[&str]) -> Command {
    cargo_at(Path::new("cargo"), ws, target, dir, args)
}

/// [`cargo`] with the cargo at `cargo`.
pub fn cargo_at(cargo: &Path, ws: &Path, target: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = plain_cargo_at(cargo, ws, target, args);
    test_home(&mut c, dir);
    c.env("RUSTC_WRAPPER", BIN)
        .env("MMRC_DIR", dir)
        .env("MMRC_AUTOSTART", "0");
    c
}

/// A spawned process whose stdout/stderr are being collected. It leads a session of its own,
/// so everything it starts (a cargo's rustcs, wrappers and build scripts) is in its process
/// group: dropped while it still runs (a test that failed), the group is killed and the
/// process reaped.
pub struct Running {
    pub what: String,
    pub child: LongChild,
    pub out: Option<JoinHandle<Vec<u8>>>,
    pub err: Option<JoinHandle<Vec<u8>>>,
}

/// `cmd` as a [`Spec`]: its program, arguments and directory, and our environment with its
/// changes. (`Command` can't say whether `env_clear` was called: no command given to
/// [`spawn`] calls it.)
pub fn spec_of(cmd: &Command) -> Spec {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => set_env(&mut env, k, v),
            None => env.retain(|(have, _)| have != k),
        }
    }
    Spec {
        program: PathBuf::from(cmd.get_program()),
        args: cmd.get_args().map(OsString::from).collect(),
        env,
        cwd: cmd.get_current_dir().map(Path::to_path_buf),
    }
}

/// Run `cmd` (stdin null) collecting its output. Through [`spawn_long_lived`]: a
/// cargo run lasts up to [`PATIENCE`] while other test threads run commands of their own, so
/// it must not hold one of their output pipes.
pub fn spawn(cmd: &mut Command, what: &str) -> Running {
    let spec = spec_of(cmd);
    assert_isolated(&spec.env, what);
    let mut child = spawn_long_lived(&spec, [Io::Null, Io::Pipe, Io::Pipe], &[], true)
        .unwrap_or_else(|e| panic!("{what}: spawn: {e}"));
    let pump = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = r.read_to_end(&mut v);
            v
        })
    };
    let out = pump(Box::new(child.stdout.take().unwrap()));
    let err = pump(Box::new(child.stderr.take().unwrap()));
    Running {
        what: what.to_string(),
        child,
        out: Some(out),
        err: Some(err),
    }
}

impl Running {
    pub fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn wait(mut self) -> Output {
        let deadline = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(st) = self.child.try_wait().unwrap() {
                break st;
            }
            if Instant::now() > deadline {
                // The whole group: a straggler holding the stderr pipe would hang the join.
                kill_tree(&mut self.child);
                let err = self.err.take().unwrap().join().unwrap();
                panic!(
                    "{}: timed out after {PATIENCE:?}\n{}",
                    self.what,
                    String::from_utf8_lossy(&err)
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        Output {
            status,
            stdout: self.out.take().unwrap().join().unwrap(),
            stderr: self.err.take().unwrap().join().unwrap(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        kill_tree(&mut self.child);
    }
}

/// Unless `child` has exited: SIGKILL its process group if it leads one (everything it
/// started and did not move to a group of its own), else `child` alone, and reap it. The
/// group check and the kill happen while `child` is not reaped, so its pid (and the group
/// named by it) can be no one else's. Windows: `child` and every process descended from it.
pub fn kill_tree(child: &mut LongChild) {
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    let pid = child.pid;
    #[cfg(windows)]
    {
        kill_descendants(pid);
        let _ = child.kill();
    }
    #[cfg(unix)]
    // SAFETY: `pid` is our child, not reaped (checked just above); getpgid and kill have no
    // memory effects. SIGCONT: a stopped (SIGSTOP) member dies of SIGKILL all the same, but
    // for good measure.
    unsafe {
        if libc::getpgid(pid) == pid && libc::getpgrp() != pid {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(-pid, libc::SIGCONT);
        } else {
            libc::kill(pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGCONT);
        }
    }
    let _ = child.wait();
}

/// End every live process descended from `pid` (Windows), children before their parents'
/// siblings are listed again.
#[cfg(windows)]
pub fn kill_descendants(pid: Pid) {
    for _ in 0..3 {
        let kids = mmrc::sys::children(pid);
        if kids.is_empty() {
            return;
        }
        for k in kids {
            kill_descendants(k);
            let _ = mmrc::sys::kill(k);
        }
    }
}

/// Make the gate `go` a test hook's process waits on ([`mmrc::daemon::hooks::wait_go`]): a
/// FIFO on Unix; on Windows nothing until [`open_go`] makes the file.
pub fn make_go(go: &Path) {
    #[cfg(unix)]
    {
        let c = std::ffi::CString::new(go.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(
            unsafe { libc::mkfifo(c.as_ptr(), 0o600) },
            0,
            "mkfifo {go:?}"
        );
    }
    #[cfg(windows)]
    let _ = go;
}

/// Let every process waiting on the gate `go`, now and later, go on: the FIFO opened for
/// reading and writing (kept open while the returned file is), or on Windows the file made.
pub fn open_go(go: &Path) -> std::fs::File {
    #[cfg(unix)]
    let f = std::fs::File::options().read(true).write(true).open(go);
    #[cfg(windows)]
    let f = std::fs::File::create(go);
    f.unwrap()
}

/// Set the access and modification times of `p` (a file or a dir) to `ago` before now.
pub fn age(p: &Path, ago: Duration) {
    let t = std::time::SystemTime::now() - ago;
    #[cfg(unix)]
    let f = std::fs::File::open(p);
    #[cfg(windows)]
    let f = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        std::fs::File::options()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(p)
    };
    let times = std::fs::FileTimes::new().set_accessed(t).set_modified(t);
    f.unwrap().set_times(times).unwrap();
}

/// `p` and every dir under it modified `ago` before now.
pub fn age_tree(p: &Path, ago: Duration) {
    for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
        if e.file_type().unwrap().is_dir() {
            age_tree(&e.path(), ago);
        }
    }
    age(p, ago);
}

/// End process `pid` at once: SIGKILL (and SIGCONT, for a stopped one) on Unix,
/// `TerminateProcess` on Windows. False if it could not be signalled.
pub fn kill_pid(pid: Pid) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill has no memory effects; the caller names a process of its own.
        unsafe {
            let r = libc::kill(pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGCONT);
            r == 0
        }
    }
    #[cfg(windows)]
    {
        mmrc::sys::kill(pid).is_ok()
    }
}

/// Whether a process holds `<dir>/daemon.lock` (a daemon runs for the state dir): our own
/// non-blocking exclusive lock on it fails.
pub fn daemon_lock_held(dir: &Path) -> bool {
    match std::fs::File::open(dir.join("daemon.lock")) {
        Ok(f) => mmrc::sys::flock_rc(&f, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB) != 0,
        Err(_) => false,
    }
}

/// A [`LongChild`] killed with its process group ([`kill_tree`]) when dropped, unless it has
/// exited: a test that fails leaves nothing of it running.
pub struct KillOnDrop(pub LongChild);

impl std::ops::Deref for KillOnDrop {
    type Target = LongChild;
    fn deref(&self) -> &LongChild {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut LongChild {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        kill_tree(&mut self.0);
    }
}

/// A command that runs for about `secs` seconds and prints nothing: `sleep` on Unix; on
/// Windows, which has no `sleep` program, `ping` of the loopback address once a second.
pub fn sleeper(secs: u64) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("ping");
        c.args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
            .stdout(std::process::Stdio::null());
        c
    } else {
        let mut c = Command::new("sleep");
        c.arg(secs.to_string());
        c
    }
}

pub fn run(cmd: &mut Command, what: &str) -> Output {
    spawn(cmd, what).wait()
}

/// The SHA-256 of `data` in lowercase hex (a registry index's `cksum`), computed here: `shasum`
/// and `sha256sum` are each missing on some systems.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn check(o: Output, what: &str) -> Output {
    assert!(
        o.status.success(),
        "{what} failed ({}):\n--- stdout\n{}\n--- stderr\n{}",
        o.status,
        text(&o.stdout),
        text(&o.stderr)
    );
    o
}

pub fn ok(cmd: &mut Command, what: &str) -> Output {
    check(run(cmd, what), what)
}

/// `git` in `dir`, with no user or system config. On Windows an `add` or a `commit` refused a
/// file it had just written (a virus scanner has it open) runs again.
pub fn git(dir: &Path, args: &[&str]) {
    let mut c = Command::new("git");
    scrub(&mut c);
    c.args([
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "-c",
        "init.defaultBranch=main",
    ])
    .args(args)
    .current_dir(dir)
    .env("GIT_CONFIG_NOSYSTEM", "1")
    .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let what = format!("git {args:?}");
    let mut o = run(&mut c, &what);
    for _ in 0..5 {
        let refused = cfg!(windows) && text(&o.stderr).contains("Permission denied");
        if o.status.success() || !["add", "commit"].contains(&args[0]) || !refused {
            break;
        }
        o = run(&mut c, &what);
    }
    check(o, &what);
}

/// A daemon started by a test; killed when dropped.
pub struct Daemon {
    pub dir: PathBuf,
    pub child: Option<LongChild>,
}

/// Start `mmrc daemon` for state dir `dir`, as the wrapper's autostart does: see
/// [`start_daemon_from`].
pub fn start_daemon(dir: &Path) -> Daemon {
    // The daemon reads `~/.config/mmrc/config.toml`: give it none, so every test runs with
    // the defaults (machine-wide jobserver on, one slot per CPU).
    start_daemon_from(Path::new(BIN), dir, &dir.join("daemon.sock"), dir)
}

/// Start `<bin> daemon` for state dir `dir` on `socket`, with `HOME` = `home`, as the wrapper's
/// autostart does: take `<dir>/daemon.lock` and bind the socket here, and hand both to the
/// daemon (`MMRC_LOCK_FD`, `MMRC_LISTEN_FD`). Connections queue in the backlog until
/// it accepts them, so there is nothing to wait for. Spawned through [`spawn_logged`].
/// Windows, where a child is handed no descriptors: the daemon takes the lock and binds the
/// socket itself, and this returns once the socket takes connections (or the daemon exited).
pub fn start_daemon_from(bin: &Path, dir: &Path, socket: &Path, home: &Path) -> Daemon {
    start_daemon_with(bin, dir, socket, home, &[])
}

/// The binary a test's daemon with state dir `dir` runs for `bin`: a hard link of its own, so
/// that another `cargo test` in the same target dir, which puts [`BIN`] in place again, is no
/// upgrade to it: it would hand over to a new daemon in the middle of the test, and that one
/// starts with counters and slots of its own. `bin` itself where no link can be made. (On
/// Windows no one replaces a binary that runs.)
#[cfg(unix)]
fn own_link(bin: &Path, dir: &Path) -> PathBuf {
    let own = dir.join("test-daemon").join("mmrc");
    if bin != Path::new(BIN) {
        return bin.to_path_buf();
    }
    let _ = std::fs::create_dir_all(own.parent().unwrap());
    let _ = std::fs::remove_file(&own);
    match std::fs::hard_link(bin, &own) {
        Ok(()) => own,
        Err(_) => bin.to_path_buf(),
    }
}

/// [`start_daemon_from`], with `extra` set in the daemon's environment.
pub fn start_daemon_with(
    bin: &Path,
    dir: &Path,
    socket: &Path,
    home: &Path,
    extra: &[(&str, &OsStr)],
) -> Daemon {
    #[cfg(windows)]
    {
        assert!(
            !daemon_lock_held(dir),
            "daemon.lock is held: another daemon runs on {dir:?}"
        );
        let _ = std::fs::remove_file(socket);
        let log = std::fs::File::create(dir.join("test-daemon.log")).unwrap();
        let mut env = daemon_env(dir, socket, home);
        for (k, v) in extra {
            set_env(&mut env, k, v);
        }
        let spec = Spec {
            program: bin.to_path_buf(),
            args: vec!["daemon".into()],
            env,
            cwd: Some(dir.to_path_buf()),
        };
        let mut child = spawn_logged(&spec, log, &[]);
        let deadline = Instant::now() + DAEMON_PATIENCE;
        while UnixStream::connect(socket).is_err() {
            if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Daemon {
            dir: dir.to_path_buf(),
            child: Some(child),
        }
    }
    #[cfg(unix)]
    start_daemon_handed(&own_link(bin, dir), dir, socket, home, extra)
}

/// [`start_daemon_with`] on Unix: the lock and the bound socket handed to the daemon.
#[cfg(unix)]
fn start_daemon_handed(
    bin: &Path,
    dir: &Path,
    socket: &Path,
    home: &Path,
    extra: &[(&str, &OsStr)],
) -> Daemon {
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("daemon.lock"))
        .unwrap();
    // Wrappers' probes take it shared for an instant: `lock_exclusive` waits those out.
    assert!(
        mmrc::daemon::server::lock_exclusive(&lock).unwrap(),
        "daemon.lock is held: another daemon runs on {dir:?}"
    );
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).unwrap();
    let log = std::fs::File::create(dir.join("test-daemon.log")).unwrap();
    let mut env = daemon_env(dir, socket, home);
    set_env(&mut env, "MMRC_LISTEN_FD", "3");
    set_env(&mut env, "MMRC_LOCK_FD", "4");
    for (k, v) in extra {
        set_env(&mut env, k, v);
    }
    let spec = Spec {
        program: bin.to_path_buf(),
        args: vec!["daemon".into()],
        env,
        cwd: Some(dir.to_path_buf()),
    };
    let keep = [(listener.as_raw_fd(), 3), (lock.as_raw_fd(), 4)];
    let child = spawn_logged(&spec, log, &keep);
    Daemon {
        dir: dir.to_path_buf(),
        child: Some(child),
    }
}

/// The whole environment [`start_daemon_with`] gives a daemon of state dir `dir` on `socket`
/// with `HOME` = `home` (before its `extra` and descriptors): tests derive the daemon's
/// config file from this, so they write the file the daemon reads.
pub fn daemon_env(dir: &Path, socket: &Path, home: &Path) -> Vec<(OsString, OsString)> {
    let mut env = scrubbed_env();
    set_env(&mut env, "MMRC_DIR", dir);
    set_env(&mut env, "HOME", home);
    if socket != dir.join("daemon.sock") {
        set_env(&mut env, "MMRC_SOCKET", socket);
    }
    env
}

impl Daemon {
    pub fn socket(&self) -> PathBuf {
        self.dir.join("daemon.sock")
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("test-daemon.log")).unwrap_or_default()
    }

    /// The live daemon's counters ([`live_stats`]).
    pub fn stats(&self) -> Value {
        live_stats(&self.dir)
    }

    pub fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// `mmrc stop`, then wait for the process to exit.
    pub fn stop(&mut self) {
        ok(&mut rf(&self.dir, &["stop"]), "mmrc stop");
        if let Some(mut c) = self.child.take() {
            let deadline = Instant::now() + DAEMON_PATIENCE;
            while c.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    let _ = c.kill();
                    panic!("daemon did not exit after stop");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.kill();
    }
}

/// `mmrc stats` for state dir `dir` (`HOME` = `dir`), as a running daemon answers it.
/// With no daemon answering, `mmrc stats` prints the counters last saved in
/// `<dir>/stats.json` and exits 0 (a note on stderr): with those, every "nothing changed"
/// comparison would hold with the daemon dead, so that is a failure here.
pub fn live_stats(dir: &Path) -> Value {
    let o = ok(&mut rf(dir, &["stats"]), "mmrc stats");
    let err = text(&o.stderr);
    assert!(
        !err.contains("not running") && !err.contains("stats.json"),
        "mmrc stats: no daemon answers for {}, only saved counters:\n{err}",
        dir.display()
    );
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("stats is not JSON ({e}): {}", text(&o.stdout)))
}

pub fn n(v: &Value, name: &str) -> u64 {
    v[name]
        .as_u64()
        .unwrap_or_else(|| panic!("stats has no counter {name}: {v}"))
}

/// Units rustc actually ran for.
pub fn compiled(v: &Value) -> u64 {
    [
        "local_cached",
        "local_uncached",
        "passthrough",
        "follower_reruns",
    ]
    .iter()
    .map(|c| n(v, c))
    .sum()
}

pub fn delta(after: &Value, before: &Value, name: &str) -> u64 {
    n(after, name) - n(before, name)
}

pub fn compiled_delta(after: &Value, before: &Value) -> u64 {
    compiled(after) - compiled(before)
}

/// First file under `dir` whose name matches (cargo 1.100 puts each unit's outputs in
/// `<profile>/build/<pkg>/<hash>/out`).
pub fn find_file(dir: &Path, want: &dyn Fn(&str) -> bool) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if e.file_type().ok()?.is_dir() {
            if let Some(f) = find_file(&p, want) {
                return Some(f);
            }
        } else if want(&e.file_name().to_string_lossy()) {
            return Some(p);
        }
    }
    None
}

pub fn run_bin(target: &Path, name: &str) -> String {
    let o = ok(
        Command::new(target.join("debug").join(name)).current_dir("/"),
        name,
    );
    text(&o.stdout)
}

pub const APP_OUTPUT_V1: &str =
    "Widget #7: hello from shared data v1 | gen=42 (generated at build time) | ext=5\n";

/// A daemon restarted whenever it exits, as launchd's `KeepAlive` restarts the service: `<bin>
/// daemon` for state dir `dir` with `HOME` = `dir`, binding `<dir>/daemon.sock` itself under
/// `daemon.lock`, plus `env`. Its output is appended to `<dir>/test-daemon.log`. Dropping it
/// kills the daemon running then and restarts no other.
pub struct Supervised {
    pub dir: PathBuf,
    inner: std::sync::Arc<SupervisedInner>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct SupervisedInner {
    /// The running daemon's pid (`None` between a death and the next start).
    pid: std::sync::Mutex<Option<Pid>>,
    /// Daemons started so far.
    starts: std::sync::atomic::AtomicU32,
    stop: std::sync::atomic::AtomicBool,
    /// No more restarts after the current daemon exits.
    no_restart: std::sync::atomic::AtomicBool,
}

impl Supervised {
    pub fn start(bin: &Path, dir: &Path, env: &[(&str, &str)]) -> Supervised {
        use std::sync::atomic::Ordering;
        let inner = std::sync::Arc::new(SupervisedInner::default());
        let mut whole = scrubbed_env();
        set_env(&mut whole, "MMRC_DIR", dir);
        set_env(&mut whole, "HOME", dir);
        for (k, v) in env {
            set_env(&mut whole, k, v);
        }
        let spec = Spec {
            program: bin.to_path_buf(),
            args: vec!["daemon".into()],
            env: whole,
            cwd: Some(dir.to_path_buf()),
        };
        let log = dir.join("test-daemon.log");
        let (i, d) = (inner.clone(), dir.to_path_buf());
        let thread = std::thread::spawn(move || {
            while !i.stop.load(Ordering::SeqCst) {
                let f = std::fs::File::options()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap();
                let mut child = spawn_logged(&spec, f, &[]);
                {
                    // `Drop` sets `stop`, then kills the pid it finds under
                    // this lock. A `Drop` that ran after the loop's `stop` check, before this
                    // publish, found none: end this daemon here, or the wait below never
                    // returns and neither does `Drop`'s join.
                    let mut pid = i.pid.lock().unwrap();
                    if i.stop.load(Ordering::SeqCst) {
                        drop(pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    *pid = Some(child.pid);
                }
                i.starts.fetch_add(1, Ordering::SeqCst);
                // Seen exited but left unreaped while the pid is cleared, so `signal` and
                // `Drop`, which check it under the lock, never signal a reaped pid (by then
                // possibly another process's).
                wait_exited(child.pid);
                *i.pid.lock().unwrap() = None;
                let _ = child.wait();
                if i.no_restart.load(Ordering::SeqCst) {
                    break;
                }
            }
            let _ = d;
        });
        Supervised {
            dir: dir.to_path_buf(),
            inner,
            thread: Some(thread),
        }
    }

    /// The running daemon's pid.
    pub fn pid(&self) -> Option<Pid> {
        *self.inner.pid.lock().unwrap()
    }

    /// Daemons started so far.
    pub fn starts(&self) -> u32 {
        self.inner.starts.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `f` on the running daemon's pid; false if none runs.
    fn with_pid(&self, f: impl FnOnce(Pid) -> bool) -> bool {
        // Our child, not yet reaped: the supervisor clears it under this lock before it reaps.
        self.inner.pid.lock().unwrap().is_some_and(f)
    }

    /// Ask the running daemon to end, as its service manager does (SIGTERM; on Windows its
    /// termination event); false if none runs.
    pub fn terminate(&self) -> bool {
        self.with_pid(|p| mmrc::sys::terminate(p).is_ok())
    }

    /// End the running daemon at once; false if none runs.
    pub fn kill(&self) -> bool {
        self.with_pid(kill_pid)
    }

    /// Stop the running daemon where it is ([`super::procs::pause`]); false if none runs.
    pub fn pause(&self) -> bool {
        self.with_pid(super::procs::pause)
    }

    /// Let the [`Supervised::pause`]d daemon run again; false if none runs.
    pub fn resume(&self) -> bool {
        self.with_pid(|p| {
            super::procs::resume(p);
            true
        })
    }

    /// Don't restart the daemon once it exits.
    pub fn no_restart(&self) {
        self.inner
            .no_restart
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.no_restart.store(true, Ordering::SeqCst);
        {
            let pid = self.inner.pid.lock().unwrap();
            if let Some(p) = *pid {
                // SIGKILL ends a stopped (SIGSTOP) daemon too; SIGCONT is for good measure.
                // Not reaped yet, as in `signal`.
                kill_pid(p);
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Leave a socket file at `path` that nobody listens on (as a daemon killed with SIGKILL
/// does): bind a listener, drop it, and wait until connecting is refused. On macOS a child
/// another test thread forks between socket(2) and the `FIOCLEX` std sets after it keeps the
/// listener until that child exits, and connections queue on it meanwhile.
pub fn stale_socket(path: &Path) {
    drop(UnixListener::bind(path).unwrap());
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while UnixStream::connect(path).is_ok() {
        assert!(
            Instant::now() < deadline,
            "the dropped listener on {} still accepts",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until our child `pid` has exited, leaving it unreaped (`WNOWAIT`): its pid stays
/// ours until it is reaped. Windows: the [`LongChild`]'s open handle keeps the pid ours.
#[cfg(windows)]
pub fn wait_exited(pid: Pid) {
    let _ = mmrc::sys::wait_pid(pid);
}

/// Wait until our child `pid` has exited, leaving it unreaped (`WNOWAIT`): its pid stays
/// ours until it is reaped.
///
/// macOS's `waitid` also reports a stopped child (SIGSTOP, `CLD_STOPPED`) under `WEXITED`
/// alone, and at once on every call while it stays stopped. Taking that for an exit left the
/// daemon's pid cleared while it lived: `signal(SIGCONT)` then failed and `Drop`'s SIGKILL was
/// never sent, so the reap blocked for good on a daemon stopped forever. Only an exit counts
/// here; while the child is stopped we look again shortly.
#[cfg(unix)]
pub fn wait_exited(pid: Pid) {
    // CLD_EXITED, CLD_KILLED, CLD_DUMPED: the same values on macOS and Linux (`libc` names
    // them only for Linux).
    const EXITED: [libc::c_int; 3] = [1, 2, 3];
    loop {
        // SAFETY: an all-zero siginfo_t is valid; waitid writes it and nothing else.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` outlives the call.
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
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// End `pid` if it still runs (Windows: a pid named by no open handle may be reused; the
/// tests' daemons outlive this check by far).
#[cfg(windows)]
pub fn kill_if_unreaped(pid: Pid) {
    if mmrc::sys::alive(pid) {
        let _ = mmrc::sys::kill(pid);
    }
}

/// SIGKILL (and SIGCONT) `pid` if it is a child of ours not yet reaped, alive or not: once
/// reaped (by whoever holds its [`LongChild`]) the number may be anyone's, and it is left
/// alone. For a test's cleanup, when no other thread is reaping it.
#[cfg(unix)]
pub fn kill_if_unreaped(pid: Pid) {
    // SAFETY: an all-zero siginfo_t is valid; waitid writes it and nothing else.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` outlives the call. WNOHANG|WNOWAIT: it neither blocks nor reaps; it
    // succeeds only for a child of ours not reaped yet.
    let ours = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    } == 0;
    if ours {
        // SAFETY: our unreaped child, so the pid is its.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGCONT);
        }
    }
}

/// A `mmrc status --json` of the daemon of state dir `dir` (`HOME` = `dir`); `None` if it
/// does not answer.
pub fn status_json(dir: &Path) -> Option<Value> {
    let o = run(&mut rf(dir, &["status", "--json"]), "mmrc status");
    if !o.status.success() {
        return None;
    }
    serde_json::from_slice(&o.stdout).ok()
}

/// A fake `launchctl` (and `systemd-run`) at `<dir>/launchctl`, for `MMRC_TEST_LAUNCHCTL`:
/// it appends its argv to `<dir>/launchctl.log`; then, if `<dir>/launchctl.fail` exists, it
/// exits 1. `print <service>` exits 0 (the on-demand job is loaded) if `<dir>/launchctl.loaded`
/// exists, else the code in `<dir>/launchctl.print-code` (112: no such domain), else 113 (not
/// loaded). While `<dir>/launchctl.loaded` exists, `bootstrap` exits 37 (already loaded) and
/// starts nothing; `bootout` removes it and exits 0. With `<dir>/launchctl.noop` it exits 0
/// having started nothing (a daemon that never comes up). Else it runs `mmrc
/// __test-launchctl` with its arguments, which starts the job's daemon detached (through
/// `spawn_long_lived`), with the job's environment and log. The daemon binds the socket
/// itself, under `daemon.lock`.
#[cfg(unix)]
pub fn fake_launchctl(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("launchctl");
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "'\\''"));
    let made = write_once(
        &p,
        &format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in \"print gui/\"*/*) ;; \"print gui/\"*) [ -e {nogui} ] && exit 112; exit 0 ;; esac\n\
             printf '%s\\n' \"$*\" >> {log}\n\
             [ -e {fail} ] && exit 1\n\
             if [ \"$1\" = print ]; then [ -e {loaded} ] && exit 0; \
             [ -e {code} ] && exit \"$(cat {code})\"; exit 113; fi\n\
             if [ \"$1\" = bootout ]; then rm -f {loaded}; exit 0; fi\n\
             if [ \"$1\" = bootstrap ] && [ -e {loaded} ]; then exit 37; fi\n\
             [ -e {noop} ] && exit 0\n\
             exec {bin} __test-launchctl \"$@\"\n",
            log = q(&dir.join("launchctl.log")),
            fail = q(&dir.join("launchctl.fail")),
            loaded = q(&dir.join("launchctl.loaded")),
            // No GUI login session: launchd has no `gui/<uid>` domain (112). Asking for the
            // domain is not logged.
            nogui = q(&dir.join("launchctl.no-gui")),
            code = q(&dir.join("launchctl.print-code")),
            noop = q(&dir.join("launchctl.noop")),
            bin = q(Path::new(BIN)),
        ),
    );
    if made {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    p
}

/// The fake service manager at `<dir>\launchctl.cmd` for `MMRC_TEST_LAUNCHCTL` on Windows,
/// where it stands for `schtasks`: it appends its arguments to `<dir>\launchctl.log`; then,
/// if `<dir>\launchctl.fail` exists, it exits 1. `/Query` exits 0 (the task is there) if
/// `<dir>\launchctl.loaded` exists, else 1. With `<dir>\launchctl.noop` it exits 0 having
/// started nothing. Else it runs `mmrc __test-launchctl` with its arguments, which starts a
/// `/Create`d task's program detached.
#[cfg(windows)]
pub fn fake_launchctl(dir: &Path) -> PathBuf {
    let p = dir.join("launchctl.cmd");
    let q = |p: &Path| format!("\"{}\"", p.display());
    write_once(
        &p,
        &format!(
            "@echo off\r\n\
             >>{log} echo(%*\r\n\
             if exist {fail} exit /b 1\r\n\
             if /i \"%~1\"==\"/Query\" (if exist {loaded} (exit /b 0) else (exit /b 1))\r\n\
             if exist {noop} exit /b 0\r\n\
             {bin} __test-launchctl %*\r\n",
            log = q(&dir.join("launchctl.log")),
            fail = q(&dir.join("launchctl.fail")),
            loaded = q(&dir.join("launchctl.loaded")),
            noop = q(&dir.join("launchctl.noop")),
            bin = q(Path::new(BIN)),
        ),
    );
    p
}

/// Write `text` to `p` unless that is what it holds; whether it was written. A script that runs
/// already must not be cut short to be written again: what starts it then runs an empty one.
fn write_once(p: &Path, text: &str) -> bool {
    if std::fs::read_to_string(p).is_ok_and(|t| t == text) {
        return false;
    }
    std::fs::write(p, text).unwrap();
    true
}

/// The calls [`fake_launchctl`] in `dir` received, one argv (space-joined) per line.
pub fn launchctl_calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("launchctl.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}
