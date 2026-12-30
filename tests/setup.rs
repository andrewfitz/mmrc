//! `mmrc setup` and the toolchain installs a daemon makes for a member, against fake `brew`,
//! `rustup`, `cargo` and login shells (`common::fakes`), on this machine and a loopback peer
//! in one farm with it. Both sides run with a temp `HOME` and the service dry run: nothing real
//! is installed, and no real profile is edited.
//!
//! On Windows the fakes are `.exe` stand-ins (`common::fakes`), and the user's `PATH`, the Run
//! value of the tray icon and the firewall are files the test names (`MMRC_TEST_USER_PATH`,
//! `MMRC_TEST_RUN_KEY`, `MMRC_TEST_FIREWALL`): nothing touches the registry or the firewall.
//! Homebrew, login shells and their profiles, and kernel limits have no Windows counterpart:
//! those tests are Unix only.

use crate::common;

use common::fakes::Fakes;
use common::harness::{BIN, DAEMON_PATIENCE, spawn_logged, text};
#[cfg(unix)]
use common::loopback::write_script;
use common::loopback::{PeerWorld, free_port, link_from};
use mmrc::net::identity::node_of;
use mmrc::spawn::{LongChild, Spec};
use mmrc::sys::net::UnixStream;
use mmrc::toolchain::{Toolchain, ToolchainCache};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The peer's member name.
const PEER: &str = "peer";

/// `name` as a program's file name on this OS (`name.exe` on Windows).
fn exe(name: &str) -> String {
    mmrc::sys::fs::exe_name(name)
}

/// `base` joined with each `/`-separated part of `rel`: on Windows, a path whose text has one
/// kind of separator, as mmrc prints it.
fn under(base: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(base.to_path_buf(), |p, part| p.join(part))
}

/// `s` as mmrc writes a string into a TOML file.
fn tq(s: impl std::fmt::Display) -> String {
    toml_edit::Value::from(s.to_string())
        .to_string()
        .trim()
        .to_string()
}

/// Whether `link` runs `target` as setup links it: a symlink to it; on Windows a hard link to
/// it or a copy of it.
fn links_to(link: &Path, target: &Path) -> bool {
    if cfg!(windows) {
        return std::fs::symlink_metadata(link).is_ok_and(|m| m.is_file())
            && mmrc::sys::fs::same_program(link, target);
    }
    std::fs::read_link(link).is_ok_and(|t| t == target)
}

/// A link at `link` to dir `target`: a symlink; on Windows a directory junction.
fn dir_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        let o = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link.to_string_lossy().replace('/', "\\"))
            .arg(target.to_string_lossy().replace('/', "\\"))
            .output()
            .unwrap();
        assert!(o.status.success(), "mklink /J: {}", text(&o.stderr));
    }
}

/// The real toolchain the tests clone: its sysroot, release and host.
struct Real {
    sysroot: PathBuf,
    release: String,
    host: String,
    commit: String,
}

fn real() -> &'static Real {
    static REAL: OnceLock<Real> = OnceLock::new();
    REAL.get_or_init(|| {
        let out = |args: &[&str]| {
            let o = Command::new("rustc").args(args).output().unwrap();
            assert!(o.status.success(), "rustc {args:?}");
            String::from_utf8(o.stdout).unwrap()
        };
        let vv = out(&["-vV"]);
        let field = |name: &str| {
            vv.lines()
                .find_map(|l| l.strip_prefix(name))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        Real {
            sysroot: PathBuf::from(out(&["--print", "sysroot"]).trim()),
            release: field("release:"),
            host: field("host:"),
            commit: field("commit-hash:"),
        }
    })
}

/// A copy of the real sysroot's `bin` and `lib`, made once in the target dir's temp dir (each
/// test copies it with [`clone_sysroot`]: cheap where the file system clones, or links, and
/// the temp dirs share its volume), named by the toolchain and where it lives. Making one for a
/// new toolchain removes the copies of earlier ones (each is hundreds of MB where the file
/// system can't clone).
fn shared_sysroot() -> &'static Path {
    static COPY: OnceLock<PathBuf> = OnceLock::new();
    COPY.get_or_init(|| {
        let r = real();
        let short = &r.commit[..r.commit.len().min(12)];
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let from = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            r.sysroot.hash(&mut h);
            h.finish()
        };
        let dir = base.join(format!(
            "mmrc-setup-sysroot-{}-{short}-{from:016x}",
            r.release
        ));
        // Whole only with its last file: a cache of the target dir may bring back part of one.
        let whole = dir.join("whole");
        if !whole.is_file() || !dir.join("bin").join(exe("rustc")).is_file() {
            let _ = std::fs::remove_dir_all(&dir);
            let tmp = base.join(format!("mmrc-setup-sysroot-tmp-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            for sub in ["bin", "lib"] {
                copy(&r.sysroot.join(sub), &tmp.join(sub));
            }
            std::fs::write(tmp.join("whole"), "").unwrap();
            if std::fs::rename(&tmp, &dir).is_err() {
                // Another test run made it meanwhile.
                let _ = std::fs::remove_dir_all(&tmp);
            }
            let name = dir.file_name().unwrap().to_owned();
            for e in std::fs::read_dir(&base).into_iter().flatten().flatten() {
                let n = e.file_name();
                if n != name
                    && n.to_str().is_some_and(|n| {
                        n.starts_with("mmrc-setup-sysroot-")
                            && !n.starts_with("mmrc-setup-sysroot-tmp-")
                    })
                {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        dir
    })
}

/// `cp -R src dst`, cloning files where the file system can.
fn copy(src: &Path, dst: &Path) {
    if cfg!(windows) && src.is_file() {
        std::fs::copy(src, dst).unwrap();
        return;
    }
    common::harness::clone_dir(src, dst);
}

/// A copy of the real sysroot at `dst`, made from the shared one: a clone, or on Linux hard
/// links where they share a file system (the tests only read a sysroot's files, and replace
/// `lib/rustlib/components`).
fn clone_sysroot(dst: &Path) {
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    common::harness::link_dir(shared_sysroot(), dst);
}

/// Where this machine's login rustc comes from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalRustc {
    /// `<tmp>/brew/Cellar/rust/<release>`, on the login PATH as `<tmp>/brew/bin/rustc`.
    #[cfg_attr(windows, allow(dead_code))]
    Homebrew,
    /// `<tmp>/home/.rustup/toolchains/<release>-<host>`, its `bin` on the login PATH.
    Rustup,
    /// None.
    Missing,
}

/// One test's machines: this one (`HOME` = `<tmp>/home`, state `<tmp>/state`, fakes
/// `<tmp>/lf`) and the peer `p` = `<tmp>/peer` (`home`, `state`, `brew`; fakes `<tmp>/pf`).
struct World {
    td: tempfile::TempDir,
    local: Fakes,
    peer: Fakes,
    /// The local toolchain's sysroot (every install of either side links it).
    sysroot: PathBuf,
    /// Windows: a dir first on setup's `PATH`.
    login_path: Option<PathBuf>,
}

impl World {
    fn new(kind: LocalRustc) -> World {
        let td = (tempfile::Builder::new().prefix("rfs"))
            .tempdir_in(common::scratch::temp_dir())
            .unwrap();
        let t = td.path();
        let r = real();
        let sysroot = match kind {
            LocalRustc::Homebrew => {
                let s = t.join("brew/Cellar/rust").join(&r.release);
                clone_sysroot(&s);
                std::fs::create_dir_all(t.join("brew/bin")).unwrap();
                mmrc::sys::fs::symlink(
                    format!("../Cellar/rust/{}/bin/rustc", r.release),
                    t.join("brew/bin/rustc"),
                )
                .unwrap();
                s
            }
            LocalRustc::Rustup => {
                let s = t
                    .join("home/.rustup/toolchains")
                    .join(format!("{}-{}", r.release, r.host));
                clone_sysroot(&s);
                s
            }
            LocalRustc::Missing => shared_sysroot().to_path_buf(),
        };
        if kind != LocalRustc::Missing {
            // rustup's record of the toolchain's components, the same on every machine.
            // Replaced, not written through: the copy may be read-only.
            let file = sysroot.join("lib/rustlib/components");
            let _ = std::fs::remove_file(&file);
            std::fs::write(&file, COMPONENTS.replace("{host}", &r.host)).unwrap();
        }
        for d in ["home", "state", "peer/home", "peer/state", "peer/brew"] {
            std::fs::create_dir_all(t.join(d)).unwrap();
        }
        let profile = match kind {
            LocalRustc::Homebrew => {
                format!("export PATH='{}':\"$PATH\"\n", t.join("brew/bin").display())
            }
            LocalRustc::Rustup => format!(
                "export PATH='{}':\"$PATH\"\n",
                sysroot.join("bin").display()
            ),
            LocalRustc::Missing => String::new(),
        };
        std::fs::write(t.join("home/.profile"), profile).unwrap();
        let local = Fakes::new(&t.join("lf"), &sysroot, Path::new(BIN));
        let peer = Fakes::new(&t.join("pf"), &sysroot, Path::new(BIN));
        #[cfg(unix)]
        if kind == LocalRustc::Homebrew {
            local.set_brew("rust", Some(&r.release), &r.release);
        }
        // Windows: rustup's toolchain is the default, as rustup's installer leaves it (its
        // proxies, once installed, in cargo's bin dir).
        if cfg!(windows) && kind == LocalRustc::Rustup {
            std::fs::write(
                t.join("home/.rustup/fake-default"),
                format!("{}-{}\n", r.release, r.host),
            )
            .unwrap();
        }
        World {
            td,
            local,
            peer,
            sysroot,
            login_path: None,
        }
    }

    /// This world with `dir` first on the `PATH` setup runs with (Windows: where a login
    /// profile would put it).
    #[cfg(windows)]
    fn with_login_path(mut self, dir: PathBuf) -> World {
        self.login_path = Some(dir);
        self
    }

    fn t(&self) -> &Path {
        self.td.path()
    }

    fn home(&self) -> PathBuf {
        self.t().join("home")
    }

    fn p(&self) -> PathBuf {
        self.t().join("peer")
    }

    fn config(&self) -> PathBuf {
        common::harness::config_in(&self.home())
    }

    /// `mmrc <args>` as this machine: only the test's environment, the fakes first on
    /// `PATH`, the service dry run.
    fn mmrc(&self, args: &[&str]) -> Command {
        self.mmrc_bin(Path::new(BIN), args)
    }

    /// [`World::mmrc`], running the mmrc binary at `bin`. The fake `sudo` and `sysctl`
    /// stand in for the real ones.
    fn mmrc_bin(&self, bin: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(bin);
        let path = match &self.login_path {
            Some(d) => format!("{};{}", d.display(), self.local.path()),
            None => self.local.path(),
        };
        c.env_clear()
            .args(args)
            .env("HOME", self.home())
            .env("PATH", path)
            .env("HOMEBREW_PREFIX", self.t().join("brew"))
            .env("RUSTUP_HOME", self.home().join(".rustup"))
            .env("MMRC_DIR", self.t().join("state"))
            .env("MMRC_TEST_SERVICE_DRY_RUN", "1")
            .env("MMRC_TEST_ROOTS", common::harness::test_roots())
            .env("MMRC_TEST_SUDO", self.local.dir.join("sudo"))
            .env("MMRC_TEST_SYSCTL", self.local.dir.join("sysctl"))
            // No desktop sessions on offer, unless a test puts one there.
            .env("XDG_DATA_DIRS", self.t().join("share"))
            .current_dir(self.home());
        #[cfg(unix)]
        c.env("SHELL", self.local.login_shell())
            .env("TMPDIR", std::env::temp_dir());
        windows_env(&mut c, &self.home(), self.t());
        c
    }

    /// The user's `PATH` as the registry would hold it (Windows; `MMRC_TEST_USER_PATH`).
    fn user_path(&self) -> String {
        std::fs::read_to_string(self.t().join("user-path")).unwrap_or_default()
    }

    /// The Run value that starts the tray icon at login (Windows; `MMRC_TEST_RUN_KEY`).
    fn run_value(&self) -> PathBuf {
        self.t().join("run-key")
    }

    /// A copy of the built mmrc at `<HOME>/.mmrc/bin/mmrc` (canonical), as an
    /// install puts it.
    fn installed_bin(&self) -> PathBuf {
        let dir = self.home().join(".mmrc/bin");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join(exe("mmrc"));
        if !bin.exists() {
            copy(Path::new(BIN), &bin);
        }
        canonical(&bin)
    }

    /// The local `$CARGO_HOME/config.toml` (`CARGO_HOME` unset: `<HOME>/.cargo`).
    fn cargo_config(&self) -> PathBuf {
        self.home().join(".cargo/config.toml")
    }

    /// The file setup has [`World::cargo_config`] include.
    fn cargo_include(&self) -> PathBuf {
        mmrc::cargo_config::include_file(&self.cargo_config())
    }

    /// Stock macOS limits of a typical laptop (somaxconn 128, maxproc 16000), in the fake
    /// `sysctl`.
    fn dev_limits(&self) {
        self.local.set_sysctl("kern.ipc.somaxconn", 128);
        self.local.set_sysctl("kern.maxproc", 16000);
        self.local.set_sysctl("kern.maxprocperuid", 10666);
    }

    /// `mmrc setup <args>`, answering every question with `answer` (`--yes` aside).
    fn setup(&self, args: &[&str], answer: &str) -> Output {
        let mut all = vec!["setup"];
        all.extend_from_slice(args);
        // Answers per question; with --yes or --dry-run there are none to give.
        if !args
            .iter()
            .any(|a| matches!(*a, "--yes" | "-y" | "--dry-run"))
        {
            all.push("--ask-each");
        }
        run(&mut self.mmrc(&all), &answer.repeat(40))
    }

    /// The local toolchain, as the daemon would hold it.
    fn local_toolchain(&self) -> Toolchain {
        let rustc = self.sysroot.join("bin").join(exe("rustc"));
        let env = [("HOME".to_string(), self.home().display().to_string())];
        (*ToolchainCache::new()
            .get(&[rustc], &env, Path::new("/"))
            .unwrap())
        .clone()
    }

    /// The rustc a machine's login shell runs (`home` is its `HOME`, `fakes` its fakes).
    #[cfg(unix)]
    fn login_rustc(&self, fakes: &Fakes, home: &Path, rustup_home: &Path) -> String {
        let o = Command::new(fakes.login_shell())
            .env_clear()
            .env("HOME", home)
            .env("RUSTUP_HOME", rustup_home)
            .env("PATH", fakes.path())
            .args(["-lc", "command -v rustc"])
            .output()
            .unwrap();
        text(&o.stdout).trim().to_string()
    }

    /// A daemon running as the peer (with the peer's environment), in one farm with this
    /// machine (whose daemon is not running); stopped when dropped.
    fn keep_peer_daemon(&self) -> Keeper {
        let p = self.p();
        common::harness::write_config_in(&p.join("home"), "farm_port = 0\n");
        PeerWorld::one_farm(&[(&self.t().join("state"), "this"), (&p.join("state"), PEER)]);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p.join("state/test-daemon.log"))
            .unwrap();
        let env = [
            ("HOME", p.join("home").into_os_string()),
            ("MMRC_DIR", p.join("state").into_os_string()),
            ("RUSTUP_HOME", p.join("home/.rustup").into_os_string()),
            ("HOMEBREW_PREFIX", p.join("brew").into_os_string()),
            ("PATH", self.peer.path().into()),
            ("MMRC_TEST_HOST", PEER.into()),
            ("MMRC_TEST_SERVICE_DRY_RUN", "1".into()),
            ("MMRC_TEST_ROOTS", common::harness::test_roots()),
        ];
        let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> =
            env.into_iter().map(|(k, v)| (k.into(), v)).collect();
        #[cfg(unix)]
        env.extend([
            ("SHELL".into(), self.peer.login_shell().into_os_string()),
            ("TMPDIR".into(), std::env::temp_dir().into_os_string()),
        ]);
        let mut c = Command::new(BIN);
        windows_env(&mut c, &p.join("home"), &p);
        env.extend(
            c.get_envs()
                .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned()))),
        );
        let spec = Spec {
            program: BIN.into(),
            args: vec!["daemon".into()],
            env,
            cwd: Some(p.join("home")),
        };
        // A long-lived child: through the helper.
        let mut child = spawn_logged(&spec, log, &[]);
        let sock = p.join("state/daemon.sock");
        let deadline = Instant::now() + DAEMON_PATIENCE;
        while UnixStream::connect(&sock).is_err() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "peer daemon exited early"
            );
            assert!(Instant::now() < deadline, "peer daemon never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        Keeper(child)
    }

    /// Ask the peer's daemon (see [`World::keep_peer_daemon`]) to install the local toolchain,
    /// as a member's daemon asks.
    fn ask_install(&self) -> Result<(), String> {
        use mmrc::remote::peers::SyncFail;
        let me = self.t().join("state");
        let link = link_from(&me, "this", &self.p().join("state"));
        let node = node_of(&PeerWorld::key_of(&me));
        mmrc::remote::install::request(&link, node, &self.local_toolchain()).map_err(|e| match e {
            SyncFail::Fix(fix) => fix,
            SyncFail::LocalOnly(l) => format!("{}: {}", l.text("this"), l.fix("this")),
        })
    }
}

/// `path` canonical, without Windows's `\\?\` prefix.
fn canonical(path: &Path) -> PathBuf {
    let p = path.canonicalize().unwrap();
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if !s.starts_with("UNC") => PathBuf::from(s),
        _ => p,
    }
}

/// On Windows, what every program needs from the system's environment, and `c`'s user dirs
/// and stand-ins under the test's dirs: `USERPROFILE` = `home`, `APPDATA` and `LOCALAPPDATA`
/// in it, and in `t` the user's `PATH` (`user-path`), the Run value (`run-key`) and the
/// firewall's rules (`firewall`). Elsewhere nothing.
fn windows_env(c: &mut Command, home: &Path, t: &Path) {
    if !cfg!(windows) {
        let _ = (c, home, t);
        return;
    }
    for k in [
        "SystemRoot",
        "SystemDrive",
        "windir",
        "ComSpec",
        "PATHEXT",
        "TEMP",
        "TMP",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "OS",
    ] {
        if let Some(v) = std::env::var_os(k) {
            c.env(k, v);
        }
    }
    c.env("USERPROFILE", home)
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"))
        .env("MMRC_TEST_USER_PATH", t.join("user-path"))
        .env("MMRC_TEST_RUN_KEY", t.join("run-key"))
        .env("MMRC_TEST_FIREWALL", t.join("firewall"));
}

/// A peer daemon (see [`World::keep_peer_daemon`]); stopped when dropped.
struct Keeper(LongChild);

impl Drop for Keeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run `c` with `input` on stdin; its output.
fn run(c: &mut Command, input: &str) -> Output {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_string();
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let out = child.wait_with_output().unwrap();
    let _ = feeder.join();
    out
}

/// stdout and stderr of `o`, for assertion messages.
fn shown(o: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        o.status.code(),
        text(&o.stdout),
        text(&o.stderr)
    )
}

/// The local toolchain's `lib/rustlib/components` (rustup's record), `{host}` the host triple:
/// rust-src, the docs, rustfmt and the other target's std are left out of a peer's install.
const COMPONENTS: &str = "cargo-{host}\nclippy-preview-{host}\nrust-docs-{host}\nrust-src\n\
                          rust-std-{host}\nrust-std-wasm32-unknown-unknown\nrustc-{host}\n\
                          rustfmt-preview-{host}\n";

/// The side-by-side install of this machine's toolchain (nothing to match: clippy and rustfmt).
#[cfg_attr(windows, allow(dead_code))]
fn install_call(release: &str) -> String {
    format!("rustup toolchain install {release} --profile minimal --component clippy,rustfmt")
}

/// The side-by-side install on a peer: this machine's host's build (`<release>-<host>`), with
/// the components of this machine's toolchain ([`COMPONENTS`]).
fn peer_install_call(release: &str, host: &str) -> String {
    format!(
        "rustup toolchain install {release}-{host} --profile minimal --component \
         clippy-preview"
    )
}

/// The index of the first call equal to `want`, if any.
#[cfg_attr(windows, allow(dead_code))]
fn find(calls: &[String], want: &str) -> Option<usize> {
    calls.iter().position(|c| c == want)
}

/// Calls that change nothing: rustup's and brew's queries (and `mmrc doctor`'s
/// `cargo metadata`).
fn read_only(call: &str) -> bool {
    matches!(
        call,
        "rustup --version" | "rustup toolchain list" | "rustup default"
    ) || call.starts_with("brew list --versions ")
        || call.starts_with("sysctl -n ")
        || call.starts_with("brew info --json=v2 ")
        || call.starts_with("brew uses --installed ")
        || call.starts_with("cargo metadata ")
}

/// The marked PATH line for proxy dir `dir`.
#[cfg_attr(windows, allow(dead_code))]
fn path_line(dir: &Path) -> String {
    format!(
        "export PATH=\"{}:$PATH\"  # mmrc setup: rustup's proxies before Homebrew's rustc",
        dir.display()
    )
}

/// A common case: a local Homebrew rustc and rustup without a toolchain. Setup installs the
/// toolchain side by side, makes it the default and puts rustup's proxies on `PATH`; a rerun
/// changes nothing.
#[test]
// Unix only: Homebrew and a login profile.
#[cfg(unix)]
fn setup_switches_local_to_rustup() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.local.install_rustup(&w.home());
    let o = w.setup(&["--yes"], "");
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    let install = find(&calls, &install_call(&r.release));
    let set = find(&calls, &format!("rustup default {}", r.release));
    assert!(
        install.is_some() && set.is_some() && install < set,
        "{calls:#?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("brew install") || c.starts_with("brew upgrade")),
        "{calls:#?}"
    );
    // PATH: the profile gained the marked line once, and login shells now run the proxy.
    let proxy = w.home().join(".cargo/bin");
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    assert_eq!(profile.matches(&path_line(&proxy)).count(), 1, "{profile}");
    assert_eq!(
        w.login_rustc(&w.local, &w.home(), &w.home().join(".rustup")),
        proxy.join("rustc").display().to_string()
    );
    assert!(
        out.contains("this machine: PATH: added ")
            && out.contains(". New login shells use rustup's rustc"),
        "{}",
        shown(&o)
    );
    assert!(
        out.contains(&format!(
            "this machine: toolchain: rustup {} (default)",
            r.release
        )),
        "{}",
        shown(&o)
    );

    // A rerun changes nothing: only queries, no profile line, and the service is not
    // reinstalled.
    let service_files = || {
        let dir = service_file_in(&w.home()).parent().unwrap().to_path_buf();
        let mut v: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
            .map(|e| {
                let p = e.unwrap().path();
                (p.clone(), std::fs::read(&p).unwrap())
            })
            .collect();
        v.sort();
        v
    };
    let services = service_files();
    let want = service_file_in(&w.home());
    assert!(
        services.iter().any(|(p, _)| *p == want),
        "no service installed: {}",
        want.display()
    );
    let before = w.local.calls().len();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(calls[before..].iter().all(|c| read_only(c)), "{calls:#?}");
    assert_eq!(
        std::fs::read_to_string(w.home().join(".profile")).unwrap(),
        profile
    );
    assert_eq!(service_files(), services);
    let out = text(&o.stdout);
    assert!(
        out.contains("this machine: service: up to date"),
        "{}",
        shown(&o)
    );
    assert!(!out.contains("mmrc: wrote"), "{}", shown(&o));
}
/// Without `--yes`, each change is asked: saying yes to the rustup switch, then no
/// to every change, leaves this machine with only queries, its profile unchanged and no service.
#[test]
// Unix only: Homebrew and a login profile.
#[cfg(unix)]
fn local_changes_need_consent() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.local.install_rustup(&w.home());
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    let o = run(
        &mut w.mmrc(&["setup", "--ask-each"]),
        &format!("y\n{}", "n\n".repeat(40)),
    );
    let out = text(&o.stdout);
    for q in [
        format!(
            "install rust {} on this machine with rustup, side by side?",
            r.release
        ),
        "install the mmrc service on this machine".to_string(),
    ] {
        assert!(out.contains(&q), "{q}\n{}", shown(&o));
    }
    assert!(!w.home().join("Library").exists(), "{}", shown(&o));
    assert!(!w.home().join(".config/systemd").exists(), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(!calls.is_empty(), "{}", shown(&o));
    assert!(
        calls.iter().all(|c| read_only(c)),
        "{calls:#?}\n{}",
        shown(&o)
    );
    assert_eq!(
        std::fs::read_to_string(w.home().join(".profile")).unwrap(),
        profile
    );
    assert!(
        text(&o.stdout).contains("Switch to rustup's"),
        "{}",
        shown(&o)
    );
}

/// The default run shows the whole plan and asks once: "n" changes nothing (only read-only
/// calls, exit 1); Enter applies it all, with no further question.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn setup_shows_the_plan_and_asks_once() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.local.install_rustup(&w.home());
    let o = run(&mut w.mmrc(&["setup"]), "n\n");
    let out = text(&o.stdout);
    assert!(out.contains("mmrc setup will:"), "{}", shown(&o));
    assert!(
        out.contains(&format!("install rust {} on this machine", r.release)),
        "{}",
        shown(&o)
    );
    assert_eq!(out.matches("Go ahead? [Y/n]").count(), 1, "{}", shown(&o));
    assert!(!out.contains("[y/N]"), "{}", shown(&o));
    assert!(out.contains("nothing changed"), "{}", shown(&o));
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(
        calls.iter().all(|c| read_only(c)),
        "{calls:#?}\n{}",
        shown(&o)
    );

    let o = run(&mut w.mmrc(&["setup"]), "\n");
    let out = text(&o.stdout);
    assert_eq!(out.matches("Go ahead? [Y/n]").count(), 1, "{}", shown(&o));
    assert!(
        find(&w.local.calls(), &install_call(&r.release)).is_some(),
        "{:#?}\n{}",
        w.local.calls(),
        shown(&o)
    );
}

/// The service counts as installed only while it is loaded: identical files
/// but an unloaded service is installed again, and setup asks for it as usual. The dry-run
/// hook's `service.dry-run-loaded` stands for the service manager's state.
#[test]
fn service_reinstalled_when_not_loaded() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let service = |args: &[&str]| {
        let mut all = vec!["service"];
        all.extend_from_slice(args);
        w.mmrc(&all).output().unwrap()
    };
    let dry_plan = || text(&w.setup(&["--dry-run"], "").stdout);
    let wanted = "would ask: install the mmrc service on this machine";

    let o = service(&["install"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(text(&o.stdout).contains("mmrc: wrote"), "{}", shown(&o));
    assert_eq!(service(&["check"]).status.code(), Some(0));
    let o = service(&["install"]);
    assert!(
        text(&o.stdout).contains("the service is installed and up to date")
            && !text(&o.stdout).contains("mmrc: wrote"),
        "{}",
        shown(&o)
    );
    let plan = dry_plan();
    assert!(
        plan.contains("this machine: service: up to date") && !plan.contains(wanted),
        "{plan}"
    );

    // Unloaded behind setup's back: files and stamp unchanged, but no longer up to date.
    std::fs::remove_file(w.t().join("state/service.dry-run-loaded")).unwrap();
    assert_eq!(service(&["check"]).status.code(), Some(1));
    let plan = dry_plan();
    assert!(plan.contains(wanted), "{plan}");
    let o = service(&["install"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let dry = if cfg!(windows) {
        "mmrc: dry run: no schtasks"
    } else {
        "mmrc: dry run: no launchctl or systemctl"
    };
    assert!(text(&o.stdout).contains(dry), "{}", shown(&o));
    assert_eq!(service(&["check"]).status.code(), Some(0));
}

/// `--dry-run` prints the whole plan and changes nothing: only queries, no file written, no
/// service installed.
#[test]
// Unix only: Homebrew and a login profile.
#[cfg(unix)]
fn setup_dry_run_changes_nothing() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.local.install_rustup(&w.home());
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    let o = w.setup(&["--dry-run"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(
        calls.iter().all(|c| read_only(c)),
        "{calls:#?}\n{}",
        shown(&o)
    );
    assert_eq!(
        std::fs::read_to_string(w.home().join(".profile")).unwrap(),
        profile
    );
    assert!(!w.config().exists(), "{}", shown(&o));
    for d in ["Library", ".config/systemd", ".mmrc"] {
        assert!(
            !w.home().join(d).exists(),
            "{}: {}",
            w.home().join(d).display(),
            shown(&o)
        );
    }
    let left: Vec<_> = std::fs::read_dir(w.t().join("state")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    let out = text(&o.stdout);
    for q in [
        format!(
            "would ask: install rust {} on this machine with rustup",
            r.release
        ),
        "would ask: install the mmrc service on this machine".to_string(),
        "would ask: put rustup's proxies first on this machine's PATH".to_string(),
        format!(
            "build.rustc = \"{}\"",
            w.home().join(".mmrc/libexec/rustc").display()
        ),
    ] {
        assert!(out.contains(&q), "{q}\n{}", shown(&o));
    }
}

/// The calls of `fakes` that change something.
#[cfg_attr(windows, allow(dead_code))]
fn changes(fakes: &Fakes) -> Vec<String> {
    fakes
        .calls()
        .into_iter()
        .filter(|c| !read_only(c))
        .collect()
}

/// Homebrew's rust and no rustup: the switch installs Homebrew's keg-only rustup, the same
/// release with it as the default, uninstalls Homebrew's rust (nothing needs it) and links
/// rustup's proxies into Homebrew's bin, so every PATH with Homebrew runs them: no profile
/// line. A rerun changes nothing, and uninstall runs no brew at all.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn setup_leaves_homebrew_rust_for_linked_rustup() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    let at = |c: &str| find(&calls, c).unwrap_or_else(|| panic!("no {c}: {calls:#?}"));
    let order = [
        at("brew install rustup"),
        at(&install_call(&r.release)),
        at(&format!("rustup default {}", r.release)),
        at("brew uses --installed rust"),
        at("brew uninstall rust"),
        at("brew link --force rustup"),
    ];
    assert!(order.is_sorted(), "{calls:#?}");
    let bin = w.t().join("brew/bin");
    assert_eq!(
        w.login_rustc(&w.local, &w.home(), &w.home().join(".rustup")),
        bin.join("rustc").display().to_string()
    );
    assert_eq!(
        bin.join("rustc").canonicalize().unwrap(),
        w.local.dir.join("libexec/rustc").canonicalize().unwrap(),
        "Homebrew's bin runs rustup's proxy"
    );
    let cc = std::fs::read_to_string(w.cargo_config()).unwrap();
    assert!(cc.contains("rustc = "), "{cc}");
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    assert!(
        !profile.contains("# mmrc setup: rustup's proxies"),
        "no rustup PATH line: {profile}"
    );
    let out = text(&o.stdout);
    for want in [
        "this machine: homebrew rust: uninstalled".to_string(),
        format!(
            "this machine: PATH: rustup's proxies linked into {}",
            bin.display()
        ),
        "this machine: PATH: rustup's proxies first".to_string(),
    ] {
        assert!(out.contains(&want), "{want}\n{}", shown(&o));
    }

    let before = w.local.calls().len();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(calls[before..].iter().all(|c| read_only(c)), "{calls:#?}");

    let before = w.local.calls().len();
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(
        !calls[before..].iter().any(|c| c.starts_with("brew ")),
        "{calls:#?}"
    );
    assert!(bin.join("rustc").exists(), "rustup's proxies stay");
}

/// Homebrew's rust that another installed formula needs stays: setup says which, and puts
/// rustup's proxies first with the profile line instead (no brew link over Homebrew's rustc).
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn setup_keeps_homebrew_rust_another_formula_needs() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.local.install_rustup(&w.home());
    w.local.set_brew_uses("rust", &["librsvg"]);
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(
        find(&calls, "brew uses --installed rust").is_some(),
        "{calls:#?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("brew uninstall") || c.starts_with("brew link")),
        "{calls:#?}"
    );
    assert!(
        find(&calls, &format!("rustup default {}", r.release)).is_some(),
        "{calls:#?}"
    );
    let out = text(&o.stdout);
    assert!(
        out.contains("this machine: homebrew rust: kept, as librsvg need it"),
        "{}",
        shown(&o)
    );
    let proxy = w.home().join(".cargo/bin");
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    assert_eq!(profile.matches(&path_line(&proxy)).count(), 1, "{profile}");
}

/// `--keep-homebrew` keeps Homebrew's rust as the toolchain: nothing installed, uninstalled or
/// linked, no question about switching.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn keep_homebrew_keeps_homebrew_rust() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    let o = w.setup(&["--yes", "--keep-homebrew"], "");
    let out = text(&o.stdout);
    assert!(!out.contains("Switch to rustup's"), "{}", shown(&o));
    assert!(
        out.contains(&format!(
            "this machine: toolchain: homebrew rust {}",
            r.release
        )),
        "{}",
        shown(&o)
    );
    let touched: Vec<String> = changes(&w.local)
        .into_iter()
        .filter(|c| c.starts_with("brew ") || c.starts_with("rustup "))
        .collect();
    assert!(touched.is_empty(), "{touched:#?}\n{}", shown(&o));
    // No `build.rustc`: cargo would not see `brew upgrade rust` behind mmrc's link.
    let cc = std::fs::read_to_string(w.cargo_config()).unwrap();
    assert!(
        cc.contains("rustc-wrapper = ") && !cc.contains("rustc = "),
        "{cc}"
    );
}

/// `--dry-run` shows every step of leaving Homebrew (rustup's install, Homebrew's rust
/// uninstalled, the link) and runs only queries; the foreseen link leaves no PATH line to add.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn setup_dry_run_shows_leaving_homebrew() {
    let w = World::new(LocalRustc::Homebrew);
    let o = w.setup(&["--dry-run"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(
        calls.iter().all(|c| read_only(c)),
        "{calls:#?}\n{}",
        shown(&o)
    );
    assert!(
        find(&calls, "brew uses --installed rust").is_some(),
        "{calls:#?}"
    );
    let out = text(&o.stdout);
    for q in [
        "would ask: install rustup on this machine with Homebrew?",
        "would ask: uninstall Homebrew's rust from this machine (no installed formula needs it)",
        "would ask: link rustup's proxies into ",
    ] {
        assert!(out.contains(q), "{q}\n{}", shown(&o));
    }
    assert!(
        !out.contains("put rustup's proxies first on this machine's PATH"),
        "{}",
        shown(&o)
    );
    assert!(w.local.dir.join("brew-rust").exists(), "still installed");
}

/// Login shells already run rustup's rustc, but Homebrew's rust is installed too (a PATH that
/// puts Homebrew's bin first still runs it): setup uninstalls it.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn setup_uninstalls_homebrew_rust_behind_rustup() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    w.local.install_rustup(&w.home());
    w.local.set_brew("rust", Some(&r.release), &r.release);
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = w.local.calls();
    assert!(find(&calls, "brew uninstall rust").is_some(), "{calls:#?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("brew link")),
        "{calls:#?}"
    );
    assert!(!w.local.dir.join("brew-rust").exists());
    // `--keep-homebrew` leaves it.
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.local.set_brew("rust", Some(&r.release), &r.release);
    let o = w.setup(&["--yes", "--keep-homebrew"], "");
    assert!(
        !w.local
            .calls()
            .iter()
            .any(|c| c.starts_with("brew uninstall")),
        "{}",
        shown(&o)
    );
}
/// A member's install request for a rustup toolchain: one change on the peer, the side-by-side
/// install with this machine's components (after listing its toolchains), recorded as mmrc's.
#[test]
fn daemon_install_runs_rustup_side_by_side() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    let home = w.p().join("home");
    w.peer.install_rustup(&home);
    let _peer = w.keep_peer_daemon();
    w.ask_install().unwrap();
    let calls = w.peer.calls();
    let changes: Vec<&String> = calls.iter().filter(|c| !read_only(c)).collect();
    assert_eq!(
        changes,
        [&peer_install_call(&r.release, &r.host)],
        "{calls:#?}"
    );
    assert!(
        !home.join(".rustup/fake-default").exists(),
        "no default set"
    );
    assert!(!home.join(".profile").exists(), "no profile written");
    assert!(
        home.join(".rustup/toolchains")
            .join(format!("{}-{}", r.release, r.host))
            .exists()
    );
    assert!(
        w.p().join("state/installed-toolchains").exists(),
        "recorded as mmrc's"
    );
}
/// The install lists the peer's toolchains first. One the peer has already (the user's own,
/// here a same-named install) is neither installed again nor recorded as mmrc's, so the peer's
/// janitor never uninstalls it.
#[test]
fn daemon_install_leaves_the_peers_own_toolchain_alone() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    let home = w.p().join("home");
    w.peer.install_rustup(&home);
    let tcs = home.join(".rustup/toolchains");
    std::fs::create_dir_all(&tcs).unwrap();
    dir_link(&w.sysroot, &tcs.join(format!("{}-{}", r.release, r.host)));
    let _peer = w.keep_peer_daemon();
    w.ask_install().unwrap();
    let calls = w.peer.calls();
    assert!(calls.iter().all(|c| read_only(c)), "{calls:#?}");
    assert!(
        !w.p().join("state/installed-toolchains").exists(),
        "recorded as mmrc's"
    );
}
/// The peer has the toolchain but without a component this machine's has (clippy), so it
/// can't run this machine's clippy compiles. The install adds the component and runs nothing
/// else.
#[test]
fn daemon_install_adds_missing_components() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    let home = w.p().join("home");
    w.peer.install_rustup(&home);
    let theirs = home
        .join(".rustup/toolchains")
        .join(format!("{}-{}", r.release, r.host));
    std::fs::create_dir_all(theirs.join("lib/rustlib")).unwrap();
    std::fs::write(
        theirs.join("lib/rustlib/components"),
        COMPONENTS
            .replace("clippy-preview-{host}\n", "")
            .replace("{host}", &r.host),
    )
    .unwrap();
    let _peer = w.keep_peer_daemon();
    let _ = w.ask_install();
    let calls = w.peer.calls();
    let add = format!(
        "rustup component add --toolchain {}-{} clippy-preview",
        r.release, r.host
    );
    assert!(calls.contains(&add), "{calls:#?}");
    assert!(
        calls.iter().all(|c| read_only(c) || *c == add),
        "{calls:#?}"
    );
}
/// The peer has the toolchain with a component this machine's lacks (rustc-dev), so its
/// fingerprint can't match. The install removes nothing: the asking side gets the component
/// named with the fix on either side, and the peer runs nothing.
#[test]
fn daemon_install_names_extra_components() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    let home = w.p().join("home");
    w.peer.install_rustup(&home);
    let theirs = home
        .join(".rustup/toolchains")
        .join(format!("{}-{}", r.release, r.host));
    std::fs::create_dir_all(theirs.join("lib/rustlib")).unwrap();
    std::fs::write(
        theirs.join("lib/rustlib/components"),
        format!(
            "{}rustc-dev-{}\n",
            COMPONENTS.replace("{host}", &r.host),
            r.host
        ),
    )
    .unwrap();
    let _peer = w.keep_peer_daemon();
    let err = w.ask_install().unwrap_err();
    assert!(
        err.contains("has rustc-dev, which this machine's lacks"),
        "{err}"
    );
    assert!(err.contains("rustup component remove"), "{err}");
    let calls = w.peer.calls();
    assert!(calls.iter().all(|c| read_only(c)), "{calls:#?}");
}
/// A Homebrew toolchain is never installed for a member: the asking side says so and the
/// peer runs nothing.
#[test]
// Unix only: Homebrew.
#[cfg(unix)]
fn daemon_never_installs_homebrew() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    w.peer.set_brew("rust", None, &r.release);
    let _peer = w.keep_peer_daemon();
    let err = w.ask_install().unwrap_err();
    assert!(err.contains("Homebrew"), "{err}");
    assert_eq!(w.peer.calls(), Vec::<String>::new());
}
/// With zsh, the block that puts `~/.mmrc/bin` first goes in `~/.zshenv` too, which every zsh
/// reads (coding agents run `zsh -c`), as well as in the login profile; once each.
#[test]
// Unix only: login shells and their profiles.
#[cfg(unix)]
fn zsh_gets_the_block_in_zshenv_too() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let zsh = w.t().join("zshbin/zsh");
    std::fs::create_dir_all(zsh.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &zsh).unwrap();
    for _ in 0..2 {
        let o = run(w.mmrc(&["setup", "--yes"]).env("SHELL", &zsh), "");
        for f in [".zprofile", ".zshenv"] {
            let t = std::fs::read_to_string(w.home().join(f)).unwrap_or_default();
            assert_eq!(
                t.matches("# >>> mmrc >>>").count(),
                1,
                "{f}: {t}\n{}",
                shown(&o)
            );
        }
    }
}

/// With bash, the block goes in `~/.bashrc` (interactive bash) as well as the login profile,
/// and in the files of the other shells this user has set up: zsh's `.zshenv`, fish's
/// `conf.d`; once each.
#[test]
// Unix only: login shells and their profiles.
#[cfg(unix)]
fn every_configured_shell_gets_the_block() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bash = w.t().join("bashbin/bash");
    std::fs::create_dir_all(bash.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &bash).unwrap();
    std::fs::write(w.home().join(".zshrc"), "").unwrap();
    std::fs::create_dir_all(w.home().join(".config/fish")).unwrap();
    let fish = ".config/fish/conf.d/zz-mmrc.fish";
    for _ in 0..2 {
        let o = run(
            w.mmrc(&["setup", "--yes"])
                .env("SHELL", &bash)
                .env_remove("ZDOTDIR")
                .env_remove("XDG_CONFIG_HOME"),
            "",
        );
        for f in [".bashrc", ".zshenv", fish] {
            let t = std::fs::read_to_string(w.home().join(f)).unwrap_or_default();
            assert_eq!(
                t.matches("# >>> mmrc >>>").count(),
                1,
                "{f}: {t}\n{}",
                shown(&o)
            );
        }
    }
    let t = std::fs::read_to_string(w.home().join(fish)).unwrap();
    assert!(t.contains("fish_add_path"), "{t}");
}

/// A login shell setup can't edit for: the line is printed, nothing is written, exit 1.
#[test]
// Unix only: login shells and their profiles.
#[cfg(unix)]
fn path_change_asked_when_shell_unknown() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    // A fish that behaves like the fake login shell.
    let fish = w.t().join("fishbin/fish");
    std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &fish).unwrap();
    let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
    let o = run(w.mmrc(&["setup", "--yes"]).env("SHELL", &fish), "");
    let line = path_line(&w.home().join(".cargo/bin"));
    assert!(text(&o.stdout).contains(&line), "{}", shown(&o));
    assert_eq!(
        std::fs::read_to_string(w.home().join(".profile")).unwrap(),
        profile
    );
    for f in [".zprofile", ".bash_profile"] {
        assert!(!w.home().join(f).exists(), "{f}");
    }
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
}

// ---- setup ----

/// Backups setup left next to `config`.
fn backups(config: &Path) -> Vec<PathBuf> {
    let name = config.file_name().unwrap().to_str().unwrap().to_string();
    let mut v: Vec<PathBuf> = std::fs::read_dir(config.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(&format!("{name}.mmrc-"))
        })
        .collect();
    v.sort();
    v
}

/// `setup --yes` writes the absolute wrapper (the binary the service runs), no
/// incremental and an include of the daemon's `cargo-jobs.toml` into the existing
/// `config.toml`, once, keeping a backup; no `jobs` of its own.
/// A second run asks nothing and writes nothing.
#[test]
fn setup_writes_cargo_config_once_with_backup() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let before = "# mine\n[net]\ngit-fetch-with-cli = true\n";
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(w.cargo_config(), before).unwrap();
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let after = std::fs::read_to_string(w.cargo_config()).unwrap();
    assert!(after.contains(before), "{after}");
    // `build.rustc`: mmrc's rustc link, made before the config names it.
    let link = under(&w.home(), ".mmrc/libexec").join(exe("rustc"));
    for want in [
        format!("rustc-wrapper = {}", tq(bin.display())),
        format!("rustc = {}", tq(link.display())),
        "incremental = false".to_string(),
        // A plain path: a cargo before 1.93 fails on a table in a list.
        format!("include = [{}]", tq(w.cargo_include().display())),
    ] {
        assert!(after.contains(&want), "{want}: {after}");
    }
    let included = std::fs::read_to_string(w.cargo_include()).unwrap();
    assert!(
        included.contains("cargo-jobs.toml") && included.contains("optional = true }"),
        "{included}"
    );
    assert!(links_to(&link, &bin), "{}", shown(&o));
    assert!(!after.contains("jobs ="), "{after}");
    let b = backups(&w.cargo_config());
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(std::fs::read_to_string(&b[0]).unwrap(), before);

    // Again, answering nothing: no question, no write.
    let mtime = std::fs::metadata(w.cargo_config())
        .unwrap()
        .modified()
        .unwrap();
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "");
    let out = text(&o.stdout);
    assert!(!out.contains("[y/N]"), "{}", shown(&o));
    assert!(out.contains("cargo config: up to date"), "{}", shown(&o));
    assert_eq!(
        std::fs::metadata(w.cargo_config())
            .unwrap()
            .modified()
            .unwrap(),
        mtime
    );
    assert_eq!(std::fs::read_to_string(w.cargo_config()).unwrap(), after);
    assert_eq!(backups(&w.cargo_config()).len(), 1);
}

/// Setup writes no runner and no `build.rustdoc` (the shim adds them per
/// invocation); it links `~/.mmrc/bin/mmrc-rustdoc` to mmrc. Doctor says which case
/// applies in the cwd: admitted, a project runner (tests unadmitted), or another wrapper
/// (cargo untouched).
#[test]
fn setup_writes_no_runner_or_rustdoc() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let host = mmrc::remote::server::host_triple();
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let after = std::fs::read_to_string(w.cargo_config()).unwrap();
    // The keys, not the text: a path may name a user called `runner`.
    let keys: Vec<&str> = (after.lines())
        .filter_map(|l| Some(l.split_once('=')?.0.trim()))
        .collect();
    assert!(
        !keys.iter().any(|k| ["runner", "rustdoc"].contains(k)),
        "{after}"
    );
    let link = w.home().join(".mmrc/bin").join(exe("mmrc-rustdoc"));
    assert!(links_to(&link, &bin), "{}", shown(&o));
    // mmrc installed in ~/.mmrc/bin itself (a peer's install): kept, never made a link.
    let command = w.home().join(".mmrc/bin").join(exe("mmrc"));
    assert!(std::fs::symlink_metadata(&command).unwrap().is_file());

    let doctor = |dir: &Path| {
        let o = w
            .mmrc_bin(&bin, &["doctor"])
            .current_dir(dir)
            .output()
            .unwrap();
        format!("{}{}", text(&o.stdout), text(&o.stderr))
    };
    let proj = w.home().join("proj");
    let sub = proj.join("sub");
    std::fs::create_dir_all(proj.join(".cargo")).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    let out = doctor(&sub);
    assert!(
        out.contains("test binaries and rustdoc admitted (mmrc adds the runner"),
        "{out}"
    );
    // A project with its own (cfg) runner.
    let os = if cfg!(windows) { "windows" } else { "unix" };
    std::fs::write(
        proj.join(".cargo/config.toml"),
        format!("[target.'cfg({os})']\nrunner = \"qemu-x\"\n"),
    )
    .unwrap();
    let out = doctor(&sub);
    let cfg = under(&proj, ".cargo/config.toml");
    assert!(
        out.contains(&format!(
            "this project sets its own runner ({}). Its tests run unadmitted",
            cfg.display()
        )),
        "{out}"
    );
    // Another wrapper.
    std::fs::write(&cfg, "[build]\nrustc-wrapper = \"sccache\"\n").unwrap();
    let out = doctor(&sub);
    assert!(out.contains("plain cargo runs untouched here"), "{out}");
    let _ = host;
}

/// An existing sccache wrapper is replaced only on yes: answering nothing (no `--yes`)
/// leaves the file as it was and prints the line to change.
#[test]
fn setup_never_replaces_sccache_without_yes() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    // The service is in place (setup ends without it).
    let o = w.mmrc_bin(&bin, &["service", "install"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let before = "[build]\nrustc-wrapper = \"/opt/homebrew/bin/sccache\"\n";
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(w.cargo_config(), before).unwrap();
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "");
    let out = text(&o.stdout);
    assert!(
        out.contains("replace build.rustc-wrapper = \"/opt/homebrew/bin/sccache\""),
        "{}",
        shown(&o)
    );
    assert!(
        out.contains(&format!("build.rustc-wrapper = {}", tq(bin.display()))),
        "{}",
        shown(&o)
    );
    assert_eq!(std::fs::read_to_string(w.cargo_config()).unwrap(), before);
    assert!(backups(&w.cargo_config()).is_empty());
}

/// Setup asks about the janitor until it gets an answer. No answer (no
/// input, no --yes) records nothing, so the daemon's default applies and the next setup asks
/// again; a no is recorded, and then not asked again. A config symlinked into the user's
/// dotfiles stays a symlink, the file behind it keeping its mode.
#[test]
fn janitor_asked_until_answered() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    // Windows: the config is a file of its own (a file symlink needs Developer Mode there).
    let dotfile = if cfg!(unix) {
        w.t().join("dotfiles/mmrc.toml")
    } else {
        w.config()
    };
    std::fs::create_dir_all(dotfile.parent().unwrap()).unwrap();
    std::fs::write(&dotfile, "# mine\n").unwrap();
    std::fs::create_dir_all(w.config().parent().unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dotfile, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&dotfile, w.config()).unwrap();
    }
    let o = w.mmrc(&["service", "install"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let config = || std::fs::read_to_string(w.config()).unwrap_or_default();
    let o = w.setup(&[], "");
    assert!(
        text(&o.stdout).contains("may mmrc delete target dirs"),
        "{}",
        shown(&o)
    );
    assert!(!config().contains("janitor"), "{}\n{}", config(), shown(&o));
    let o = w.setup(&[], "n\n");
    assert!(
        config().contains("janitor = false\n"),
        "{}\n{}",
        config(),
        shown(&o)
    );
    assert_eq!(
        std::fs::read_to_string(&dotfile).unwrap(),
        "encrypt_cache = false\njanitor = false\n# mine\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(w.config().is_symlink(), "the dotfiles link was replaced");
        let mode = std::fs::metadata(&dotfile).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }
    let o = w.setup(&["--yes"], "");
    assert!(
        !text(&o.stdout).contains("may mmrc delete target dirs"),
        "{}",
        shown(&o)
    );
    assert!(text(&o.stdout).contains("janitor: off"), "{}", shown(&o));
}

/// Setup asks about encrypting the cache until it gets an answer; `--yes` never turns it on
/// and records nothing; a yes is recorded, and then not asked again.
#[test]
fn encryption_asked_until_answered_never_on_by_yes() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let o = w.mmrc(&["service", "install"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let config = || std::fs::read_to_string(w.config()).unwrap_or_default();
    let asked = |o: &std::process::Output| text(&o.stdout).contains("encrypt the cache on disk");
    let o = w.setup(&["--yes"], "");
    assert!(!asked(&o), "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("encryption: off (the default). --yes does not turn it on"),
        "{}",
        shown(&o)
    );
    assert!(!config().contains("encrypt_cache"), "{}", config());
    let o = w.setup(&[], "");
    assert!(asked(&o), "{}", shown(&o));
    assert!(!config().contains("encrypt_cache"), "{}", config());
    let o = w.setup(&[], "y\n");
    assert!(
        config().contains("encrypt_cache = true\n"),
        "{}\n{}",
        config(),
        shown(&o)
    );
    let o = w.setup(&["--yes"], "");
    assert!(!asked(&o), "{}", shown(&o));
    assert!(text(&o.stdout).contains("encryption: on"), "{}", shown(&o));
}

/// `service install` past the dry run, against the fake launchctl
/// (`MMRC_TEST_LAUNCHCTL`): with no GUI login session it loads the service into
/// `user/<uid>`, never `gui/<uid>`, and says the daemon runs only while a session does.
#[test]
#[cfg(target_os = "macos")]
fn service_install_without_gui_session_loads_user_domain() {
    let w = World::new(LocalRustc::Missing);
    let fake = common::harness::fake_launchctl(w.t());
    std::fs::write(w.t().join("launchctl.no-gui"), "").unwrap();
    // The fake starts nothing: the service's daemon is not under test here.
    std::fs::write(w.t().join("launchctl.noop"), "").unwrap();
    let o = run(
        w.mmrc(&["service", "install"])
            .env_remove("MMRC_TEST_SERVICE_DRY_RUN")
            .env("MMRC_TEST_LAUNCHCTL", &fake),
        "",
    );
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let calls = common::harness::launchctl_calls(w.t());
    let want = format!("bootstrap user/{uid} {}", service_file(&w).display());
    assert!(calls.contains(&want), "{calls:#?}\n{}", shown(&o));
    assert!(
        !calls.iter().any(|c| c.starts_with("bootstrap gui/")),
        "{calls:#?}"
    );
    assert!(
        text(&o.stdout).contains("only while this user has a session"),
        "{}",
        shown(&o)
    );
}

/// A service loaded over ssh, with no GUI login session, is moved into the GUI session by the
/// next `service install` after a login at the Mac, as the first one said to do; then it is up
/// to date.
#[test]
#[cfg(target_os = "macos")]
fn service_install_moves_the_service_into_the_gui_session() {
    let w = World::new(LocalRustc::Missing);
    // Keeps the domains the service is loaded into as `loaded-gui` and `loaded-user`; there is
    // a GUI session while `gui` is there.
    let fake = w.t().join("launchctl");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ncd '{}'\nd=${{2%%/*}}\n\
             case \"$1 $2\" in\n\
             *' '*/*/dev.mmrc.ondemand*) ;;\n\
             'print '*/*/*) [ -e loaded-$d ] || exit 113 ;;\n\
             'print gui/'*) [ -e gui ] || exit 112 ;;\n\
             'bootstrap '*) touch loaded-$d ;;\n\
             'bootout '*) rm -f loaded-$d ;;\n\
             esac\n",
            w.t().display()
        ),
    );
    let install = || {
        let o = run(
            w.mmrc(&["service", "install"])
                .env_remove("MMRC_TEST_SERVICE_DRY_RUN")
                .env("MMRC_TEST_LAUNCHCTL", &fake),
            "",
        );
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        o
    };
    let loaded = || ["gui", "user"].map(|d| w.t().join(format!("loaded-{d}")).exists());
    let o = install();
    assert_eq!(loaded(), [false, true], "{}", shown(&o));
    let o = install();
    assert!(text(&o.stdout).contains("up to date"), "{}", shown(&o));
    // At the login launchd loads the user's agents into the GUI session too.
    std::fs::write(w.t().join("gui"), "").unwrap();
    std::fs::write(w.t().join("loaded-gui"), "").unwrap();
    let o = install();
    assert_eq!(loaded(), [true, false], "{}", shown(&o));
    let o = install();
    assert!(text(&o.stdout).contains("up to date"), "{}", shown(&o));
}

/// A `launchctl bootstrap` refused while launchd takes the job's previous life down is tried
/// again; a new definition launchd never takes leaves the one before it loaded.
#[test]
#[cfg(target_os = "macos")]
fn a_refused_bootstrap_leaves_a_service_loaded() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new(LocalRustc::Missing);
    let fake = w.t().join("launchctl");
    let at = w.t().display();
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncd '{at}'\n\
             [ \"$1\" = print ] && exit 113\n\
             [ \"$1\" = bootstrap ] || exit 0\n\
             if [ -e strict ]; then grep -q was-here \"$3\" || exit 5; fi\n\
             [ -e once ] || {{ touch once; exit 37; }}\n\
             cp \"$3\" loaded\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let install = || {
        run(
            w.mmrc(&["service", "install"])
                .env_remove("MMRC_TEST_SERVICE_DRY_RUN")
                .env("MMRC_TEST_LAUNCHCTL", &fake),
            "",
        )
    };
    let plist = service_file(&w);
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let o = install();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let loaded = w.t().join("loaded");
    assert!(!read(&plist).is_empty() && read(&loaded) == read(&plist));

    let old = read(&plist).replace("</plist>", "<!-- was-here --></plist>");
    std::fs::write(&plist, &old).unwrap();
    std::fs::write(w.t().join("strict"), "").unwrap();
    std::fs::remove_file(&loaded).unwrap();
    let o = install();
    assert_ne!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(read(&plist), old, "{}", shown(&o));
    assert_eq!(read(&loaded), old, "{}", shown(&o));
}

/// `service install` past the dry run on Linux, against the fake standing in
/// for `systemctl`: the units are written, systemd reloaded, and both enabled and started.
#[test]
#[cfg(target_os = "linux")]
fn service_install_enables_systemd_units() {
    let w = World::new(LocalRustc::Missing);
    let fake = common::harness::fake_launchctl(w.t());
    std::fs::write(w.t().join("launchctl.noop"), "").unwrap();
    let o = run(
        w.mmrc(&["service", "install"])
            .env_remove("MMRC_TEST_SERVICE_DRY_RUN")
            .env("MMRC_TEST_LAUNCHCTL", &fake),
        "",
    );
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(service_file(&w).is_file(), "{}", shown(&o));
    let calls = common::harness::launchctl_calls(w.t());
    let reload = calls.iter().position(|c| c == "--user daemon-reload");
    let enable = calls
        .iter()
        .position(|c| c == "--user enable --now mmrc.socket mmrc.service");
    assert!(
        reload.is_some() && reload < enable,
        "{calls:#?}\n{}",
        shown(&o)
    );
}

/// `service install` past the dry run on Windows, against the fake standing in for
/// `schtasks` (which starts a registered task's program at once): the task is registered and
/// run, its daemon answers, and `service uninstall` stops it and deletes the task.
#[test]
#[cfg(windows)]
fn service_install_registers_and_runs_the_task() {
    /// Stops the daemon of the world's state dir however the test ends.
    struct Stop<'a>(&'a World);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            let _ = self.0.mmrc(&["stop"]).output();
        }
    }
    let w = World::new(LocalRustc::Missing);
    let fake = common::harness::fake_launchctl(w.t());
    let real = |args: &[&str]| {
        let mut c = w.mmrc(args);
        c.env_remove("MMRC_TEST_SERVICE_DRY_RUN")
            .env("MMRC_TEST_LAUNCHCTL", &fake);
        run(&mut c, "")
    };
    let _stop = Stop(&w);
    let o = real(&["service", "install"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(service_file(&w).is_file(), "{}", shown(&o));
    let calls = common::harness::launchctl_calls(w.t());
    let create = calls
        .iter()
        .position(|c| c.starts_with(r"/Create /TN \mmrc\daemon /XML "));
    let run_at = calls.iter().position(|c| c == r"/Run /TN \mmrc\daemon");
    assert!(
        create.is_some() && run_at > create,
        "{calls:#?}\n{}",
        shown(&o)
    );
    assert!(
        common::harness::status_json(&w.t().join("state")).is_some(),
        "no daemon answers\n{}",
        shown(&o)
    );
    let o = real(&["service", "uninstall"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!service_file(&w).exists(), "{}", shown(&o));
    let calls = common::harness::launchctl_calls(w.t());
    assert!(
        calls.iter().any(|c| c == r"/Delete /TN \mmrc\daemon /F"),
        "{calls:#?}\n{}",
        shown(&o)
    );
    assert!(
        !common::harness::daemon_lock_held(&w.t().join("state")),
        "the daemon still runs\n{}",
        shown(&o)
    );
}

/// On Windows setup links `~\.mmrc\bin\cargo.exe` to mmrc and puts `~\.mmrc\bin` first on the
/// user's `PATH` (the registry's, here `MMRC_TEST_USER_PATH`'s file), once, keeping the
/// entries there; a second run asks nothing. Uninstall takes the entry and the links out
/// again, and leaves the other entries.
#[test]
#[cfg(windows)]
fn setup_puts_the_bin_dir_first_on_the_user_path() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let mine = r"C:\Tools;%USERPROFILE%\bin";
    std::fs::write(w.t().join("user-path"), mine).unwrap();
    let dir = canonical(&w.home().join(".mmrc").join("bin"));
    for _ in 0..2 {
        let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    }
    let entries: Vec<String> = w.user_path().split(';').map(str::to_string).collect();
    let first = PathBuf::from(&entries[0]);
    assert_eq!(canonical(&first), dir, "{entries:?}");
    assert_eq!(entries[1..].join(";"), mine, "{entries:?}");
    let shim = dir.join("cargo.exe");
    assert!(links_to(&shim, &bin), "{}", shim.display());
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "");
    assert!(!text(&o.stdout).contains("[y/N]"), "{}", shown(&o));
    assert!(
        !text(&o.stdout).contains("let plain cargo admit"),
        "{}",
        shown(&o)
    );

    let o = run(&mut w.mmrc_bin(&bin, &["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(w.user_path(), mine, "{}", shown(&o));
    for l in ["cargo.exe", "mmrc-rustdoc.exe"] {
        assert!(std::fs::symlink_metadata(dir.join(l)).is_err(), "{l} left");
    }
    assert!(bin.is_file(), "the binary itself stays");
}

/// On Windows setup starts the tray icon at login through the user's Run key (here
/// `MMRC_TEST_RUN_KEY`'s file), one line of its plan. Turned off, setup leaves it off;
/// uninstall removes it.
#[test]
#[cfg(windows)]
fn tray_starts_at_login_through_the_run_key() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let want = r"this machine: would: start the mmrc tray icon at login (HKCU\Software\Microsoft\Windows\CurrentVersion\Run\mmrc menubar)?";
    let o = w.setup(&["--dry-run"], "");
    let plan = text(&o.stdout);
    assert_eq!(
        plan.lines()
            .filter(|l| l.trim().trim_end_matches('?') == want.trim_end_matches('?'))
            .count(),
        1,
        "{}",
        shown(&o)
    );
    assert!(!w.run_value().exists(), "{}", shown(&o));
    let o = w.setup(&["--yes"], "");
    let value = std::fs::read_to_string(w.run_value()).unwrap_or_default();
    assert!(
        value.contains("\" menubar --env-file \""),
        "{value}\n{}",
        shown(&o)
    );
    assert!(
        text(&o.stdout).contains("this machine: menu bar: starts at login"),
        "{}",
        shown(&o)
    );
    let o = w.setup(&["--dry-run"], "");
    assert!(
        !text(&o.stdout).contains("tray icon at login"),
        "{}",
        shown(&o)
    );
    let o = run(&mut w.mmrc(&["menubar", "--login", "off"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!w.run_value().exists(), "{}", shown(&o));
    let o = w.setup(&["--dry-run"], "");
    assert!(
        text(&o.stdout).contains("menu bar: not started at login (turned off"),
        "{}",
        shown(&o)
    );
    let o = run(&mut w.mmrc(&["menubar", "--login", "on"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(w.run_value().is_file(), "{}", shown(&o));
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!w.run_value().exists(), "{}", shown(&o));
}

/// On Windows setup asks to let farm members through the firewall (one administrator
/// prompt; here `MMRC_TEST_FIREWALL`'s files): declined, nothing is written; accepted, both
/// rules are in place and a rerun says so; uninstall removes them.
#[test]
#[cfg(windows)]
fn firewall_rules_asked_added_and_removed() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let fw = w.t().join("firewall");
    let o = run(&mut w.mmrc(&["setup", "--ask-each"]), &"n\n".repeat(40));
    assert!(
        text(&o.stdout).contains("through Windows Defender Firewall"),
        "{}",
        shown(&o)
    );
    assert!(!fw.exists(), "{}", shown(&o));
    let o = w.setup(&["--yes"], "");
    assert!(fw.is_file(), "{}", shown(&o));
    assert!(w.t().join("firewall.daemon").is_file(), "{}", shown(&o));
    let o = w.setup(&["--yes"], "");
    assert!(
        text(&o.stdout).contains("firewall: members can connect to port"),
        "{}",
        shown(&o)
    );
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!fw.exists(), "{}", shown(&o));
    assert!(!w.t().join("firewall.daemon").exists(), "{}", shown(&o));
}

/// On Windows, a toolchain's own `rustc` first on `PATH` (before rustup's proxies): setup asks
/// to put the proxies' dir first on the user's `PATH` (here `MMRC_TEST_USER_PATH`'s file), a
/// dry run only plans it, and once it is there nothing is asked again.
#[test]
#[cfg(windows)]
fn setup_puts_rustups_proxies_first_on_the_user_path() {
    let w = World::new(LocalRustc::Rustup);
    let toolchain_bin = w.sysroot.join("bin");
    let w = w.with_login_path(toolchain_bin);
    w.local.install_rustup(&w.home());
    let proxy = w.home().join(".cargo").join("bin");
    let q = format!(
        "put rustup's proxies ({}) first on your user PATH",
        proxy.display()
    );
    let o = w.setup(&["--dry-run"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(text(&o.stdout).contains(&q), "{}", shown(&o));
    assert_eq!(w.user_path(), "", "{}", shown(&o));
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let entries: Vec<PathBuf> = w.user_path().split(';').map(PathBuf::from).collect();
    assert!(entries.contains(&proxy), "{entries:?}\n{}", shown(&o));
    assert!(
        text(&o.stdout).contains("PATH: rustup's proxies first on your user PATH"),
        "{}",
        shown(&o)
    );
    let o = w.setup(&["--dry-run"], "");
    assert!(!text(&o.stdout).contains(&q), "{}", shown(&o));
}

/// Setup always installs the service (asked); declined, setup ends there with exit 1:
/// nothing after it (the cargo config) is done.
#[test]
fn service_always_installed() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let service = service_file(&w);
    let o = run(&mut w.mmrc(&["setup", "--ask-each"]), &"n\n".repeat(40));
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    assert!(
        text(&o.stderr).contains("mmrc needs its service. Rerun mmrc setup"),
        "{}",
        shown(&o)
    );
    assert!(!service.exists());
    assert!(
        !text(&o.stdout).contains("==> [this machine] cargo config"),
        "{}",
        shown(&o)
    );
    assert!(!w.cargo_config().exists());

    let o = w.setup(&[], "y\n");
    assert!(service.is_file(), "{}", shown(&o));
    assert!(w.cargo_config().is_file(), "{}", shown(&o));
}

/// A service install that fails ends setup there too, before the cargo config:
/// cargo is never pointed at a wrapper with no daemon to start.
#[test]
fn failed_service_install_stops_before_cargo_config() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    // The service's dir is a file: writing the service fails.
    let dir = service_file(&w).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, "not a dir").unwrap();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    assert!(
        text(&o.stderr).contains("mmrc service install failed"),
        "{}",
        shown(&o)
    );
    assert!(
        !text(&o.stdout).contains("==> [this machine] cargo config"),
        "{}",
        shown(&o)
    );
    assert!(!w.cargo_config().exists(), "{}", shown(&o));
    // The log keeps why, not only that it failed.
    let log = std::fs::read_to_string(w.t().join("state/logs/setup.log")).unwrap();
    let line = (log.lines())
        .find(|l| l.contains("mmrc service install failed"))
        .unwrap_or_else(|| panic!("{log}"));
    assert!(line.contains(&dir.display().to_string()), "{log}");
}

/// Stock laptop limits are offered raised (somaxconn 1024, maxproc doubled,
/// maxprocperuid 90% of it). A dry run prints them; yes applies them with sudo, now and through
/// the boot plist; no prints the commands and runs no sudo.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_offer_plan_and_dry_run() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    let o = w.setup(&["--dry-run"], "");
    let out = text(&o.stdout);
    for want in [
        "would ask: raise kernel limits",
        "kern.ipc.somaxconn=1024",
        "kern.maxproc=32000",
        "kern.maxprocperuid=28800",
    ] {
        assert!(out.contains(want), "{want}\n{}", shown(&o));
    }
    assert!(
        !w.local.calls().iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        w.local.calls()
    );

    // No: the commands, and no sudo.
    let o = w.mmrc(&["service", "install"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let o = w.setup(&[], "n\n");
    let out = text(&o.stdout);
    assert!(
        out.contains("sudo /usr/sbin/sysctl -w kern.ipc.somaxconn=1024"),
        "{}",
        shown(&o)
    );
    assert!(
        !w.local.calls().iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        w.local.calls()
    );
    assert_eq!(w.local.sysctl("kern.ipc.somaxconn"), Some(128));

    // Yes.
    let o = w.setup(&["--yes"], "");
    let calls = w.local.calls();
    let plist = "/Library/LaunchDaemons/dev.mmrc.sysctl.plist";
    for want in [
        "sudo /usr/sbin/sysctl -w kern.ipc.somaxconn=1024".to_string(),
        "sudo /usr/sbin/sysctl -w kern.maxproc=32000".to_string(),
        "sudo /usr/sbin/sysctl -w kern.maxprocperuid=28800".to_string(),
        format!("sudo /bin/launchctl bootstrap system {plist}"),
    ] {
        assert!(calls.contains(&want), "{want}: {calls:#?}\n{}", shown(&o));
    }
    assert!(
        calls.iter().any(
            |c| c.starts_with("sudo /usr/bin/install -m 644 -o root -g wheel ")
                && c.ends_with(plist)
        ),
        "{calls:#?}"
    );
    let installed = w.local.installed("dev.mmrc.sysctl.plist").unwrap();
    assert!(
        installed.contains("<string>kern.maxproc=32000</string>"),
        "{installed}"
    );
    assert_eq!(w.local.sysctl("kern.ipc.somaxconn"), Some(1024));
    assert_eq!(w.local.sysctl("kern.maxprocperuid"), Some(28800));
    assert!(
        text(&o.stdout).contains(
            "kernel limits: kern.ipc.somaxconn=1024 kern.maxproc=32000 kern.maxprocperuid=28800"
        ),
        "{}",
        shown(&o)
    );

    // Raised once: a rerun offers nothing more.
    let n = w.local.calls().len();
    let o = w.setup(&[], "");
    assert!(
        !text(&o.stdout).contains("raise kernel limits"),
        "{}",
        shown(&o)
    );
    assert!(
        !w.local.calls()[n..].iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        w.local.calls()
    );
}

/// A `kern.maxproc` the kernel refuses is retried at the current value + 25%; the report
/// says what took, and maxprocperuid is 90% of that.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_maxproc_refused_retries_then_reports() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    w.local.refuse_sysctl("kern.maxproc", 32000);
    let o = w.setup(&["--yes"], "");
    let calls = w.local.calls();
    let first = find(&calls, "sudo /usr/sbin/sysctl -w kern.maxproc=32000").expect("tried 2x");
    let retry = find(&calls, "sudo /usr/sbin/sysctl -w kern.maxproc=20000").expect("retried");
    assert!(first < retry, "{calls:#?}");
    assert_eq!(w.local.sysctl("kern.maxproc"), Some(20000));
    assert_eq!(w.local.sysctl("kern.maxprocperuid"), Some(18000));
    let out = text(&o.stdout);
    assert!(out.contains("kern.maxproc=20000"), "{}", shown(&o));
    assert!(out.contains("kern.maxprocperuid=18000"), "{}", shown(&o));
    assert!(out.contains("refused: kern.maxproc=32000"), "{}", shown(&o));
    let installed = w.local.installed("dev.mmrc.sysctl.plist").unwrap();
    assert!(installed.contains("kern.maxproc=20000"), "{installed}");
    assert!(!installed.contains("32000"), "{installed}");
}

/// A `kern.maxproc` the kernel refuses at both 2x and +25% is recorded with the
/// value the kernel kept: the next setup, even with `--yes`, asks nothing and runs no sudo.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_refused_raise_not_asked_again() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    w.local.refuse_sysctl("kern.maxproc", 32000);
    w.local.refuse_sysctl("kern.maxproc", 20000);
    let o = w.setup(&["--yes"], "");
    let out = text(&o.stdout);
    assert!(
        out.contains("refused: kern.maxproc=32000 kern.maxproc=20000"),
        "{}",
        shown(&o)
    );
    assert_eq!(w.local.sysctl("kern.maxproc"), Some(16000));
    // maxprocperuid follows the maxproc the kernel kept.
    assert_eq!(w.local.sysctl("kern.maxprocperuid"), Some(14400));

    let n = w.local.calls().len();
    let o = w.setup(&["--yes"], "");
    assert!(
        !text(&o.stdout).contains("raise kernel limits"),
        "{}",
        shown(&o)
    );
    assert!(
        !w.local.calls()[n..].iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        &w.local.calls()[n..]
    );

    // The kernel's value changes (a new macOS): offered again.
    w.local.set_sysctl("kern.maxproc", 18000);
    let o = w.setup(&[], "n\n");
    assert!(
        text(&o.stdout).contains("kern.maxproc=36000"),
        "{}",
        shown(&o)
    );
}

/// Sudo itself failing (not in sudoers) is not the kernel refusing: nothing is
/// recorded, and the next setup offers the raise again.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_sudo_failure_is_asked_again() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    w.local.deny_sudo(true);
    let o = w.setup(&["--yes"], "");
    assert_eq!(w.local.sysctl("kern.maxproc"), Some(16000), "{}", shown(&o));
    w.local.deny_sudo(false);
    let o = w.setup(&["--yes"], "");
    assert!(
        text(&o.stdout).contains("raise kernel limits"),
        "{}",
        shown(&o)
    );
    assert_eq!(w.local.sysctl("kern.maxproc"), Some(32000), "{}", shown(&o));
}

/// Where setup keeps its records: a per-user app-state dir, whatever
/// `MMRC_CONFIG` says.
fn records_dir(w: &World) -> PathBuf {
    if cfg!(target_os = "macos") {
        w.home().join("Library/Application Support/mmrc")
    } else if cfg!(windows) {
        w.home().join("AppData/Roaming/mmrc/setup")
    } else {
        w.home().join(".local/state/mmrc")
    }
}

/// Setup's records live in the per-user app-state dir, not the state dir (a
/// cache dir macOS may empty) nor beside the config file, and undo setup from there.
#[test]
fn records_live_in_the_app_state_dir() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    let before = "[build]\nrustc-wrapper = \"/opt/homebrew/bin/sccache\"\n";
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(w.cargo_config(), before).unwrap();
    let o = w.setup(&["--yes"], "");
    let rec = records_dir(&w).join("cargo-config-record.toml");
    assert!(rec.is_file(), "{}", shown(&o));
    let config_dir = w.config().parent().unwrap().to_path_buf();
    assert!(!config_dir.join("cargo-config-record.toml").exists());
    assert!(!w.t().join("state/cargo-config-record.toml").exists());
    let sysctl = records_dir(&w).join("sysctl-record.toml");
    if cfg!(target_os = "macos") {
        assert!(sysctl.is_file(), "{}", shown(&o));
        assert!(!config_dir.join("sysctl-record.toml").exists());
    }
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(std::fs::read_to_string(w.cargo_config()).unwrap(), before);
    if cfg!(target_os = "macos") {
        assert!(
            w.local
                .calls()
                .contains(&"sudo /bin/rm -f /Library/LaunchDaemons/dev.mmrc.sysctl.plist".into()),
            "the sysctl record found the boot plist\n{}",
            shown(&o)
        );
        assert!(!sysctl.exists());
    }
}

/// A dry run writes nothing, not even to set a corrupt record aside.
#[test]
fn dry_runs_leave_corrupt_records_alone() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    let dir = records_dir(&w);
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["cargo-config-record.toml", "sysctl-record.toml"] {
        std::fs::write(dir.join(f), "not [ toml").unwrap();
    }
    let dirs = [w.home(), w.t().join("state")];
    let snap = snapshot(&dirs);
    let o = w.setup(&["--dry-run"], "");
    assert_unchanged(&snapshot(&dirs), &snap, &shown(&o));
    let o = run(&mut w.mmrc(&["uninstall", "--dry-run", "--purge"]), "");
    assert_unchanged(&snapshot(&dirs), &snap, &shown(&o));
    assert!(
        text(&o.stderr).contains("could not be read"),
        "{}",
        shown(&o)
    );
}

/// A later run that raises less keeps the earlier runs' raises in the boot plist.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_boot_plist_keeps_earlier_raises() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    w.local.refuse_sysctl("kern.ipc.somaxconn", 1024);
    let o = w.setup(&["--yes"], "");
    let plist = w.local.installed("dev.mmrc.sysctl.plist").unwrap();
    assert!(!plist.contains("somaxconn"), "{plist}\n{}", shown(&o));
    assert!(plist.contains("kern.maxproc=32000"), "{plist}");

    // A new macOS: somaxconn starts lower and takes 1024 now; only it is raised.
    w.local.allow_sysctl("kern.ipc.somaxconn");
    w.local.set_sysctl("kern.ipc.somaxconn", 256);
    let o = w.setup(&["--yes"], "");
    let calls = w.local.calls();
    assert!(
        calls.contains(&"sudo /usr/sbin/sysctl -w kern.ipc.somaxconn=1024".to_string()),
        "{calls:#?}\n{}",
        shown(&o)
    );
    let plist = w.local.installed("dev.mmrc.sysctl.plist").unwrap();
    for want in [
        "kern.ipc.somaxconn=1024",
        "kern.maxproc=32000",
        "kern.maxprocperuid=28800",
    ] {
        assert!(plist.contains(want), "{want}: {plist}");
    }
}

/// When the boot plist is installed but loading it fails, it still runs at every
/// boot: setup says so, records it, and doesn't offer the raise again.
#[test]
#[cfg(target_os = "macos")]
fn sysctl_boot_plist_installed_but_not_loaded() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    std::fs::write(w.local.dir.join("launchctl.bootstrap-fail"), "").unwrap();
    let o = w.setup(&["--yes"], "");
    assert!(w.local.installed("dev.mmrc.sysctl.plist").is_some());
    let out = text(&o.stdout);
    assert!(out.contains("(kept across reboots: "), "{}", shown(&o));
    assert!(!out.contains("not kept across reboots"), "{}", shown(&o));
    let o = w.setup(&["--yes"], "");
    assert!(
        !text(&o.stdout).contains("raise kernel limits with sudo"),
        "asked again: {}",
        shown(&o)
    );
}

/// The farm upgrade's `service refresh` brings an installed
/// service up to date and never installs one the user did not.
#[test]
fn service_refresh_only_updates_an_installed_service() {
    let w = World::new(LocalRustc::Missing);
    let o = run(&mut w.mmrc(&["service", "refresh"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!service_file(&w).exists(), "none installed: {}", shown(&o));
    assert!(
        text(&o.stdout).contains("nothing to refresh"),
        "{}",
        shown(&o)
    );
    let o = run(&mut w.mmrc(&["service", "install"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let current = std::fs::read_to_string(service_file(&w)).unwrap();
    // An older definition (the binary changed under it): refreshed.
    std::fs::write(service_file(&w), "an older definition").unwrap();
    let o = run(&mut w.mmrc(&["service", "refresh"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(std::fs::read_to_string(service_file(&w)).unwrap(), current);
    let o = run(&mut w.mmrc(&["service", "refresh"]), "");
    assert!(text(&o.stdout).contains("up to date"), "{}", shown(&o));
}

/// A refresh after only the binary changed (its stamp differs, the definition does not) under
/// a loaded service writes nothing and reloads nothing: the daemon restarts on the new binary
/// by itself, once.
#[test]
fn service_refresh_after_a_new_binary_reloads_nothing() {
    let w = World::new(LocalRustc::Missing);
    let o = run(&mut w.mmrc(&["service", "install"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let stamp = w.t().join("state/service.stamp");
    let current = std::fs::read_to_string(&stamp).unwrap();
    std::fs::write(&stamp, "an older binary\n").unwrap();
    let o = run(&mut w.mmrc(&["service", "refresh"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let out = text(&o.stdout);
    assert!(out.contains("not reloaded"), "{}", shown(&o));
    assert!(
        !out.contains("wrote") && !out.contains("no launchctl"),
        "{}",
        shown(&o)
    );
    assert_eq!(std::fs::read_to_string(&stamp).unwrap(), current);
    let o = run(&mut w.mmrc(&["service", "refresh"]), "");
    assert!(text(&o.stdout).contains("up to date"), "{}", shown(&o));
}

/// The service's file for `w`.
fn service_file(w: &World) -> PathBuf {
    service_file_in(&w.home())
}

/// The service's file for `HOME` = `home` (the tests set no `XDG_CONFIG_HOME`).
fn service_file_in(home: &Path) -> PathBuf {
    if cfg!(windows) {
        home.join(r"AppData\Local\mmrc\service\daemon.xml")
    } else if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents/dev.mmrc.daemon.plist")
    } else {
        home.join(".config/systemd/user/mmrc.service")
    }
}

/// Every file under `dirs`: its path, bytes and mode (sockets and fifos: path only). Every entry
/// under `dirs`: a file's content digest (streamed) and mode; anything else but a directory as
/// `("", 0)`. A digest, not the bytes, since a rustup `HOME` holds a whole cloned sysroot (about
/// 340 MB); compare with [`assert_unchanged`]. macOS's `.DS_Store` files are left out: Finder
/// writes them (in the clone of a sysroot that has them too) whenever it likes, and mmrc never
/// does.
fn snapshot(dirs: &[PathBuf]) -> Snapshot {
    fn mode(m: &std::fs::Metadata) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            m.permissions().mode()
        }
        #[cfg(windows)]
        {
            u32::from(m.permissions().readonly())
        }
    }
    fn walk(d: &Path, out: &mut Snapshot) {
        let Ok(rd) = std::fs::read_dir(d) else {
            return;
        };
        for e in rd.flatten() {
            if e.file_name() == ".DS_Store" {
                continue;
            }
            let p = e.path();
            let m = std::fs::symlink_metadata(&p).unwrap();
            if m.is_dir() {
                walk(&p, out);
            } else if m.is_file() {
                let mut h = blake3::Hasher::new();
                h.update_reader(std::fs::File::open(&p).unwrap()).unwrap();
                out.insert(p, (h.finalize().to_hex().to_string(), mode(&m)));
            } else {
                out.insert(p, (String::new(), 0));
            }
        }
    }
    let mut out = Snapshot::new();
    for d in dirs {
        walk(d, &mut out);
    }
    out
}

/// What [`snapshot`] records: each path's content digest and mode.
type Snapshot = std::collections::BTreeMap<PathBuf, (String, u32)>;

/// Panic unless `now` is `then`, naming the paths added, removed or changed (at most 50), then
/// `context`.
#[track_caller]
fn assert_unchanged(now: &Snapshot, then: &Snapshot, context: &str) {
    if now == then {
        return;
    }
    let mut diff: Vec<String> = then
        .iter()
        .filter_map(|(p, v)| match now.get(p) {
            None => Some(format!("removed {}", p.display())),
            Some(w) if w != v => Some(format!("changed {} {v:?} -> {w:?}", p.display())),
            Some(_) => None,
        })
        .collect();
    diff.extend(
        now.keys()
            .filter(|p| !then.contains_key(*p))
            .map(|p| format!("added {}", p.display())),
    );
    let n = diff.len();
    diff.truncate(50);
    panic!("{n} paths differ:\n{}\n{context}", diff.join("\n"));
}

/// Setup links `~/.mmrc/bin/cargo` to mmrc and appends the
/// marked PATH block to the login profile (the fake login shell is `sh`: `~/.profile`), once,
/// after one backup. Uninstall takes the block and the links out again.
#[test]
// Unix only: a login profile.
#[cfg(unix)]
fn setup_adds_path_block_once() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let profile = w.home().join(".profile");
    let before = std::fs::read_to_string(&profile).unwrap();
    let block = &mmrc::activation::block(false);
    for _ in 0..2 {
        let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    }
    let after = std::fs::read_to_string(&profile).unwrap();
    assert_eq!(after.matches(block).count(), 1, "{after}");
    // Last: after the rustup line setup also writes, so ~/.mmrc/bin comes first.
    assert!(
        after.starts_with(&before) && after.ends_with(block),
        "{after}"
    );
    let b = backups(&profile);
    assert_eq!(b.len(), 1, "{b:?}");
    let shim = w.home().join(".mmrc/bin/cargo");
    assert_eq!(std::fs::read_link(&shim).unwrap(), bin);
    // The second run asked nothing about it.
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "");
    assert!(!text(&o.stdout).contains("[y/N]"), "{}", shown(&o));

    let o = run(&mut w.mmrc_bin(&bin, &["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let left = std::fs::read_to_string(&profile).unwrap();
    assert!(!left.contains(".mmrc/bin"), "{left}\n{}", shown(&o));
    assert_eq!(left, after.replace(block, ""));
    for l in ["cargo", "mmrc-rustdoc"] {
        let p = w.home().join(".mmrc/bin").join(l);
        assert!(std::fs::symlink_metadata(&p).is_err(), "{l} left");
    }
    assert!(bin.is_file(), "the binary itself stays");
}

/// `mmrc` installed elsewhere (`cargo install` into `~/.cargo/bin`, not on every PATH):
/// setup links `~/.mmrc/bin/mmrc` to it, so a new shell finds `mmrc top`; a second run
/// changes nothing; uninstall removes the link and keeps the binary.
#[test]
fn setup_links_the_mmrc_command() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let dir = w.home().join(".cargo/bin");
    std::fs::create_dir_all(&dir).unwrap();
    copy(Path::new(BIN), &dir.join(exe("mmrc")));
    let bin = canonical(&dir.join(exe("mmrc")));
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let command = w.home().join(".mmrc/bin").join(exe("mmrc"));
    assert!(links_to(&command, &bin), "{}", shown(&o));
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!text(&o.stdout).contains("linked"), "{}", shown(&o));
    let o = run(&mut w.mmrc_bin(&bin, &["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(
        std::fs::symlink_metadata(&command).is_err(),
        "{}",
        shown(&o)
    );
    assert!(bin.is_file(), "the binary itself stays");
}

/// Setup says plain cargo goes through mmrc only when a new login shell
/// finds the shim first, not merely because the PATH block is in the profile: a line after
/// the block that puts another cargo first is named as a to-do.
#[test]
// Unix only: a login profile.
#[cfg(unix)]
fn shim_reported_only_when_login_shell_finds_it() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("plain cargo: through mmrc"),
        "{}",
        shown(&o)
    );
    // Another cargo, put first after the block (as rustup's fish snippet did, loaded after
    // mmrc's).
    let other = w.t().join("othercargo");
    std::fs::create_dir_all(&other).unwrap();
    // Not `copy`: some systems have `true` as a link relative to its dir.
    std::fs::copy("/usr/bin/true", other.join("cargo")).unwrap();
    let profile = w.home().join(".profile");
    let mut text_now = std::fs::read_to_string(&profile).unwrap();
    text_now.push_str(&format!("export PATH=\"{}:$PATH\"\n", other.display()));
    std::fs::write(&profile, text_now).unwrap();
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "");
    let out = text(&o.stdout);
    assert!(!out.contains("plain cargo: through mmrc"), "{}", shown(&o));
    assert!(
        out.contains("to do: plain cargo:")
            && out.contains(&other.join("cargo").display().to_string()),
        "{}",
        shown(&o)
    );
}

/// A login shell with no profile setup can edit (tcsh) gets the cargo link
/// once. The PATH step is the user's: later runs name it as a to-do and ask nothing.
#[test]
// Unix only: login shells and their profiles.
#[cfg(unix)]
fn shim_not_reasked_when_shell_has_no_profile() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    // A tcsh that behaves like the fake login shell.
    let tcsh = w.t().join("tcshbin/tcsh");
    std::fs::create_dir_all(tcsh.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &tcsh).unwrap();
    let o = run(
        w.mmrc_bin(&bin, &["setup", "--yes"]).env("SHELL", &tcsh),
        "",
    );
    let shim = w.home().join(".mmrc/bin/cargo");
    assert_eq!(std::fs::read_link(&shim).unwrap(), bin, "{}", shown(&o));
    let o = run(w.mmrc_bin(&bin, &["setup"]).env("SHELL", &tcsh), "");
    let out = text(&o.stdout);
    assert!(!out.contains("let plain cargo admit"), "{}", shown(&o));
    assert!(
        out.contains("to do: plain cargo: put ") && out.contains("first on PATH"),
        "{}",
        shown(&o)
    );
}

/// A PATH block whose end marker the user deleted is left as it is (removing
/// to the end of the file would take their lines too); uninstall names the lines to remove.
#[test]
// Unix only: a login profile.
#[cfg(unix)]
fn uninstall_leaves_unclosed_path_block() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = w.installed_bin();
    let o = run(&mut w.mmrc_bin(&bin, &["setup", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let profile = w.home().join(".profile");
    let edited = std::fs::read_to_string(&profile)
        .unwrap()
        .replace("# <<< mmrc <<<\n", "export MINE=1\n");
    std::fs::write(&profile, &edited).unwrap();
    let o = run(&mut w.mmrc_bin(&bin, &["uninstall", "--yes"]), "");
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), edited);
    let err = text(&o.stderr);
    assert!(
        err.contains("Remove these lines by hand:\n    # >>> mmrc >>>\n    case \"$PATH:\" in"),
        "{}",
        shown(&o)
    );
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
}

/// Setup, then `uninstall --yes`, puts the cargo config back byte for byte, sccache
/// wrapper and comments included; removes the service and the boot-time kernel limits; keeps
/// the state dir. Run again, it asks nothing and changes nothing.
#[test]
fn uninstall_restores_setup_changes_and_is_idempotent() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    let before = "# mine\n[build]\nrustc-wrapper = \"/opt/homebrew/bin/sccache\" # cache\n\n\
                  [net]\ngit-fetch-with-cli = true\n";
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(w.cargo_config(), before).unwrap();
    // The agent pointer setup adds, in a file linked into a dotfiles dir.
    let mine = "# my rules\n";
    let md = w.home().join(".claude/CLAUDE.md");
    std::fs::create_dir_all(md.parent().unwrap()).unwrap();
    // Windows: a file of its own (a file symlink needs Developer Mode there).
    let dotfile = if cfg!(unix) {
        w.t().join("dotfiles/CLAUDE.md")
    } else {
        md.clone()
    };
    std::fs::create_dir_all(dotfile.parent().unwrap()).unwrap();
    std::fs::write(&dotfile, mine).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&dotfile, &md).unwrap();
    let o = w.setup(&["--yes"], "");
    let written = std::fs::read_to_string(w.cargo_config()).unwrap();
    assert!(!written.contains("sccache"), "{written}\n{}", shown(&o));
    let link = under(&w.home(), ".mmrc/libexec").join(exe("rustc"));
    assert!(written.contains("rustc = "), "{written}\n{}", shown(&o));
    assert!(std::fs::symlink_metadata(&link).is_ok(), "{}", shown(&o));
    let bin_dir = w.home().join(".mmrc").join("bin");
    if cfg!(windows) {
        assert!(
            w.user_path().starts_with(&bin_dir.display().to_string()),
            "{}\n{}",
            w.user_path(),
            shown(&o)
        );
        assert!(w.run_value().is_file(), "{}", shown(&o));
        assert!(w.t().join("firewall").is_file(), "{}", shown(&o));
    }
    assert!(
        std::fs::read_to_string(&md)
            .unwrap()
            .contains("mmrc agents"),
        "{}",
        shown(&o)
    );
    assert!(service_file(&w).is_file(), "{}", shown(&o));
    if cfg!(target_os = "macos") {
        assert!(w.local.installed("dev.mmrc.sysctl.plist").is_some());
    }

    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(
        std::fs::read_to_string(w.cargo_config()).unwrap(),
        before,
        "{}",
        shown(&o)
    );
    assert!(!service_file(&w).exists(), "{}", shown(&o));
    assert!(
        std::fs::symlink_metadata(&link).is_err(),
        "the rustc link stays: {}",
        shown(&o)
    );
    assert!(!link.parent().unwrap().exists(), "{}", shown(&o));
    assert_eq!(std::fs::read_to_string(&md).unwrap(), mine, "{}", shown(&o));
    #[cfg(unix)]
    assert!(md.is_symlink(), "the dotfiles link was replaced");
    if cfg!(windows) {
        assert!(
            !w.user_path().contains(&bin_dir.display().to_string()),
            "{}\n{}",
            w.user_path(),
            shown(&o)
        );
        assert!(!w.run_value().exists(), "{}", shown(&o));
        assert!(!w.t().join("firewall").exists(), "{}", shown(&o));
    }
    // Builds already running may bring the daemon back: said.
    assert!(
        text(&o.stdout).contains("note: cargo builds started before this"),
        "{}",
        shown(&o)
    );
    if cfg!(target_os = "macos") {
        let calls = w.local.calls();
        assert!(
            calls.contains(
                &"sudo /bin/rm -f /Library/LaunchDaemons/dev.mmrc.sysctl.plist".to_string()
            ),
            "{calls:#?}\n{}",
            shown(&o)
        );
        assert!(w.local.installed("dev.mmrc.sysctl.plist").is_none());
    }
    assert!(w.t().join("state").is_dir(), "kept without --purge");

    // Again: nothing to undo, nothing asked, nothing run with sudo.
    let n = w.local.calls().len();
    let snap = snapshot(&[w.home(), w.t().join("state")]);
    let o = run(&mut w.mmrc(&["uninstall"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!text(&o.stdout).contains("[y/N]"), "{}", shown(&o));
    assert!(
        !text(&o.stdout).contains("note: cargo builds"),
        "{}",
        shown(&o)
    );
    assert!(
        !w.local.calls()[n..].iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        &w.local.calls()[n..]
    );
    assert_unchanged(&snapshot(&[w.home(), w.t().join("state")]), &snap, "");
}

/// `uninstall --dry-run` says what it would undo and writes nothing; `--purge`
/// also deletes the state dir; a config setup created is removed.
#[test]
fn uninstall_dry_run_writes_nothing_then_purges() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    // mmrc creates (and marks) its state dir: --purge may delete it.
    std::fs::remove_dir_all(w.t().join("state")).unwrap();
    let o = w.setup(&["--yes"], "");
    assert!(w.cargo_config().is_file(), "{}", shown(&o));
    let n = w.local.calls().len();
    let dirs = [w.home(), w.t().join("state")];
    let snap = snapshot(&dirs);
    let o = run(&mut w.mmrc(&["uninstall", "--dry-run", "--purge"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let out = text(&o.stdout);
    for want in [
        "would ask: remove",
        "would ask: remove the mmrc service",
        "would ask: delete the store, pools and state",
    ] {
        assert!(out.contains(want), "{want}\n{}", shown(&o));
    }
    if cfg!(target_os = "macos") {
        assert!(
            out.contains("would ask: remove the boot-time kernel limits"),
            "{}",
            shown(&o)
        );
    }
    assert_unchanged(&snapshot(&dirs), &snap, &shown(&o));
    assert!(
        !w.local.calls()[n..].iter().any(|c| c.starts_with("sudo ")),
        "{:#?}",
        &w.local.calls()[n..]
    );

    // This Mac's signing identity (setup's service install makes it on macOS) goes too.
    let signing = w.home().join(".mmrc/signing");
    std::fs::create_dir_all(&signing).unwrap();
    std::fs::write(signing.join("identity"), "x").unwrap();
    let o = run(&mut w.mmrc(&["uninstall", "--yes", "--purge"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!w.cargo_config().exists(), "{}", shown(&o));
    assert!(!w.t().join("state").exists(), "{}", shown(&o));
    assert!(!signing.exists(), "{}", shown(&o));
}

/// `--purge` deletes only mmrc's own data: a `[[store]]` root mmrc
/// never made a store (no marker) keeps everything, its `tmp/` and `entries/` included; a
/// `MMRC_DIR` mmrc did not create is not deleted.
#[test]
fn purge_deletes_only_mmrc_data() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let shared = w.t().join("shared");
    for d in ["blobs/ab", "entries/blog", "manifests", "tmp"] {
        std::fs::create_dir_all(shared.join(d)).unwrap();
    }
    std::fs::write(shared.join("blobs/ab/abcdef"), "mine").unwrap();
    std::fs::write(shared.join("entries/blog/post.md"), "mine").unwrap();
    std::fs::write(shared.join("tmp/user-file.txt"), "mine").unwrap();
    std::fs::write(shared.join("my-notes.txt"), "mine").unwrap();
    let config = w.config();
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let mount = shared.ancestors().last().unwrap().display().to_string();
    std::fs::write(
        &config,
        format!(
            "[[store]]\nmount = {}\nroot = {}\n",
            tq(&mount),
            tq(shared.display())
        ),
    )
    .unwrap();
    // The state dir was made by the test, not mmrc.
    std::fs::write(w.t().join("state/my-state-notes.txt"), "mine").unwrap();
    let o = w.setup(&["--yes"], "");
    assert!(service_file(&w).is_file(), "{}", shown(&o));
    let o = run(&mut w.mmrc(&["uninstall", "--yes", "--purge"]), "");
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    for f in [
        "my-notes.txt",
        "tmp/user-file.txt",
        "entries/blog/post.md",
        "blobs/ab/abcdef",
    ] {
        assert_eq!(
            std::fs::read_to_string(shared.join(f)).unwrap(),
            "mine",
            "{f}\n{}",
            shown(&o)
        );
    }
    let err = text(&o.stderr);
    assert!(
        err.contains(&format!("not deleting {}", shared.display()))
            && err.contains("no .mmrc-store"),
        "{}",
        shown(&o)
    );
    assert!(err.contains("mmrc did not create it"), "{}", shown(&o));
    assert!(w.t().join("state/my-state-notes.txt").is_file());
}

/// A `Supervised` dropped while its supervisor is between its `stop` check
/// and publishing the daemon it is starting still ends that daemon, and the drop returns. The
/// window is held open: the daemon log is a FIFO, so the supervisor blocks opening it (past
/// its `stop` check, no pid published) until this test opens it for reading, after the drop
/// has begun. Before the fix the supervisor then published a daemon nobody would kill and
/// waited on it, and the drop's join never returned.
#[test]
// Unix only: a FIFO.
#[cfg(unix)]
fn supervised_drop_during_a_start_ends_that_daemon() {
    use std::os::unix::ffi::OsStrExt;
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().to_path_buf();
    let pidfile = dir.join("daemon.pid");
    let daemon = dir.join("fake-daemon");
    write_script(
        &daemon,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 600\n",
            pidfile.display()
        ),
    );
    let log = std::ffi::CString::new(dir.join("test-daemon.log").as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid C string; creates a FIFO.
    assert_eq!(unsafe { libc::mkfifo(log.as_ptr(), 0o600) }, 0);
    let sup = common::harness::Supervised::start(&daemon, &dir, &[]);
    // The supervisor thread reaches the FIFO's open (and blocks) well within this.
    std::thread::sleep(Duration::from_millis(300));
    let (tx, rx) = std::sync::mpsc::channel();
    let dropper = std::thread::spawn(move || {
        drop(sup);
        let _ = tx.send(());
    });
    // `Drop` sets `stop`, finds no pid, and waits in its join.
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: a valid C string; blocks until the supervisor's open for writing meets it.
    let reader = unsafe { libc::open(log.as_ptr(), libc::O_RDONLY) };
    assert!(reader >= 0);
    let ended = rx.recv_timeout(Duration::from_secs(20)).is_ok();
    let pid = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|p| p.trim().parse::<libc::pid_t>().ok());
    if !ended {
        // Unblock the hung drop so this test fails rather than hangs.
        let deadline = Instant::now() + DAEMON_PATIENCE;
        let mut pid = pid;
        while pid.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            pid = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|p| p.trim().parse().ok());
        }
        if let Some(p) = pid {
            // SAFETY: the supervisor's unreaped child.
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
        let _ = rx.recv_timeout(DAEMON_PATIENCE);
    }
    // SAFETY: our descriptor.
    unsafe { libc::close(reader) };
    assert!(
        ended,
        "dropping a Supervised during a daemon start hung on the daemon it started"
    );
    dropper.join().unwrap();
    if let Some(p) = pid {
        // SAFETY: probes only.
        assert_ne!(
            unsafe { libc::kill(p, 0) },
            0,
            "the daemon {p} outlived the drop"
        );
    }
}

/// A daemon run in the foreground (not by its service) with `CARGO_HOME` = `<dir>/cargo-home`,
/// answering `status`.
fn foreground_daemon(dir: &Path) -> common::harness::Supervised {
    let cargo_home = dir.join("cargo-home");
    std::fs::create_dir_all(&cargo_home).unwrap();
    let d = common::harness::Supervised::start(
        Path::new(BIN),
        dir,
        &[("CARGO_HOME", cargo_home.to_str().unwrap())],
    );
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while common::harness::status_json(dir).is_none() {
        assert!(Instant::now() < deadline, "daemon never answered");
        std::thread::sleep(Duration::from_millis(20));
    }
    d
}

/// `mmrc doctor` for state dir `dir`; its stdout.
fn doctor(dir: &Path, env: &[(&str, &Path)]) -> String {
    let mut c = common::harness::rf(dir, &["doctor"]);
    for (k, v) in env {
        c.env(k, v);
    }
    text(&c.output().unwrap().stdout)
}

/// Cargo's configured wrapper is another binary than the daemon's: `status --json` and
/// doctor name both.
#[test]
fn daemon_reports_wrapper_drift() {
    let td = tempfile::tempdir().unwrap();
    let dir = td.path();
    let cargo_home = dir.join("cargo-home");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::write(
        cargo_home.join("config.toml"),
        "[build]\nrustc-wrapper = \"/tmp/x/mmrc\"\n",
    )
    .unwrap();
    let _d = foreground_daemon(dir);
    let s = common::harness::status_json(dir).unwrap();
    let exe = Path::new(BIN).canonicalize().unwrap();
    let drift = s["wrapper_drift"]
        .as_str()
        .unwrap_or_else(|| panic!("{s:#}"));
    assert_eq!(drift, format!("/tmp/x/mmrc vs {}", exe.display()));
    let out = doctor(dir, &[]);
    assert!(
        out.lines()
            .any(|l| l.contains("/tmp/x/mmrc") && l.contains(exe.to_str().unwrap())),
        "{out}"
    );

    // The daemon's own binary: no drift.
    std::fs::write(
        cargo_home.join("config.toml"),
        format!("[build]\nrustc-wrapper = {}\n", tq(BIN)),
    )
    .unwrap();
    let s = common::harness::status_json(dir).unwrap();
    assert!(s["wrapper_drift"].is_null(), "{s:#}");
}

/// A daemon the service manager didn't start is flagged by doctor.
#[test]
fn doctor_flags_daemon_not_from_service() {
    let td = tempfile::tempdir().unwrap();
    let _d = foreground_daemon(td.path());
    let s = common::harness::status_json(td.path()).unwrap();
    assert_eq!(s["started_by_service"], false, "{s:#}");
    let out = doctor(td.path(), &[]);
    assert!(
        out.contains("daemon not started by its service: run mmrc setup"),
        "{out}"
    );
}

/// More than 100 reconnects today, with `kern.ipc.somaxconn` below 1024: doctor points at
/// setup's offer, with the count.
#[test]
#[cfg(target_os = "macos")]
fn doctor_hints_somaxconn_after_reconnects() {
    use mmrc::wrapper::events::{WrapperEvent, record};
    let td = tempfile::tempdir().unwrap();
    let dir = td.path();
    let sysctl = |v: u32| {
        let p = dir.join(format!("sysctl-{v}"));
        write_script(&p, &format!("#!/bin/sh\necho {v}\n"));
        p
    };
    let (low, high) = (sysctl(128), sysctl(1024));
    let hint = "connects were retried today because the daemon's listen backlog was full: \
                accept mmrc setup's kern.ipc.somaxconn offer";
    for _ in 0..100 {
        record(dir, &WrapperEvent::Reconnected { waited_ms: 3 }, 1, "demo");
    }
    let out = doctor(dir, &[("MMRC_TEST_SYSCTL", &low)]);
    assert!(!out.contains(hint), "{out}");
    record(dir, &WrapperEvent::Reconnected { waited_ms: 3 }, 1, "demo");
    let out = doctor(dir, &[("MMRC_TEST_SYSCTL", &low)]);
    assert!(out.contains(&format!("101 {hint}")), "{out}");
    let out = doctor(dir, &[("MMRC_TEST_SYSCTL", &high)]);
    assert!(!out.contains(hint), "{out}");
}

// ---- the consented peer upgrade ----

/// A peer's daemon as its service runs it: `<p>/.mmrc/bin/mmrc daemon` with `HOME` =
/// `MMRC_DIR` = `p`, started again whenever it exits (launchd's `KeepAlive`). `first_env`
/// applies to the first start only (the old build's hooks). Stopped when dropped.
struct PeerService {
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    starts: Arc<AtomicUsize>,
    pid: Arc<std::sync::Mutex<Option<mmrc::sys::Pid>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PeerService {
    fn start(p: &Path, first_env: &[(&str, String)]) -> PeerService {
        use common::harness::{scrubbed_env, set_env};
        let mut env = scrubbed_env();
        set_env(&mut env, "HOME", p);
        set_env(&mut env, "MMRC_DIR", p);
        set_env(&mut env, "MMRC_TEST_HOST", PEER);
        let mut first = env.clone();
        for (k, v) in first_env {
            set_env(&mut first, k, v);
        }
        let spec = |env: Vec<(std::ffi::OsString, std::ffi::OsString)>| Spec {
            program: p.join(".mmrc/bin").join(exe("mmrc")),
            args: vec!["daemon".into()],
            env,
            cwd: Some(p.to_path_buf()),
        };
        let (first, later) = (spec(first), spec(env));
        let log = p.join("test-daemon.log");
        let stop = Arc::new(AtomicBool::new(false));
        let starts = Arc::new(AtomicUsize::new(0));
        let pid = Arc::new(std::sync::Mutex::new(None));
        let (s, n, id) = (stop.clone(), starts.clone(), pid.clone());
        let handle = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                    .unwrap();
                let which = if n.load(Ordering::SeqCst) == 0 {
                    &first
                } else {
                    &later
                };
                let mut child = spawn_logged(which, f, &[]);
                *id.lock().unwrap() = Some(child.pid);
                n.fetch_add(1, Ordering::SeqCst);
                if s.load(Ordering::SeqCst) {
                    let _ = child.kill();
                }
                let _ = child.wait();
                *id.lock().unwrap() = None;
            }
        });
        PeerService {
            dir: p.to_path_buf(),
            stop,
            starts,
            pid,
            handle: Some(handle),
        }
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }
}

impl Drop for PeerService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(p) = *self.pid.lock().unwrap() {
            // Our child, not yet reaped (cleared under this lock first).
            common::harness::kill_pid(p);
        }
        // The daemon it handed over to, if it did.
        if common::harness::daemon_lock_held(&self.dir)
            && let Some(p) = std::fs::read_to_string(self.dir.join("daemon.pid"))
                .ok()
                .and_then(|t| t.trim().parse().ok())
        {
            common::harness::kill_pid(p);
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// The client daemon (state dir and `HOME` `<root>/client`, made one farm with the peer at `p`
/// by [`upgrade_peer_dir`]), knowing where the peer listens.
fn upgrade_client(root: &Path, p: &Path) -> common::harness::Supervised {
    let c = root.join("client");
    common::harness::write_config_in(&c, "farm_port = 0\n");
    PeerWorld::introduce(&c, &PeerWorld::key_of(p), PeerWorld::address(p));
    common::harness::Supervised::start(
        Path::new(BIN),
        &c,
        &[
            ("MMRC_TEST_HOST", "client"),
            ("MMRC_TEST_PEER_BACKOFF_MS", "200"),
        ],
    )
}
/// The client's status of the peer, once `want` holds for it (panics after `within`).
fn peer_state_when(c: &Path, within: Duration, want: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + within;
    let mut last = String::new();
    loop {
        if let Some(s) = common::harness::status_json(c) {
            last = s["peers"][0]["state"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if want(&last) {
                return last;
            }
        }
        assert!(Instant::now() < deadline, "peer state: {last:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A peer dir `<root>/<name>` with this build installed as `~/.mmrc/bin/mmrc` (its
/// file id, to tell a replacement), a fixed farm port, and in one farm with the client dir
/// `<root>/client`, whose admin is the client.
fn upgrade_peer_dir(root: &Path, name: &str) -> (PathBuf, (u64, u64)) {
    let p = root.join(name);
    std::fs::create_dir_all(p.join(".mmrc/bin")).unwrap();
    common::harness::write_config_in(&p, &format!("farm_port = {}\n", free_port()));
    let c = root.join("client");
    std::fs::create_dir_all(&c).unwrap();
    PeerWorld::one_farm(&[(&c, "client"), (&p, PEER)]);
    let bin = p.join(".mmrc/bin").join(exe("mmrc"));
    copy(Path::new(BIN), &bin);
    (p, file_id(&bin))
}
fn file_id(p: &Path) -> (u64, u64) {
    mmrc::sys::fs::file_id(p).unwrap()
}

/// Prints what the daemons of these state dirs logged if the test fails.
struct LogsOnPanic([PathBuf; 2]);

impl Drop for LogsOnPanic {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for d in &self.0 {
            let logs = std::fs::read_dir(d.join("logs")).into_iter().flatten();
            let logs = logs.flatten().map(|e| e.path());
            for f in logs.chain([d.join("test-daemon.log")]) {
                let text = std::fs::read_to_string(&f).unwrap_or_default();
                eprintln!("--- {}\n{text}", f.display());
            }
        }
    }
}

/// A member at an older peer protocol gets the client's binary (renamed over its own), its
/// daemon drains into it and restarts, and the client connects.
#[test]
fn older_peer_upgraded() {
    let td = tempfile::Builder::new().prefix("rfu").tempdir().unwrap();
    let older = mmrc::remote::proto::PEER_PROTOCOL - 1;
    let (p, before) = upgrade_peer_dir(td.path(), "peer");
    let peer = PeerService::start(&p, &[("MMRC_TEST_PEER_PROTOCOL", older.to_string())]);
    let _client = upgrade_client(td.path(), &p);
    let c = td.path().join("client");
    // The client packs its own binary first: an unoptimized one of some 100 MB takes a busy
    // machine most of a minute.
    let _logs = LogsOnPanic([p.clone(), c.clone()]);
    let state = peer_state_when(&c, Duration::from_secs(600), |s| s == "connected");
    assert_eq!(state, "connected");
    let bin = p.join(".mmrc/bin").join(exe("mmrc"));
    assert_eq!(std::fs::read(&bin).unwrap(), std::fs::read(BIN).unwrap());
    assert_ne!(
        file_id(&bin),
        before,
        "the binary was replaced (renamed over)"
    );
    assert!(!p.join(".mmrc/bin").join(exe("mmrc.new")).exists());
    // Only the new binary's daemon speaks our protocol: started by the old one, or by its service.
    assert!(peer.starts() >= 1);
}
/// A member at a newer peer protocol is never touched: status says to upgrade this machine.
#[test]
fn newer_peer_never_downgraded() {
    let td = tempfile::Builder::new().prefix("rfn").tempdir().unwrap();
    let ours = mmrc::remote::proto::PEER_PROTOCOL;
    let newer = ours + 1;
    let (p, before) = upgrade_peer_dir(td.path(), "peer");
    let peer = PeerService::start(&p, &[("MMRC_TEST_PEER_PROTOCOL", newer.to_string())]);
    let _client = upgrade_client(td.path(), &p);
    let c = td.path().join("client");
    let state = peer_state_when(&c, Duration::from_secs(30), |s| {
        s.starts_with("incompatible")
    });
    assert_eq!(
        state,
        format!(
            "incompatible: protocol {newer} vs {ours}: this machine's mmrc is older: upgrade \
             mmrc on this machine"
        )
    );
    assert_eq!(file_id(&p.join(".mmrc/bin").join(exe("mmrc"))), before);
    assert!(!p.join(".mmrc/bin").join(exe("mmrc.new")).exists());
    assert_eq!(peer.starts(), 1);
}
/// `mmrc agents` prints the guide for coding agents (docs/agents.md): how to tell mmrc is
/// set up, how to build and plan builds, the notices, the rules, how to check a build and
/// troubleshoot, and the commands.
#[test]
fn agents_guide_prints() {
    let w = World::new(LocalRustc::Rustup);
    let o = w.mmrc(&["agents"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let out = text(&o.stdout);
    let guide =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/agents.md"))
            .unwrap();
    assert_eq!(out, guide);
    assert!(out.lines().count() < 200, "{} lines", out.lines().count());
    for want in [
        "## Is it set up?",
        "## Building",
        "## Planning builds",
        "## Troubleshooting",
        "~/.mmrc/bin/mmrc",
        "mmrc cargo",
        "mmrc help <command>",
        "mmrc status --here",
        "Do not cancel",
        "cargo clean",
        "CARGO_TARGET_DIR",
        "parallel",
        "mmrc doctor",
        "farm actions",
        "mmrc farm status --json",
        "## Environment",
        "--build-dir",
        "cargo-jobs.toml",
        "RUST_TEST_THREADS",
        "mmrc clean",
        "MMRC_DISABLE",
        "`FAIL`",
        "the storage folder",
    ] {
        assert!(out.contains(want), "no {want:?} in:\n{out}");
    }
    assert!(!out.to_lowercase().contains("ask the user"), "{out}");
    // Every command the guide lists for agents has its usage in the binary.
    let listed = out.split("## Commands for agents").nth(1).unwrap();
    for line in listed
        .lines()
        .filter(|l| l.trim_start().starts_with("mmrc "))
    {
        let cmd = line.split_whitespace().nth(1).unwrap();
        let o = w.mmrc(&["help", cmd]).output().unwrap();
        assert_eq!(o.status.code(), Some(0), "{cmd}: {}", shown(&o));
    }
}

/// `mmrc --help` points agents to `mmrc agents`; `mmrc help <command>` gives that command's
/// usage (`cargo`: what `mmrc cargo` adds); `mmrc run --help` is a question, not a binary.
#[test]
fn help_gives_one_commands_usage() {
    let w = World::new(LocalRustc::Rustup);
    let run = |args: &[&str]| {
        let o = w.mmrc(args).output().unwrap();
        (o.status.code(), text(&o.stdout), shown(&o))
    };
    let (code, out, all) = run(&["--help"]);
    assert_eq!(code, Some(0), "{all}");
    assert!(out.contains("`mmrc agents` is the guide"), "{out}");
    for (cmd, want) in [
        ("status", "mmrc status --here"),
        ("cargo", "--pool-status"),
        ("farm", "mmrc farm status"),
        ("run", "mmrc run <binary>"),
    ] {
        let (code, out, all) = run(&["help", cmd]);
        assert_eq!(code, Some(0), "{cmd}: {all}");
        assert!(out.contains(want), "{cmd}: {out}");
    }
    let (code, out, all) = run(&["run", "--help"]);
    assert_eq!(code, Some(0), "{all}");
    assert!(out.contains("mmrc run <binary>"), "{out}");
    let (code, _, all) = run(&["help", "no-such-command"]);
    assert_eq!(code, Some(2), "{all}");
    assert!(all.contains("unknown command \"no-such-command\""), "{all}");
    for (cmd, want) in [
        ("top", "mmrc top [--json]"),
        ("setup", "--dry-run"),
        ("uninstall", "--purge"),
        ("build-script", "mmrc build-script <script>"),
        ("doctor", "FAIL"),
        ("--help", "`mmrc agents` is the guide"),
    ] {
        let (code, out, all) = run(&["help", cmd]);
        assert_eq!(code, Some(0), "{cmd}: {all}");
        assert!(out.contains(want), "{cmd}: {out}");
    }
    // `--help` after a command prints its usage and runs nothing: the store keeps its
    // entries, the top view does not start, no build script is looked for.
    let shard = w.t().join("state/store/blobs/ab");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join("x"), "blob").unwrap();
    for (args, want) in [
        (&["clean", "--help"][..], "mmrc clean"),
        (&["top", "--help"][..], "mmrc top"),
        (&["metrics", "-h"][..], "mmrc metrics"),
        (&["build-script", "--help"][..], "mmrc build-script"),
    ] {
        let (code, out, all) = run(args);
        assert_eq!(code, Some(0), "{args:?}: {all}");
        assert!(out.contains(want), "{args:?}: {out}");
    }
    assert!(shard.join("x").is_file(), "clean --help emptied the store");
}

/// Setup offers (asked) the three-line pointer to `mmrc agents` in each coding
/// agent's instructions file that exists (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, ...),
/// adds it once, and only prints the lines when there is none; a dry run only shows it.
/// Declining is no failure.
#[test]
fn setup_offers_agent_pointer_once() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let o = w.mmrc(&["service", "install"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let md = under(&w.home(), ".claude/CLAUDE.md");
    let pointer = |s: &str| s.matches("`mmrc agents`").count();
    // No file: the lines are printed, nothing is created.
    let o = w.setup(&["--yes"], "");
    assert_eq!(pointer(&text(&o.stdout)), 1, "{}", shown(&o));
    assert!(!md.exists());
    std::fs::create_dir_all(md.parent().unwrap()).unwrap();
    let mine = "# my rules\n- be careful\n";
    std::fs::write(&md, mine).unwrap();
    // A dry run shows the offer and changes nothing.
    let o = w.setup(&["--dry-run"], "");
    assert!(
        text(&o.stdout).contains(&format!("would ask: add these lines to {}", md.display())),
        "{}",
        shown(&o)
    );
    assert_eq!(std::fs::read_to_string(&md).unwrap(), mine);
    // Declined: unchanged.
    w.setup(&[], "n\n");
    assert_eq!(std::fs::read_to_string(&md).unwrap(), mine);
    // Accepted: added once, after what was there; not offered again.
    w.setup(&["--yes"], "");
    let after = std::fs::read_to_string(&md).unwrap();
    assert!(after.starts_with(mine), "{after}");
    assert_eq!(pointer(&after), 1, "{after}");
    assert_eq!(after.lines().count(), mine.lines().count() + 8, "{after}");
    let o = w.setup(&["--yes"], "");
    assert_eq!(std::fs::read_to_string(&md).unwrap(), after);
    assert!(
        text(&o.stdout).contains("agent instructions: up to date"),
        "{}",
        shown(&o)
    );
    // Another agent's instructions file: offered there too, the first left as it is.
    let agents = under(&w.home(), ".codex/AGENTS.md");
    std::fs::create_dir_all(agents.parent().unwrap()).unwrap();
    std::fs::write(&agents, mine).unwrap();
    let o = w.setup(&["--yes"], "");
    let theirs = std::fs::read_to_string(&agents).unwrap();
    assert!(theirs.starts_with(mine), "{theirs}");
    assert_eq!(pointer(&theirs), 1, "{theirs}");
    assert_eq!(std::fs::read_to_string(&md).unwrap(), after);
    let out = text(&o.stdout);
    assert!(
        out.contains(&format!("pointer added to {}", agents.display())),
        "{}",
        shown(&o)
    );
    assert!(
        out.contains(&format!("up to date ({})", md.display())),
        "{}",
        shown(&o)
    );
}

/// `setup --storage <dir> --build-dir` records the folder, moves the store
/// there, writes the build dir's cargo config on it and includes that optionally from
/// `$CARGO_HOME/config.toml`; a second run changes nothing; uninstall takes the include out
/// and keeps the folder.
#[test]
fn setup_storage_moves_the_store_and_opts_into_the_build_dir() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let state = w.t().join("state");
    let old_store = state.join("store");
    for d in ["blobs", "entries", "manifests", "tmp"] {
        std::fs::create_dir_all(old_store.join(d)).unwrap();
    }
    std::fs::write(old_store.join("blobs/ab"), "blob").unwrap();
    // The drive's own `scratch` and `store` are the user's, never touched;
    // mmrc keeps its things in a `mmrc` folder of its own there.
    let drive = w.t().join("drive");
    std::fs::create_dir_all(drive.join("scratch/edit")).unwrap();
    std::fs::create_dir_all(drive.join("store/tmp")).unwrap();
    let storage = drive.join("mmrc");
    let dir = drive.display().to_string();
    let o = w.setup(&["--yes", "--storage", &dir, "--build-dir"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(text(&o.stdout).contains("storage:"), "{}", shown(&o));
    let cfg = std::fs::read_to_string(w.config()).unwrap();
    assert!(cfg.contains(&format!("storage = {}", tq(&dir))), "{cfg}");
    assert_eq!(
        std::fs::read_to_string(storage.join("store/blobs/ab")).unwrap(),
        "blob"
    );
    assert!(storage.join(".mmrc-storage").is_file(), "{}", shown(&o));
    assert!(!state.join("storage-move.toml").exists(), "{}", shown(&o));
    assert!(drive.join("scratch/edit").is_dir() && drive.join("store/tmp").is_dir());
    assert!(!drive.join("store/.mmrc-store").exists());
    assert!(!old_store.exists(), "{}", shown(&o));
    let file = storage.join("cargo-build-dir.toml");
    assert!(
        std::fs::read_to_string(&file).unwrap().contains(&format!(
            "{}/{{workspace-path-hash}}",
            storage.join("build").display()
        )),
        "{}",
        shown(&o)
    );
    let included = std::fs::read_to_string(w.cargo_include()).unwrap();
    assert!(
        included.contains(&format!(
            "{{ path = {}, optional = true }}",
            tq(file.display())
        )),
        "{included}"
    );
    let cc = std::fs::read_to_string(w.cargo_config()).unwrap();
    // Again: nothing to do; nor through another spelling of the folder, or the
    // `mmrc` folder itself, as `status` shows it.
    let alias = w.t().join("alias");
    dir_link(&drive, &alias);
    for d in [
        dir.clone(),
        alias.display().to_string(),
        storage.display().to_string(),
    ] {
        let o = w.setup(&["--yes", "--storage", &d, "--build-dir"], "");
        let out = text(&o.stdout);
        assert!(out.contains("storage: up to date"), "{d}: {}", shown(&o));
        assert!(out.contains("build dir: up to date"), "{d}: {}", shown(&o));
        assert_eq!(std::fs::read_to_string(w.cargo_config()).unwrap(), cc);
        let cfg = std::fs::read_to_string(w.config()).unwrap();
        assert!(cfg.contains(&format!("storage = {}", tq(&dir))), "{cfg}");
    }
    // A folder whose parent is missing (a drive not mounted) is refused, nothing made.
    let o = w.setup(&["--yes", "--storage", "/nonexistent-drive/rf"], "");
    assert_ne!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!Path::new("/nonexistent-drive").exists());
    // Uninstall: the include goes, the folder stays.
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let cc = std::fs::read_to_string(w.cargo_config()).unwrap_or_default();
    assert!(!cc.contains("include"), "{cc}");
    assert!(!w.cargo_include().exists());
    assert!(storage.join("store/blobs/ab").exists());
}

/// A `mmrc` folder in the chosen one that mmrc did not make is
/// refused and left as it was; so is a folder inside the old store, pools or
/// scratch, or inside the state dir. Nothing moves, and the config is not changed.
#[test]
fn setup_storage_refuses_foreign_and_overlapping_folders() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let state = w.t().join("state");
    std::fs::create_dir_all(state.join("store/blobs")).unwrap();
    std::fs::write(state.join("store/blobs/ab"), "blob").unwrap();
    let theirs = w.t().join("drive/mmrc");
    std::fs::create_dir_all(&theirs).unwrap();
    std::fs::write(theirs.join("notes"), "mine").unwrap();
    let inside_scratch = state.join("scratch/x");
    std::fs::create_dir_all(&inside_scratch).unwrap();
    for (dir, why) in [
        (w.t().join("drive"), "mmrc did not make it"),
        (inside_scratch, "inside one another"),
        (state.join("elsewhere"), "inside one another"),
    ] {
        let d = dir.display().to_string();
        let o = w.setup(&["--yes", "--storage", &d], "");
        assert_ne!(o.status.code(), Some(0), "{d}: {}", shown(&o));
        assert!(shown(&o).contains(why), "{d}: {}", shown(&o));
        let cfg = std::fs::read_to_string(w.config()).unwrap_or_default();
        assert!(!cfg.contains("storage ="), "{d}: {cfg}");
        assert!(state.join("store/blobs/ab").exists(), "{d}");
    }
    assert_eq!(
        std::fs::read_dir(&theirs).unwrap().count(),
        1,
        "the user's folder was touched"
    );
}

/// A move cut short (setup killed after recording it) is finished by
/// the next `mmrc setup`; pools in use stay pending until a run finds them free; the
/// build dir include follows the storage folder; a store already at the new place is kept,
/// and the advice is to delete the old one, never `mmrc clean` (which empties both).
#[test]
fn setup_storage_finishes_an_interrupted_move() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let state = w.t().join("state");
    // A first storage folder, with the build dir opted in.
    let a = w.t().join("a");
    std::fs::create_dir_all(&a).unwrap();
    let ad = a.display().to_string();
    let o = w.setup(&["--yes", "--storage", &ad, "--build-dir"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let a_rf = a.join("mmrc");
    std::fs::create_dir_all(a_rf.join("store/blobs")).unwrap();
    std::fs::write(a_rf.join("store/blobs/ab"), "blob").unwrap();
    let ck = a_rf.join("pools/c1");
    std::fs::create_dir_all(ck.join("slot-0/debug")).unwrap();
    let slot = std::fs::File::create(ck.join("slot-0.lock")).unwrap();
    // What a setup killed mid-move to `b` leaves: the move recorded, the config switched, the
    // new folder made but not ready.
    let b = w.t().join("b");
    let b_rf = b.join("mmrc");
    std::fs::create_dir_all(&b_rf).unwrap();
    std::fs::write(b_rf.join(".mmrc-storage-moving"), "").unwrap();
    std::fs::write(
        state.join("storage-move.toml"),
        format!(
            "[[from]]\nstore = {}\npools = {}\nscratch = {}\nfolder = {}\n",
            tq(a_rf.join("store").display()),
            tq(a_rf.join("pools").display()),
            tq(a_rf.join("scratch").display()),
            tq(a_rf.display())
        ),
    )
    .unwrap();
    let cfg = std::fs::read_to_string(w.config()).unwrap();
    std::fs::write(
        w.config(),
        cfg.replace(
            &format!("storage = {}", tq(&ad)),
            &format!("storage = {}", tq(b.display())),
        ),
    )
    .unwrap();
    // A run while a build holds a pool slot: the store moves, the pool waits.
    mmrc::sys::flock(&slot, mmrc::sys::LOCK_EX).unwrap();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(
        std::fs::read_to_string(b_rf.join("store/blobs/ab")).unwrap(),
        "blob",
        "{}",
        shown(&o)
    );
    assert!(b_rf.join(".mmrc-storage").is_file());
    assert!(ck.join("slot-0").is_dir());
    assert!(text(&o.stdout).contains("pools in use"), "{}", shown(&o));
    assert!(state.join("storage-move.toml").exists());
    // The include names the new folder's file now.
    let cc = std::fs::read_to_string(w.cargo_include()).unwrap();
    assert!(
        cc.contains(&b_rf.join("cargo-build-dir.toml").display().to_string()),
        "{cc}"
    );
    assert!(!cc.contains(&a_rf.display().to_string()), "{cc}");
    assert!(b_rf.join("cargo-build-dir.toml").is_file());
    // The build ends: the next run moves the pool and retires the old folder.
    drop(slot);
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(b_rf.join("pools/c1/slot-0/debug").is_dir(), "{}", shown(&o));
    assert!(!state.join("storage-move.toml").exists(), "{}", shown(&o));
    assert!(!a_rf.exists(), "{}", shown(&o));
    // A store at the new place already: kept, the old one left, with the right advice.
    let c = w.t().join("c");
    std::fs::create_dir_all(c.join("mmrc/store/blobs")).unwrap();
    std::fs::write(c.join("mmrc/.mmrc-storage"), "").unwrap();
    std::fs::write(c.join("mmrc/store/blobs/cd"), "theirs").unwrap();
    let o = w.setup(&["--yes", "--storage", &c.display().to_string()], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let out = text(&o.stdout);
    assert!(out.contains("delete that folder yourself"), "{}", shown(&o));
    assert!(!out.contains("mmrc clean"), "{}", shown(&o));
    assert!(b_rf.join("store/blobs/ab").exists());
    assert!(c.join("mmrc/store/blobs/cd").exists());
}

/// A setup that recorded a move but could not name the new folder in the config leaves the
/// storage in force as it is: the next one has nothing to move, and moves it when told where.
#[test]
fn setup_storage_ignores_a_move_that_never_began() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let (a, b) = (w.t().join("a"), w.t().join("b"));
    for d in [&a, &b] {
        std::fs::create_dir_all(d).unwrap();
    }
    let o = w.setup(&["--yes", "--storage", &a.display().to_string()], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let a_rf = a.join("mmrc");
    std::fs::create_dir_all(a_rf.join("store/blobs")).unwrap();
    std::fs::write(a_rf.join("store/blobs/ab"), "blob").unwrap();
    std::fs::write(
        w.t().join("state/storage-move.toml"),
        format!(
            "[[from]]\nstore = {}\npools = {}\nscratch = {}\nfolder = {}\n",
            tq(a_rf.join("store").display()),
            tq(a_rf.join("pools").display()),
            tq(a_rf.join("scratch").display()),
            tq(a_rf.display())
        ),
    )
    .unwrap();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let out = text(&o.stdout);
    assert!(!out.contains("moving storage"), "{}", shown(&o));
    assert!(a_rf.join("store/blobs/ab").exists(), "{}", shown(&o));
    let o = w.setup(&["--yes", "--storage", &b.display().to_string()], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(b.join("mmrc/store/blobs/ab").exists(), "{}", shown(&o));
    assert!(!w.t().join("state/storage-move.toml").exists());
}

/// A dry run of `--storage X --build-dir` plans the build dir on X
/// instead of refusing it; a `build.build-dir` in `$CARGO_HOME/config.toml` itself, which
/// wins over the include, is said as a to-do.
#[test]
fn setup_build_dir_dry_run_and_overrides() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let drive = w.t().join("drive");
    std::fs::create_dir_all(&drive).unwrap();
    let d = drive.display().to_string();
    let o = w.setup(&["--dry-run", "--storage", &d, "--build-dir"], "");
    let out = shown(&o);
    assert!(!out.contains("needs a storage folder"), "{out}");
    assert!(out.contains("cargo-build-dir.toml"), "{out}");
    assert!(!drive.join("mmrc").exists(), "{out}");
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(w.cargo_config(), "[build]\nbuild-dir = \"/elsewhere\"\n").unwrap();
    let o = w.setup(&["--yes", "--storage", &d, "--build-dir"], "");
    let out = shown(&o);
    assert!(
        out.contains("sets build.build-dir = \"/elsewhere\" itself"),
        "{out}"
    );
}

/// The menu bar item's login plist for `w`.
#[cfg(target_os = "macos")]
fn menubar_file(w: &World) -> PathBuf {
    w.home().join("Library/LaunchAgents/dev.mmrc.menubar.plist")
}

/// On macOS setup starts the menu bar item at login, one line of its plan: its plist runs
/// `mmrc menubar` with the daemon's state dir. Turned off, setup leaves it off; turned on, it
/// is back; uninstall removes it.
#[test]
#[cfg(target_os = "macos")]
fn menubar_starts_at_login_by_default() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    let o = w.setup(&["--dry-run"], "");
    let plan = text(&o.stdout);
    let want = format!(
        "this machine: would: start the mmrc menu bar item at login ({})",
        menubar_file(&w).display()
    );
    assert_eq!(
        plan.lines().filter(|l| l.trim() == want).count(),
        1,
        "{}",
        shown(&o)
    );
    assert!(!menubar_file(&w).exists(), "{}", shown(&o));

    let o = w.setup(&["--yes"], "");
    let plist = std::fs::read_to_string(menubar_file(&w)).unwrap_or_default();
    let job = mmrc::service::parse_plist(&plist);
    assert_eq!(job.label, "dev.mmrc.menubar", "{}", shown(&o));
    assert_eq!(job.program[1..], ["menubar"], "{plist}");
    let state = w.t().join("state");
    assert!(
        job.env
            .iter()
            .any(|(k, v)| k == "MMRC_DIR" && Path::new(v) == state),
        "{plist}"
    );
    assert!(
        text(&o.stdout).contains("this machine: menu bar: starts at login"),
        "{}",
        shown(&o)
    );
    let o = w.setup(&["--dry-run"], "");
    assert!(
        !text(&o.stdout).contains("menu bar item at login"),
        "{}",
        shown(&o)
    );

    let o = run(&mut w.mmrc(&["menubar", "--login", "off"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!menubar_file(&w).exists(), "{}", shown(&o));
    let o = w.setup(&["--dry-run"], "");
    let plan = text(&o.stdout);
    assert!(!plan.contains("would: start the mmrc menu bar"), "{plan}");
    assert!(
        plan.contains("menu bar: not started at login (turned off"),
        "{plan}"
    );

    let o = run(&mut w.mmrc(&["menubar", "--login", "on"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(
        std::fs::read_to_string(menubar_file(&w)).unwrap(),
        plist,
        "{}",
        shown(&o)
    );
    assert!(
        text(&o.stdout).contains("dry run: no launchctl"),
        "{}",
        shown(&o)
    );

    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!menubar_file(&w).exists(), "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("menu bar: removed"),
        "{}",
        shown(&o)
    );
    let o = run(&mut w.mmrc(&["uninstall"]), "");
    assert!(
        text(&o.stdout).contains("menu bar: not started at login"),
        "{}",
        shown(&o)
    );
}

/// Past the dry run, against the fake launchctl: `--login on` loads the item's job into the
/// GUI session (the loaded one first booted out), and without a GUI session loads nothing;
/// `--login off` only removes the plist; uninstall boots the job out.
#[test]
#[cfg(target_os = "macos")]
fn menubar_login_loads_into_the_gui_session() {
    let w = World::new(LocalRustc::Missing);
    let fake = common::harness::fake_launchctl(w.t());
    // The fake starts nothing: the menu bar item is not under test here.
    std::fs::write(w.t().join("launchctl.noop"), "").unwrap();
    let real = |args: &[&str]| {
        let mut c = w.mmrc(args);
        c.env_remove("MMRC_TEST_SERVICE_DRY_RUN")
            .env("MMRC_TEST_LAUNCHCTL", &fake);
        run(&mut c, "")
    };
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let o = real(&["menubar", "--login", "on"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let calls = common::harness::launchctl_calls(w.t());
    assert_eq!(
        calls,
        [
            format!("bootout gui/{uid}/dev.mmrc.menubar"),
            format!("bootstrap gui/{uid} {}", menubar_file(&w).display()),
        ],
        "{}",
        shown(&o)
    );

    let o = real(&["menubar", "--login", "off"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!menubar_file(&w).exists());
    assert_eq!(common::harness::launchctl_calls(w.t()).len(), 2);

    std::fs::write(w.t().join("launchctl.no-gui"), "").unwrap();
    let o = real(&["menubar", "--login", "on"]);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(menubar_file(&w).is_file());
    assert!(
        text(&o.stdout).contains("starts at the next login"),
        "{}",
        shown(&o)
    );
    assert_eq!(common::harness::launchctl_calls(w.t()).len(), 2);

    let o = real(&["uninstall", "--yes"]);
    assert!(!menubar_file(&w).exists(), "{}", shown(&o));
    let calls = common::harness::launchctl_calls(w.t());
    for d in ["gui", "user"] {
        let want = format!("bootout {d}/{uid}/dev.mmrc.menubar");
        assert!(calls.contains(&want), "{want}\n{calls:#?}\n{}", shown(&o));
    }
}

/// On Linux setup starts the tray icon at login where a display manager offers a desktop, also
/// with no desktop session now (over ssh): one plan line, then the XDG autostart entry. Turned
/// off, setup leaves it off. With no desktop on offer, setup plans no tray icon.
#[test]
#[cfg(target_os = "linux")]
fn tray_starts_at_login_where_a_desktop_is_offered() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let entry = w.home().join(".config/autostart/mmrc-menubar.desktop");
    let want = format!(
        "this machine: would: start the mmrc tray icon at login ({})",
        entry.display()
    );
    let o = w.setup(&["--dry-run"], "");
    assert!(
        !text(&o.stdout).contains("tray icon at login"),
        "{}",
        shown(&o)
    );

    let sessions = w.t().join("share/wayland-sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("plasma.desktop"), "[Desktop Entry]\n").unwrap();
    let o = w.setup(&["--dry-run"], "");
    let plan = text(&o.stdout);
    assert_eq!(
        plan.lines().filter(|l| l.trim() == want).count(),
        1,
        "{}",
        shown(&o)
    );
    assert!(!entry.exists(), "{}", shown(&o));

    let o = w.setup(&["--yes"], "");
    let desktop = std::fs::read_to_string(&entry).unwrap_or_default();
    let state = w.t().join("state");
    assert!(
        desktop.contains(&format!("Exec=env \"MMRC_DIR={}\"", state.display())),
        "{desktop}\n{}",
        shown(&o)
    );
    assert!(
        text(&o.stdout).contains("this machine: menu bar: starts at login"),
        "{}",
        shown(&o)
    );
    let o = w.setup(&["--dry-run"], "");
    assert!(
        !text(&o.stdout).contains("would: start the mmrc tray"),
        "{}",
        shown(&o)
    );

    let o = run(&mut w.mmrc(&["menubar", "--login", "off"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!entry.exists(), "{}", shown(&o));
    let o = w.setup(&["--dry-run"], "");
    let plan = text(&o.stdout);
    assert!(!plan.contains("would: start the mmrc tray"), "{plan}");
    assert!(
        plan.contains("menu bar: not started at login (turned off"),
        "{plan}"
    );
}

/// `mmrc menubar` takes no arguments but `--login on|off`; on Linux without a tray host it
/// says so, and start at login is an XDG autostart entry.
#[test]
fn menubar_arguments() {
    let w = World::new(LocalRustc::Missing);
    for bad in [&["--login"][..], &["--login", "maybe"], &["now"]] {
        let mut args = vec!["menubar"];
        args.extend_from_slice(bad);
        let o = run(&mut w.mmrc(&args), "");
        assert_eq!(o.status.code(), Some(2), "{bad:?}\n{}", shown(&o));
        assert!(
            text(&o.stderr).contains("mmrc menubar [--login on|off]"),
            "{}",
            shown(&o)
        );
    }
    let o = run(&mut w.mmrc(&["menubar", "--help"]), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("the menu bar item (macOS)"),
        "{}",
        shown(&o)
    );
    if cfg!(windows) {
        // Start at login: the Run value runs `mmrc menubar` with its environment file.
        let o = run(&mut w.mmrc(&["menubar", "--login", "on"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        let value = std::fs::read_to_string(w.run_value()).unwrap_or_default();
        assert!(value.contains("\" menubar --env-file \""), "{value}");
        let env = under(w.t(), "state/menubar/login.env");
        assert!(value.ends_with(&format!("{}\"", env.display())), "{value}");
        let state = w.t().join("state");
        assert!(
            std::fs::read_to_string(&env)
                .unwrap_or_default()
                .contains(&format!("MMRC_DIR={}", state.display())),
            "{}",
            shown(&o)
        );
        let o = run(&mut w.mmrc(&["menubar", "--login", "off"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        assert!(!w.run_value().exists(), "{}", shown(&o));
    }
    if cfg!(target_os = "linux") {
        // No session bus here: no tray host to show the icon.
        let bus = format!("unix:path={}", w.t().join("no-bus").display());
        let o = run(
            w.mmrc(&["menubar"]).env("DBUS_SESSION_BUS_ADDRESS", bus),
            "",
        );
        assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
        assert!(text(&o.stderr).contains("no tray here"), "{}", shown(&o));
        // Start at login: the XDG autostart entry runs `mmrc menubar` with the state dir.
        let entry = w.home().join(".config/autostart/mmrc-menubar.desktop");
        let o = run(&mut w.mmrc(&["menubar", "--login", "on"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        let desktop = std::fs::read_to_string(&entry).unwrap_or_default();
        let state = w.t().join("state");
        assert!(
            desktop.contains(&format!("Exec=env \"MMRC_DIR={}\"", state.display())),
            "{desktop}"
        );
        assert!(desktop.contains("\" menubar\n"), "{desktop}");
        let o = run(&mut w.mmrc(&["menubar", "--login", "off"]), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        assert!(!entry.exists(), "{}", shown(&o));
    }
}

// ---- the first run, for anyone ----

/// `mmrc` installed as `cargo install` does, outside `~/.mmrc/bin`: `<HOME>/.cargo/bin/mmrc`
/// (canonical).
fn cargo_installed(w: &World) -> PathBuf {
    let dir = w.home().join(".cargo/bin");
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join(exe("mmrc"));
    copy(Path::new(BIN), &bin);
    canonical(&bin)
}

/// The plan a default run shows, before its question.
fn plan_of(o: &Output) -> String {
    let out = text(&o.stdout);
    out.split("Go ahead?")
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The plan promises only what the run does (never encryption, which stays off), what it can't
/// do is said once in it, and with everything in place a second run asks nothing: also from the
/// new shell the first one made, where `mmrc` is the link in `~/.mmrc/bin`, and from a shell
/// with other temp dirs and user variables.
#[test]
fn second_run_has_nothing_to_change() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = cargo_installed(&w);
    let o = run(&mut w.mmrc_bin(&bin, &["setup"]), "\n");
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(out.contains("Go ahead? [Y/n]"), "{}", shown(&o));
    let plan = plan_of(&o);
    assert!(!plan.contains("encrypt"), "{plan}");
    assert!(
        !plan.contains("up to date") && !plan.contains("## mmrc"),
        "only what changes: {plan}"
    );
    // The check at the end sees the PATH a new terminal has.
    assert!(!out.contains("not mmrc's shim"), "{}", shown(&o));
    assert!(out.contains("open a new terminal"), "{}", shown(&o));

    let link = w.home().join(".mmrc/bin").join(exe("mmrc"));
    assert!(std::fs::symlink_metadata(&link).is_ok(), "{}", shown(&o));
    let other_tmp = w.t().join("other-tmp");
    std::fs::create_dir_all(&other_tmp).unwrap();
    let service = std::fs::read_to_string(service_file(&w)).unwrap();
    let config = std::fs::read_to_string(w.cargo_config()).unwrap();
    for (from, tmp) in [(&bin, None), (&link, None), (&bin, Some(&other_tmp))] {
        let mut c = w.mmrc_bin(from, &["setup"]);
        if let Some(t) = tmp {
            c.env("TMPDIR", t).env("USER", "x").env("LOGNAME", "x");
        }
        let o = run(&mut c, "");
        let out = text(&o.stdout);
        let context = format!("{} {tmp:?}\n{}", from.display(), shown(&o));
        assert!(out.contains("nothing to change"), "{context}");
        assert!(!out.contains("Go ahead?"), "{context}");
        assert_eq!(o.status.code(), Some(0), "{context}");
        assert_eq!(std::fs::read_to_string(service_file(&w)).unwrap(), service);
        assert_eq!(std::fs::read_to_string(w.cargo_config()).unwrap(), config);
    }
}

/// A setup with nothing to change runs the login shell once, however often it asks what the
/// shell sets: a profile can take seconds. One that changes something runs it again after.
#[test]
#[cfg(unix)]
fn login_shell_runs_once_while_nothing_changes() {
    use mmrc::sys::fs::PermissionsExt;
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = cargo_installed(&w);
    let (shell, count) = (w.t().join("counted/sh"), w.t().join("shells"));
    std::fs::create_dir_all(shell.parent().unwrap()).unwrap();
    let real = w.local.login_shell();
    let text_ = format!(
        "#!/bin/sh\necho x >> '{}'\nexec '{}' \"$@\"\n",
        count.display(),
        real.display()
    );
    std::fs::write(&shell, text_).unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
    let setup = || {
        let _ = std::fs::remove_file(&count);
        let o = run(w.mmrc_bin(&bin, &["setup"]).env("SHELL", &shell), "\n");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        let runs = std::fs::read_to_string(&count).unwrap().lines().count();
        (runs, text(&o.stdout), shown(&o))
    };
    let (runs, out, all) = setup();
    assert!(out.contains("Go ahead? [Y/n]") && runs > 2, "{runs}: {all}");
    let (runs, out, all) = setup();
    assert!(out.contains("nothing to change"), "{all}");
    assert_eq!(runs, 1, "{all}");
}

/// With nothing setup can change and something left to do by hand, there is no question: what
/// is left is said, and the exit code is 1.
#[test]
#[cfg(unix)]
fn nothing_to_change_asks_nothing_even_with_a_to_do() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bin = cargo_installed(&w);
    let tcsh = w.t().join("tcshbin/tcsh");
    std::fs::create_dir_all(tcsh.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &tcsh).unwrap();
    let o = run(
        w.mmrc_bin(&bin, &["setup", "--yes"]).env("SHELL", &tcsh),
        "",
    );
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    let o = run(w.mmrc_bin(&bin, &["setup"]).env("SHELL", &tcsh), "");
    let out = text(&o.stdout);
    assert!(!out.contains("Go ahead?"), "{}", shown(&o));
    assert!(out.contains("to do: plain cargo: "), "{}", shown(&o));
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
}

/// A machine whose default toolchain is a nightly is set up like any other: nothing is refused.
#[test]
#[cfg(unix)]
fn nightly_default_is_not_refused() {
    let w = World::new(LocalRustc::Rustup);
    let r = real();
    w.local.install_rustup(&w.home());
    let toolchains = w.home().join(".rustup/toolchains");
    let nightly = format!("nightly-{}", r.host);
    std::fs::rename(
        toolchains.join(format!("{}-{}", r.release, r.host)),
        toolchains.join(&nightly),
    )
    .unwrap();
    std::fs::write(
        w.home().join(".rustup/fake-default"),
        format!("{nightly}\n"),
    )
    .unwrap();
    std::fs::write(
        w.home().join(".profile"),
        format!("{}\n", path_line(&w.home().join(".cargo/bin"))),
    )
    .unwrap();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("toolchain: rustup nightly (default)"),
        "{}",
        shown(&o)
    );
    assert!(
        !changes(&w.local).iter().any(|c| c.starts_with("rustup ")),
        "{:#?}",
        w.local.calls()
    );
}

/// rustup installed but not on the login PATH (`--no-modify-path`, or its line only in an
/// interactive rc file): setup finds it, in `$CARGO_HOME/bin` too, and puts it there, rather
/// than ask for a Rust that is installed.
#[test]
#[cfg(unix)]
fn rustup_off_the_login_path_is_put_on_it() {
    let r = real();
    for cargo_home in [".cargo", "elsewhere/cargo"] {
        let w = World::new(LocalRustc::Rustup);
        w.local.install_rustup(&w.home());
        let home = w.home().join(cargo_home);
        if !home.exists() {
            std::fs::create_dir_all(home.parent().unwrap()).unwrap();
            std::fs::rename(w.home().join(".cargo"), &home).unwrap();
        }
        std::fs::write(
            w.home().join(".rustup/fake-default"),
            format!("{}-{}\n", r.release, r.host),
        )
        .unwrap();
        std::fs::write(w.home().join(".profile"), "").unwrap();
        let o = run(w.mmrc(&["setup", "--yes"]).env("CARGO_HOME", &home), "");
        assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
        let profile = std::fs::read_to_string(w.home().join(".profile")).unwrap();
        assert!(
            profile.contains(&path_line(&home.join("bin"))),
            "{profile}\n{}",
            shown(&o)
        );
    }
}

/// A fake nushell at `<tmp>/nubin/nu`: `-l -c` is a login shell that reads `config.nu` (its
/// PATH block is taken as run), and prints what setup's script asks for; `-lc` is refused, as
/// nu takes the script for a file name.
#[cfg(unix)]
fn fake_nu(w: &World, config: &Path) -> PathBuf {
    let nu = w.t().join("nubin/nu");
    std::fs::create_dir_all(nu.parent().unwrap()).unwrap();
    write_script(
        &nu,
        &format!(
            r#"#!/bin/sh
[ "$1" = -l ] && [ "$2" = -c ] || {{ echo "nu: no such file" >&2; exit 1; }}
. "$HOME/.profile"
if grep -q 'prepend.*\.mmrc/bin' '{}' 2>/dev/null; then PATH=$HOME/.mmrc/bin:$PATH; fi
case "$3" in *'print "@@PATH"'*) ;; *) exit 1 ;; esac
printf '@@PATH\n%s\n@@RUSTUP_HOME\n%s\n@@HOMEBREW_PREFIX\n%s\n@@end\n' "$PATH" "$RUSTUP_HOME" "$HOMEBREW_PREFIX"
"#,
            config.display()
        ),
    );
    nu
}

/// nushell as the login shell is set up without a to-do: its login PATH is read, the block goes
/// in its `config.nu` in its own syntax, once, and uninstall takes it out.
#[test]
#[cfg(unix)]
fn nushell_gets_the_block_in_its_config() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let dir = if cfg!(target_os = "macos") {
        w.home().join("Library/Application Support/nushell")
    } else {
        w.home().join(".config/nushell")
    };
    std::fs::create_dir_all(&dir).unwrap();
    let config = dir.join("config.nu");
    let mine = "$env.config.show_banner = false";
    std::fs::write(&config, mine).unwrap();
    // The proxies are on PATH already.
    std::fs::write(
        w.home().join(".profile"),
        format!("{}\n", path_line(&w.home().join(".cargo/bin"))),
    )
    .unwrap();
    std::fs::write(
        w.home().join(".rustup/fake-default"),
        format!("{}-{}\n", real().release, real().host),
    )
    .unwrap();
    let nu = fake_nu(&w, &config);
    for i in 0..2 {
        let o = run(w.mmrc(&["setup", "--yes"]).env("SHELL", &nu), "");
        assert_eq!(o.status.code(), Some(0), "run {i}: {}", shown(&o));
        let t = std::fs::read_to_string(&config).unwrap();
        assert!(
            t.starts_with(mine) && t.matches("# >>> mmrc >>>").count() == 1,
            "{t}"
        );
        assert!(!t.contains("export PATH"), "not nu's syntax: {t}");
    }
    let o = run(w.mmrc(&["uninstall", "--yes"]).env("SHELL", &nu), "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), mine);
}

/// A login shell setup writes no profile for (tcsh): the other shells this user has get the
/// block all the same, and the line left to add is in that shell's own syntax.
#[test]
#[cfg(unix)]
fn a_shell_left_by_hand_gets_its_own_syntax() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let bashrc = w.home().join(".bashrc");
    std::fs::write(&bashrc, "alias ll='ls -l'\n").unwrap();
    let tcsh = w.t().join("tcshbin/tcsh");
    std::fs::create_dir_all(tcsh.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &tcsh).unwrap();
    let o = run(w.mmrc(&["setup", "--yes"]).env("SHELL", &tcsh), "");
    let t = std::fs::read_to_string(&bashrc).unwrap();
    assert!(t.contains("# >>> mmrc >>>"), "{t}\n{}", shown(&o));
    assert!(
        text(&o.stdout).contains("setenv PATH \"$HOME/.mmrc/bin:$PATH\""),
        "{}",
        shown(&o)
    );
}

/// A login shell whose profile never ends (one that waits for input, or starts a terminal
/// multiplexer) is given up on, once: setup goes on without it and says so.
#[test]
#[cfg(unix)]
fn a_login_shell_that_hangs_is_given_up_on() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let sh = w.t().join("hangbin/zsh");
    std::fs::create_dir_all(sh.parent().unwrap()).unwrap();
    write_script(
        &sh,
        "#!/bin/sh\necho x >> \"$HOME/shell-starts\"\nexec sleep 600\n",
    );
    let began = Instant::now();
    let o = run(
        w.mmrc(&["setup", "--dry-run"])
            .env("SHELL", &sh)
            // Long enough that a busy machine has started the shell by then.
            .env("MMRC_TEST_LOGIN_SHELL_SECS", "10"),
        "",
    );
    assert!(began.elapsed() < Duration::from_secs(120), "{}", shown(&o));
    assert!(text(&o.stdout).contains("did not end"), "{}", shown(&o));
    let starts = std::fs::read_to_string(w.home().join("shell-starts")).unwrap();
    assert_eq!(starts.lines().count(), 1, "asked again: {starts}");
}

/// A user sudo refuses is asked for a password once, not once per limit.
#[test]
#[cfg(target_os = "macos")]
fn sudo_that_refuses_is_asked_once() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    w.dev_limits();
    w.local.deny_sudo(true);
    let o = w.setup(&["--yes"], "");
    let sudo: Vec<String> = (w.local.calls().into_iter())
        .filter(|c| c.starts_with("sudo "))
        .collect();
    assert_eq!(sudo.len(), 1, "{sudo:#?}\n{}", shown(&o));
    assert!(
        text(&o.stdout).contains("kernel limits: not raised"),
        "{}",
        shown(&o)
    );
}

/// Doctor fails a wrapper that names mmrc but is not there: every build on the machine fails.
#[test]
fn doctor_fails_a_wrapper_that_is_not_there() {
    let w = World::new(LocalRustc::Rustup);
    let gone = w.t().join("gone").join(exe("mmrc"));
    std::fs::create_dir_all(w.cargo_config().parent().unwrap()).unwrap();
    std::fs::write(
        w.cargo_config(),
        format!("[build]\nrustc-wrapper = {}\n", tq(gone.display())),
    )
    .unwrap();
    let out = text(&w.mmrc(&["doctor"]).output().unwrap().stdout);
    let line = (out.lines())
        .find(|l| l.contains("RUSTC_WRAPPER"))
        .unwrap_or_default();
    assert!(
        line.starts_with("FAIL") && line.contains("mmrc setup"),
        "{out}"
    );
}

/// Uninstall shows what it will undo and asks once: "n" changes nothing, Enter undoes it all.
#[test]
fn uninstall_shows_the_plan_and_asks_once() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let o = w.setup(&["--yes"], "");
    assert!(service_file(&w).is_file(), "{}", shown(&o));
    let dirs = [w.home(), w.t().join("state")];
    let snap = snapshot(&dirs);
    let o = run(&mut w.mmrc(&["uninstall"]), "n\n");
    let out = text(&o.stdout);
    assert!(out.contains("mmrc uninstall will:"), "{}", shown(&o));
    assert!(out.contains("remove the mmrc service"), "{}", shown(&o));
    assert_eq!(out.matches("Go ahead? [Y/n]").count(), 1, "{}", shown(&o));
    assert_eq!(o.status.code(), Some(1), "{}", shown(&o));
    assert_unchanged(&snapshot(&dirs), &snap, &shown(&o));

    let o = run(&mut w.mmrc(&["uninstall"]), "\n");
    let out = text(&o.stdout);
    assert_eq!(out.matches("Go ahead? [Y/n]").count(), 1, "{}", shown(&o));
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    assert!(!service_file(&w).exists(), "{}", shown(&o));
    assert!(!w.cargo_config().exists(), "{}", shown(&o));
}

/// What setup made is gone after an uninstall and what it changed is as it was: profiles it
/// created, files that ended without a newline, its empty dirs. What it leaves is named.
#[test]
#[cfg(unix)]
fn uninstall_leaves_a_home_as_it_was() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let zsh = w.t().join("zshbin/zsh");
    std::fs::create_dir_all(zsh.parent().unwrap()).unwrap();
    std::fs::copy(w.local.login_shell(), &zsh).unwrap();
    // The proxies are on PATH already: no line of rustup's to add.
    std::fs::write(
        w.home().join(".profile"),
        format!("{}\n", path_line(&w.home().join(".cargo/bin"))),
    )
    .unwrap();
    std::fs::write(
        w.home().join(".rustup/fake-default"),
        format!("{}-{}\n", real().release, real().host),
    )
    .unwrap();
    let files = [
        (".bashrc", "alias ll='ls -l'"),
        (".claude/CLAUDE.md", "# my rules"),
        (".codex/AGENTS.md", "# mine\n\n"),
        (".gemini/GEMINI.md", "# mine\n"),
    ];
    for (f, t) in files {
        let p = w.home().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }
    let bin = cargo_installed(&w);
    let o = run(w.mmrc_bin(&bin, &["setup", "--yes"]).env("SHELL", &zsh), "");
    for f in [".zprofile", ".zshenv", ".mmrc/bin"] {
        assert!(w.home().join(f).exists(), "{f}: {}", shown(&o));
    }
    let o = run(
        w.mmrc_bin(&bin, &["uninstall", "--yes"]).env("SHELL", &zsh),
        "",
    );
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    for f in [".zprofile", ".zshenv", ".mmrc"] {
        assert!(!w.home().join(f).exists(), "{f} left: {}", shown(&o));
    }
    for (f, t) in files {
        let now = std::fs::read_to_string(w.home().join(f)).unwrap();
        assert_eq!(now, t, "{f}: {}", shown(&o));
    }
    let out = text(&o.stdout);
    assert!(
        out.contains(&w.config().display().to_string()),
        "{}",
        shown(&o)
    );
    assert!(out.contains("backup"), "{}", shown(&o));
}

/// The Homebrew and rustup steps setup ran are not undone (other work may need them now):
/// uninstall lists each with the command that does, once.
#[test]
#[cfg(unix)]
fn uninstall_lists_the_toolchain_steps_it_leaves() {
    let w = World::new(LocalRustc::Homebrew);
    let r = real();
    let o = w.setup(&["--yes"], "");
    assert_eq!(o.status.code(), Some(0), "{}", shown(&o));
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    let out = text(&o.stdout);
    for undo in [
        "`brew install rust`".to_string(),
        "`brew unlink rustup`".to_string(),
        "`brew uninstall rustup`".to_string(),
        format!("`rustup toolchain uninstall {}`", r.release),
    ] {
        assert!(out.contains(&undo), "{undo}\n{}", shown(&o));
    }
    let o = run(&mut w.mmrc(&["uninstall", "--yes"]), "");
    assert!(
        !text(&o.stdout).contains("brew install rust"),
        "{}",
        shown(&o)
    );
}

/// The plan that uninstalls Homebrew's rust says how to keep it.
#[test]
#[cfg(unix)]
fn plan_names_keep_homebrew() {
    let w = World::new(LocalRustc::Homebrew);
    w.local.install_rustup(&w.home());
    let o = run(&mut w.mmrc(&["setup"]), "n\n");
    let plan = plan_of(&o);
    assert!(plan.contains("uninstall Homebrew's rust"), "{plan}");
    assert!(plan.contains("--keep-homebrew"), "{plan}");
}

/// The pointer lines in an agent's file that the user has edited are theirs: `--yes` leaves
/// them, and says so.
#[test]
fn an_edited_agent_pointer_is_left() {
    let w = World::new(LocalRustc::Rustup);
    w.local.install_rustup(&w.home());
    let md = under(&w.home(), ".claude/CLAUDE.md");
    std::fs::create_dir_all(md.parent().unwrap()).unwrap();
    let mine = "## mmrc\nRun `mmrc agents` first.\nAnd ask me before a release build.\n";
    std::fs::write(&md, mine).unwrap();
    let o = w.setup(&["--yes"], "");
    assert_eq!(std::fs::read_to_string(&md).unwrap(), mine, "{}", shown(&o));
    assert!(
        text(&o.stdout).contains("in your own words"),
        "{}",
        shown(&o)
    );
}
