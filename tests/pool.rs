use crate::common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn fixture(root: &Path, build_sleep: bool) -> PathBuf {
    let d = root.join("proj");
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(
        d.join("Cargo.toml"),
        "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\n",
    )
    .unwrap();
    std::fs::write(d.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    if build_sleep {
        std::fs::write(
            d.join("build.rs"),
            r#"fn main() {
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let start = now();
    std::thread::sleep(std::time::Duration::from_secs(4));
    if let Some(d) = std::env::var_os("FX_PROBE") {
        let p = std::path::Path::new(&d).join(std::process::id().to_string());
        std::fs::write(p, format!("{start} {}", now())).unwrap();
    }
}
"#,
        )
        .unwrap();
    }
    d
}

fn rf(dir: &Path, home: &Path, args: &[&str]) -> Command {
    let mut c = isolated(home);
    c.arg("cargo")
        .args(args)
        .current_dir(dir)
        .env("RUSTC_WRAPPER", "")
        // Never the user's config either.
        .env("MMRC_CONFIG", home.with_file_name("no-config.toml"));
    c
}

/// `mmrc` with state dir `home`, through the harness scrub: no `MMRC_*`, `CARGO*` or
/// `XDG_*_HOME` from the outer environment. Above all no `MMRC_CARGO_HOME_REAL`, which a
/// pooled outer `cargo test` hands every test process and which `mmrc cargo` would put
/// back as `CARGO_HOME` (`pool::restore_real_cargo_home`), building in the developer's real
/// `~/.cargo`. `HOME` and `CARGO_HOME` are temp dirs beside `home`, and
/// `MMRC_TEST_ROOTS` is set, so a `test-hooks` mmrc refuses to run against real
/// state. `CARGO` stays the cargo that built this test.
fn isolated(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mmrc"));
    common::harness::scrub(&mut c);
    let user_home = home.with_file_name("user-home");
    std::fs::create_dir_all(&user_home).unwrap();
    c.env("MMRC_DIR", home)
        .env("HOME", &user_home)
        // Never the real ~/.cargo: pooled runs may `cargo fetch`.
        .env("CARGO_HOME", home.with_file_name("cargo-home"))
        .env("CARGO", env!("CARGO"));
    c
}

fn slots(home: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    let Ok(rd) = std::fs::read_dir(home.join("pools")) else {
        return v;
    };
    // Beside the pools lie mmrc's own lock files.
    for ck in rd.flatten().filter(|e| e.path().is_dir()) {
        for s in std::fs::read_dir(ck.path()).unwrap().flatten() {
            let n = s.file_name().to_string_lossy().into_owned();
            if n.starts_with("slot-") && !n.contains('.') && s.path().join("debug").exists() {
                v.push(s.path());
            }
        }
    }
    v.sort();
    v
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn leases_distinct_slots_concurrently() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), true);
    let probe = t.path().join("probe");
    std::fs::create_dir_all(&probe).unwrap();
    let a = rf(&d, &home, &["build"])
        .env("FX_PROBE", &probe)
        .spawn()
        .unwrap();
    let b = rf(&d, &home, &["build"])
        .env("FX_PROBE", &probe)
        .spawn()
        .unwrap();
    assert!(a.wait_with_output().unwrap().status.success());
    assert!(b.wait_with_output().unwrap().status.success());
    assert_eq!(slots(&home).len(), 2, "{:?}", slots(&home));
    let iv: Vec<(u128, u128)> = std::fs::read_dir(&probe)
        .unwrap()
        .map(|e| {
            let s = std::fs::read_to_string(e.unwrap().path()).unwrap();
            let mut it = s.split(' ').map(|x| x.parse::<u128>().unwrap());
            (it.next().unwrap(), it.next().unwrap())
        })
        .collect();
    assert_eq!(iv.len(), 2);
    let max_start = iv.iter().map(|x| x.0).max().unwrap();
    let min_end = iv.iter().map(|x| x.1).min().unwrap();
    assert!(max_start < min_end, "runs did not overlap: {iv:?}");
}

#[test]
fn reuses_warm_slot() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    let o1 = rf(&d, &home, &["build"]).output().unwrap();
    assert!(o1.status.success(), "{}", text(&o1));
    assert!(text(&o1).contains("Compiling"));
    let o2 = rf(&d, &home, &["build"]).output().unwrap();
    assert!(o2.status.success());
    assert!(!text(&o2).contains("Compiling"), "{}", text(&o2));
    assert_eq!(slots(&home).len(), 1);
}

#[test]
fn respects_explicit_target_dir() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    let tgt = t.path().join("mytarget");
    let o = rf(&d, &home, &["build", "--target-dir", tgt.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(tgt.join("debug").exists());
    let tgt2 = t.path().join("envtarget");
    let o = rf(&d, &home, &["build"])
        .env("CARGO_TARGET_DIR", &tgt2)
        .output()
        .unwrap();
    assert!(o.status.success());
    assert!(tgt2.join("debug").exists());
    assert!(slots(&home).is_empty());
    assert!(!home.join("pools").exists());
}

#[test]
fn exit_code_propagates() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    let o = rf(&d, &home, &["build", "--features", "nope"])
        .output()
        .unwrap();
    assert!(!o.status.success());
}

#[test]
fn pool_status_lists_slots() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    assert!(rf(&d, &home, &["build"]).output().unwrap().status.success());
    let o = rf(&d, &home, &["--pool-status"]).output().unwrap();
    let s = text(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("slot-0") && s.contains("free"), "{s}");
}

fn lock_free(home: &Path) -> bool {
    let lock = std::fs::read_dir(home.join("pools"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("slot-0.lock"))
        .find(|p| p.exists())
        .expect("lock file");
    let f = std::fs::File::open(lock).unwrap();
    mmrc::sys::flock_rc(&f, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB) == 0
}

/// The fake cargo of the signal tests. Its build creates `started` beside it, appends `int` or
/// `term` to `sigs` there for each SIGINT or SIGTERM (on Windows Ctrl-C or Ctrl-Break) it gets,
/// counted per delivery, and dies of TERM (exits 143 on Windows; 3 after 60 s, so a failing
/// test leaves nothing running). Its offline-resolve check passes and its target-dir query fails
/// (pool used).
const SIGNAL_CARGO: &str = r#"
use std::io::Write;
use std::process::exit;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
static INT: AtomicUsize = AtomicUsize::new(0);
static TERM: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn raise(sig: i32) -> i32;
}

#[cfg(unix)]
fn listen() {
    extern "C" fn on_int(_: i32) {
        INT.fetch_add(1, SeqCst);
    }
    extern "C" fn on_term(_: i32) {
        TERM.fetch_add(1, SeqCst);
    }
    unsafe {
        signal(2, on_int as extern "C" fn(i32) as usize);
        signal(15, on_term as extern "C" fn(i32) as usize);
    }
}

#[cfg(windows)]
fn listen() {
    type Handler = unsafe extern "system" fn(u32) -> i32;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }
    unsafe extern "system" fn on(event: u32) -> i32 {
        let count = if event == 0 { &INT } else { &TERM };
        count.fetch_add(1, SeqCst);
        1
    }
    unsafe { SetConsoleCtrlHandler(Some(on), 1) };
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("locate-project") => {
            let here = std::env::current_dir().unwrap();
            println!("{}", here.join("Cargo.toml").display());
            return;
        }
        Some("-V") => exit(1),
        Some("metadata") => exit(args.iter().any(|a| a == "--no-deps").into()),
        _ => {}
    }
    listen();
    let me = std::env::current_exe().unwrap();
    std::fs::write(me.with_file_name("started"), "").unwrap();
    let mut ints = 0;
    for _ in 0..6000 {
        let term = TERM.load(SeqCst) > 0;
        let note = |what: &str| {
            let to = me.with_file_name("sigs");
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(to).unwrap();
            f.write_all(what.as_bytes()).unwrap();
        };
        while ints < INT.load(SeqCst) {
            note("int\n");
            ints += 1;
        }
        if term {
            note("term\n");
            #[cfg(unix)]
            unsafe {
                signal(15, 0);
                raise(15);
            }
            exit(143);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    exit(3);
}
"#;

/// A checkout and a [`SIGNAL_CARGO`] (as `CARGO`) for the signal tests.
struct SignalFake {
    t: tempfile::TempDir,
    home: PathBuf,
    dir: PathBuf,
    cargo: PathBuf,
}

impl SignalFake {
    fn new() -> SignalFake {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let dir = fixture(t.path(), false);
        let cargo = t.path().join(mmrc::sys::fs::exe_name("fakecargo"));
        // A copy: the program's path is where it writes.
        std::fs::copy(common::program::compiled(SIGNAL_CARGO), &cargo).unwrap();
        SignalFake {
            t,
            home,
            dir,
            cargo,
        }
    }

    /// Start `mmrc cargo build`, set up by `how`, and wait until its cargo listens.
    fn spawn(&self, how: impl FnOnce(&mut Command)) -> std::process::Child {
        let mut cmd = rf(&self.dir, &self.home, &["build"]);
        cmd.env("CARGO", &self.cargo);
        how(&mut cmd);
        let child = cmd.spawn().unwrap();
        wait_for(&self.t.path().join("started"));
        child
    }

    fn sigs(&self) -> Vec<String> {
        std::fs::read_to_string(self.t.path().join("sigs"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Wait until the fake cargo has recorded `n` signals.
    fn wait_sigs(&self, n: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while self.sigs().len() < n {
            assert!(std::time::Instant::now() < deadline, "{:?}", self.sigs());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

/// Run `cmd` in a new session. With a pty slave, that terminal becomes its controlling tty,
/// with the wrapper's process group in the foreground (as in a shell). Without, it has no
/// controlling terminal, however the tests themselves were started. Its signals start at their
/// defaults, as in a shell's foreground job, whatever the tests inherited (a background job's
/// ignored SIGINT and SIGQUIT, `nohup`'s SIGHUP).
#[cfg(unix)]
fn in_session(cmd: &mut Command, tty: Option<&std::os::fd::OwnedFd>) {
    use std::os::unix::process::CommandExt;
    let ctty = tty.is_some();
    match tty {
        Some(slave) => cmd.stdin(slave.try_clone().unwrap()),
        None => cmd.stdin(std::process::Stdio::null()),
    };
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
                libc::signal(sig, libc::SIG_DFL);
            }
            if libc::setsid() < 0 || (ctty && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0) {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Wait (up to 20 s) for a marker file a child process creates.
fn wait_for(p: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !p.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "{} never appeared",
            p.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A pseudo-terminal: its master, and its slave.
#[cfg(unix)]
fn pty() -> (std::fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: valid out pointers; null name, termios and winsize ask for the defaults.
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: both fds were just opened and are owned here alone.
    unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::os::fd::OwnedFd::from_raw_fd(slave),
        )
    }
}

/// A terminal Ctrl-C reaches the whole foreground process group, cargo included, from the
/// kernel: the wrapper, in that group, doesn't forward it, so cargo sees it exactly
/// once, and the wrapper keeps the lease until cargo exits. SIGTERM is still forwarded.
#[cfg(unix)]
#[test]
fn sigint_to_wrapper_keeps_lease_until_cargo_exits() {
    use std::io::Write;
    let f = SignalFake::new();
    let (mut master, slave) = pty();
    // Read whatever the terminal outputs (the echoed `^C`): a session leader's exit waits for
    // its terminal's output to drain. The read ends when the last slave fd closes.
    let mut reader = master.try_clone().unwrap();
    std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
    let child = f.spawn(|c| in_session(c, Some(&slave)));
    drop(slave);
    assert!(!lock_free(&f.home));
    master.write_all(b"\x03").unwrap();
    f.wait_sigs(1);
    assert!(
        !lock_free(&f.home),
        "lease released while cargo still running"
    );
    // SAFETY: signalling our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let o = child.wait_with_output().unwrap();
    assert_eq!(died_of(&o), Some(libc::SIGTERM), "{}", text(&o));
    assert_eq!(f.sigs(), ["int", "term"]);
    assert!(lock_free(&f.home));
    drop(master);
}

/// Ctrl-C reaches every program on the console, cargo included: cargo sees it once, and the
/// wrapper keeps the lease until cargo exits. So does Ctrl-Break, which ends this cargo; the
/// wrapper exits with its code.
#[cfg(windows)]
#[test]
fn sigint_to_wrapper_keeps_lease_until_cargo_exits() {
    use common::console::{Key, own, press};
    let f = SignalFake::new();
    let child = f.spawn(own);
    assert!(!lock_free(&f.home));
    press(child.id(), Key::CtrlC);
    f.wait_sigs(1);
    assert!(
        !lock_free(&f.home),
        "lease released while cargo still running"
    );
    press(child.id(), Key::CtrlBreak);
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(143), "{}", text(&o));
    assert_eq!(f.sigs(), ["int", "term"]);
    assert!(lock_free(&f.home));
}

/// SIGUSR2 is no internal signal any more; one sent from outside changes nothing. With no
/// controlling terminal, INT and TERM sent to the wrapper alone are forwarded: cargo sees each
/// exactly once.
// Unix only: POSIX signals sent to one process.
#[cfg(unix)]
#[test]
fn external_sigusr2_does_not_stop_forwarding() {
    let f = SignalFake::new();
    let child = f.spawn(|c| in_session(c, None));
    let pid = child.id() as i32;
    // SAFETY: signalling our own child.
    unsafe {
        libc::kill(pid, libc::SIGUSR2);
        libc::kill(pid, libc::SIGINT);
    }
    f.wait_sigs(1);
    // SAFETY: as above.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let o = child.wait_with_output().unwrap();
    assert_eq!(died_of(&o), Some(libc::SIGTERM), "{}", text(&o));
    assert_eq!(f.sigs(), ["int", "term"]);
    assert!(lock_free(&f.home));
}

/// The signal a program died of, if it did.
#[cfg(unix)]
fn died_of(o: &Output) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    o.status.signal()
}

#[test]
fn flags_manifest_path_config_and_status_position() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    // --manifest-path from another cwd resolves the same checkout
    let other = t.path().join("elsewhere");
    std::fs::create_dir_all(&other).unwrap();
    let m = d.join("Cargo.toml");
    let o = rf(
        &other,
        &home,
        &["build", "--manifest-path", m.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(slots(&home).len(), 1);
    let o = rf(&d, &home, &["build"]).output().unwrap();
    assert!(!text(&o).contains("Compiling"), "{}", text(&o));
    // --pool-status in any position
    let o = rf(&d, &home, &["-q", "--pool-status"]).output().unwrap();
    assert!(text(&o).contains("slot-0"), "{}", text(&o));
    // --config build.target-dir is explicit
    let tgt = t.path().join("cfgtarget");
    let cfg = format!("build.target-dir='{}'", tgt.display());
    let o = rf(&d, &home, &["build", "--config", &cfg])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(tgt.join("debug").exists());
}

/// Pool bases (one per checkout) under `home`.
fn bases(home: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(home.join("pools"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Pools of deleted checkouts are reclaimed by `mmrc clean` (and reported by
/// `--pool-status`), except slots someone holds a lease on.
#[test]
fn clean_reclaims_pools_of_deleted_checkouts() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let mut made = Vec::new();
    for name in ["gone", "leased", "alive"] {
        let root = t.path().join(name);
        let d = fixture(&root, false);
        let before = bases(&home);
        let o = rf(&d, &home, &["build"]).output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        let base = bases(&home)
            .into_iter()
            .find(|b| !before.contains(b))
            .unwrap();
        assert!(base.join("slot-0/debug").is_dir());
        made.push((root, d, base));
    }
    let [
        (gone_root, _, gone),
        (leased_root, _, leased),
        (_, alive_dir, alive),
    ] = made.try_into().unwrap();
    std::fs::remove_dir_all(&gone_root).unwrap();
    std::fs::remove_dir_all(&leased_root).unwrap();
    // A cargo still running in the deleted checkout holds its slot.
    let lock = std::fs::File::open(leased.join("slot-0.lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB).unwrap();

    let o = rf(&alive_dir, &home, &["--pool-status"]).output().unwrap();
    let s = text(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("2 pools of deleted checkouts"), "{s}");

    // An empty config: `clean` empties every `[[store]]` root, never the developer's.
    let config = t.path().join("clean-config.toml");
    std::fs::write(&config, "").unwrap();
    let clean = || {
        let o = isolated(&home)
            .arg("clean")
            .env("MMRC_CONFIG", &config)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o));
        text(&o)
    };
    let s = clean();
    assert!(!gone.exists(), "pool of a deleted checkout reclaimed:\n{s}");
    assert!(
        leased.join("slot-0/debug").is_dir(),
        "leased slot kept:\n{s}"
    );
    assert!(
        alive.join("slot-0/debug").is_dir(),
        "live checkout's pool kept"
    );
    assert!(s.contains("pool"), "{s}");
    // Unlocked, not just closed: a child another test thread forks now holds it open too.
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_UN).unwrap();
    drop(lock);
    clean();
    assert!(!leased.exists(), "reclaimed once the lease is gone");
    assert!(alive.join("slot-0/debug").is_dir());
}

/// A pooled outer `cargo test` hands every test process
/// `MMRC_CARGO_HOME_REAL` (the developer's real `CARGO_HOME`), which `mmrc cargo` puts
/// back as `CARGO_HOME`. [`rf`] must not pass it on: every cargo a test's `mmrc cargo`
/// runs, the pre-check included, sees only the test's own cargo home. Outside a pool this
/// test reruns itself with a temp stand-in for the outer real home, and checks that it stays
/// empty.
#[test]
fn rf_never_reaches_an_outer_pools_cargo_home() {
    let me = common::test_path(module_path!(), "rf_never_reaches_an_outer_pools_cargo_home");
    let Some(outer) = std::env::var_os("MMRC_CARGO_HOME_REAL") else {
        let t = tempfile::tempdir().unwrap();
        let outer = t.path().join("outer-real-cargo-home");
        std::fs::create_dir_all(&outer).unwrap();
        let o = Command::new(std::env::current_exe().unwrap())
            .args([&me, "--exact", "--nocapture"])
            .env("MMRC_CARGO_HOME_REAL", &outer)
            .output()
            .unwrap();
        let s = text(&o);
        assert!(o.status.success() && s.contains("1 passed"), "{s}");
        let left: Vec<_> = std::fs::read_dir(&outer).unwrap().flatten().collect();
        assert!(
            left.is_empty(),
            "the outer cargo home was written: {left:?}"
        );
        return;
    };
    let outer = outer.to_string_lossy().into_owned();
    let f = Fake::new();
    let mut c = rf(&f.ws, &f.home, &["build"]);
    f.fake_env(&mut c);
    let o = c.output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let homes = f.homes();
    assert_eq!(homes.len(), 1, "{homes:?}");
    let seen = [&homes[0].0, &homes[0].1, &homes[0].2]
        .into_iter()
        .cloned()
        .chain(f.meta_homes());
    for h in seen {
        assert!(
            !h.starts_with(&outer),
            "cargo ran against the outer pool's cargo home {outer}: {homes:?} {:?}",
            f.meta_homes()
        );
    }
    let mine = f.real_home().display().to_string();
    assert!(
        homes[0].0 == mine || homes[0].1 == mine,
        "the build used this test's cargo home {mine}: {homes:?}"
    );
}

// ---- Fetch pre-check ----

/// A one-member workspace with a `Cargo.lock` (contents are opaque to the fake cargo).
fn workspace(root: &Path) -> PathBuf {
    let d = root.join("ws");
    write(
        &d.join("Cargo.toml"),
        "[workspace]\nmembers = [\"m\"]\nresolver = \"2\"\n",
    );
    write(
        &d.join("m/Cargo.toml"),
        "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&d.join("m/src/lib.rs"), "pub fn f() {}\n");
    write(&d.join("Cargo.lock"), "version = 4\n# v1\n");
    d
}

fn write(p: &Path, body: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, body).unwrap();
}

/// A fake `cargo`, found on `PATH`, that appends `<argv> offline=<CARGO_NET_OFFLINE or unset>`
/// to `$FAKE_LOG`. A leading `+toolchain` is skipped when choosing what to do:
/// - `metadata --no-deps` (the pool's target-dir query) runs the real cargo;
/// - any other `metadata` (the offline-resolve check) exits 0 once a fetch has succeeded, else
///   101 with `--all-features` if `$FAKE_OPTIONAL_MISSING` is set (an optional dependency behind
///   a feature was never downloaded, which only an all-features resolve notices), else
///   `$FAKE_RESOLVE_EXIT` (default 0), logging its `CARGO_HOME` to `$FAKE_LOG.meta`;
/// - `fetch` fails on an empty `CARGO_TARGET_DIR` (like the real cargo), sleeps
///   `$FAKE_FETCH_SLEEP` s, prints to stdout and exits `$FAKE_FETCH_EXIT` (default 0), leaving
///   its mark in `registry/cache` (which an overlay links, as it does real downloads);
/// - `-V` prints `cargo 1.<$FAKE_CARGO_MINOR, default 100>.1 (fake)`;
/// - anything else (a build) appends its target dir (`--config build.target-dir=`, else
///   `CARGO_TARGET_DIR`, else `unset`) to `$FAKE_LOG.target`,
///   `<CARGO_HOME> <MMRC_CARGO_HOME_REAL> <what CARGO_HOME links to>` (each `unset` if not)
///   to `$FAKE_LOG.home`, and exits `$FAKE_OFFLINE_EXIT` with `--offline` in argv, else
///   `$FAKE_EXIT`.
fn fake_cargo(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    #[cfg(windows)]
    common::program::place(FAKE_CARGO, &bin.join("cargo.exe"));
    #[cfg(unix)]
    let fake = bin.join("cargo");
    #[cfg(unix)]
    write(
        &fake,
        "#!/bin/sh\n\
         skip=\n\
         target=\n\
         for a in \"$@\"; do shift\n\
           if [ -n \"$skip\" ]; then skip=\n\
             case \"$a\" in build.build-dir=*) echo \"$a\" >> \"$FAKE_LOG.build_dir\"; continue;;\n\
             build.target-dir=*slot-*) target=\"${a#*=?}\"; target=\"${target%?}\"; continue;; esac\n\
             set -- \"$@\" --config\n\
           fi\n\
           if [ \"$a\" = --config ]; then skip=1; continue; fi\n\
           set -- \"$@\" \"$a\"\n\
         done\n\
         echo \"$* offline=${CARGO_NET_OFFLINE-unset}\" >> \"$FAKE_LOG\"\n\
         case \"$1\" in +*) shift;; esac\n\
         fetched=\"$CARGO_HOME/registry/cache/fake-fetched\"\n\
         case \"$1\" in\n\
         locate-project) echo \"$PWD/Cargo.toml\"; exit 0;;\n\
         -V) echo \"cargo 1.${FAKE_CARGO_MINOR:-100}.1 (fake)\"; exit 0;;\n\
         metadata) case \" $* \" in *\" --no-deps \"*) exec \"$REAL_CARGO\" \"$@\";; esac\n\
           echo \"${CARGO_HOME-unset}\" >> \"$FAKE_LOG.meta\"\n\
           [ -e \"$fetched\" ] && exit 0\n\
           case \" $* \" in *\" --all-features \"*) [ -n \"$FAKE_OPTIONAL_MISSING\" ] && exit 101;; esac\n\
           exit \"${FAKE_RESOLVE_EXIT:-0}\";;\n\
         fetch) if [ \"${CARGO_TARGET_DIR+x}\" = x ] && [ -z \"$CARGO_TARGET_DIR\" ]; then exit 101; fi\n\
           sleep \"${FAKE_FETCH_SLEEP:-0}\"; echo fake-fetch-stdout\n\
           [ \"${FAKE_FETCH_EXIT:-0}\" = 0 ] || exit \"$FAKE_FETCH_EXIT\"\n\
           mkdir -p \"$CARGO_HOME/registry/cache\"; touch \"$fetched\"; exit 0;;\n\
         esac\n\
         echo \"${CARGO_TARGET_DIR-${target:-unset}}\" >> \"$FAKE_LOG.target\"\n\
         echo \"${CARGO_HOME-unset} ${MMRC_CARGO_HOME_REAL-unset} $(readlink \"$CARGO_HOME\" || echo unset)\" >> \"$FAKE_LOG.home\"\n\
         for a in \"$@\"; do [ \"$a\" = --offline ] && exit \"${FAKE_OFFLINE_EXIT:-0}\"; done\n\
         exit \"${FAKE_EXIT:-0}\"\n",
    );
    #[cfg(unix)]
    mmrc::sys::fs::set_mode(&fake, 0o755).unwrap();
    bin
}

/// [`fake_cargo`] as a program, for Windows.
#[cfg(windows)]
const FAKE_CARGO: &str = r#"
use std::io::Write;
use std::path::PathBuf;
use std::process::exit;
fn var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}
fn or_unset(k: &str) -> String {
    var(k).unwrap_or_else(|| "unset".into())
}
fn code(k: &str) -> i32 {
    var(k).and_then(|v| v.parse().ok()).unwrap_or(0)
}
fn log(suffix: &str, line: &str) {
    let path = format!("{}{suffix}", var("FAKE_LOG").unwrap());
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    f.write_all(format!("{line}\n").as_bytes()).unwrap();
}
fn main() {
    let mut args: Vec<String> = Vec::new();
    let mut target = None;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--config" {
            match it.next() {
                Some(v) if v.starts_with("build.build-dir=") => log(".build_dir", &v),
                Some(v) if v.starts_with("build.target-dir=") && v.contains("slot-") => {
                    let v = &v["build.target-dir=".len()..];
                    target = Some(v[1..v.len() - 1].to_string());
                }
                Some(v) => args.extend(["--config".to_string(), v]),
                None => {}
            }
            continue;
        }
        args.push(a);
    }
    log("", &format!("{} offline={}", args.join(" "), or_unset("CARGO_NET_OFFLINE")));
    if args.first().is_some_and(|a| a.starts_with('+')) {
        args.remove(0);
    }
    let has = |w: &str| args.iter().any(|a| a == w);
    let home = var("CARGO_HOME").unwrap_or_default();
    let fetched = PathBuf::from(&home).join("registry/cache/fake-fetched");
    match args.first().map_or("", String::as_str) {
        "locate-project" => {
            println!("{}", std::env::current_dir().unwrap().join("Cargo.toml").display());
            exit(0)
        }
        "-V" => {
            let minor = var("FAKE_CARGO_MINOR").unwrap_or_else(|| "100".into());
            println!("cargo 1.{minor}.1 (fake)");
            exit(0)
        }
        "metadata" => {
            if has("--no-deps") {
                let st = std::process::Command::new(var("REAL_CARGO").unwrap())
                    .args(&args)
                    .status()
                    .unwrap();
                exit(st.code().unwrap_or(1));
            }
            log(".meta", &or_unset("CARGO_HOME"));
            if fetched.exists() {
                exit(0);
            }
            if has("--all-features") && var("FAKE_OPTIONAL_MISSING").is_some_and(|v| !v.is_empty()) {
                exit(101);
            }
            exit(code("FAKE_RESOLVE_EXIT"))
        }
        "fetch" => {
            if var("CARGO_TARGET_DIR").is_some_and(|v| v.is_empty()) {
                exit(101);
            }
            let secs: f64 = var("FAKE_FETCH_SLEEP").and_then(|v| v.parse().ok()).unwrap_or(0.0);
            std::thread::sleep(std::time::Duration::from_secs_f64(secs));
            println!("fake-fetch-stdout");
            let c = code("FAKE_FETCH_EXIT");
            if c != 0 {
                exit(c);
            }
            std::fs::create_dir_all(fetched.parent().unwrap()).unwrap();
            std::fs::write(&fetched, "").unwrap();
            exit(0)
        }
        _ => {}
    }
    log(".target", &var("CARGO_TARGET_DIR").or(target).unwrap_or_else(|| "unset".into()));
    let link = std::fs::read_link(&home).map_or("unset".into(), |p| p.display().to_string());
    log(".home", &format!("{} {} {link}", or_unset("CARGO_HOME"), or_unset("MMRC_CARGO_HOME_REAL")));
    if has("--offline") {
        exit(code("FAKE_OFFLINE_EXIT"));
    }
    exit(code("FAKE_EXIT"))
}
"#;

struct Fake {
    _t: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Fake {
    fn new() -> Fake {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let ws = workspace(t.path());
        let bin = fake_cargo(t.path());
        let log = t.path().join("log");
        Fake {
            home,
            ws,
            bin,
            log,
            _t: t,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = rf(&self.ws, &self.home, args);
        self.fake_env(&mut c);
        c
    }

    /// Point `c` (an [`rf`]) at this fake cargo and its log, with none of its knobs set.
    fn fake_env(&self, c: &mut Command) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![self.bin.clone()];
        dirs.extend(std::env::split_paths(&path));
        c.env_remove("CARGO")
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("REAL_CARGO", env!("CARGO"))
            .env("FAKE_LOG", &self.log);
        for k in [
            "FAKE_RESOLVE_EXIT",
            "FAKE_OPTIONAL_MISSING",
            "FAKE_FETCH_EXIT",
            "FAKE_FETCH_SLEEP",
            "FAKE_OFFLINE_EXIT",
            "FAKE_EXIT",
            "FAKE_CARGO_MINOR",
        ] {
            c.env_remove(k);
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let o = self.cmd(args).output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
        o
    }

    /// Logged invocations, leaving out `locate-project`, the `metadata --no-deps` target-dir
    /// query and the `-V` version query.
    fn lines(&self) -> Vec<String> {
        let version = |l: &str| {
            l.split(" offline=")
                .next()
                .is_some_and(|a| a == "-V" || a.ends_with(" -V"))
        };
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| {
                !l.starts_with("locate-project") && !l.contains(" --no-deps ") && !version(l)
            })
            .map(str::to_owned)
            .collect()
    }

    /// Each build's (`CARGO_HOME`, `MMRC_CARGO_HOME_REAL`, what `CARGO_HOME` linked to),
    /// `unset` for each it lacked.
    fn homes(&self) -> Vec<(String, String, String)> {
        std::fs::read_to_string(self.log.with_extension("home"))
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let v: Vec<&str> = l.split(' ').collect();
                (v[0].to_owned(), v[1].to_owned(), v[2].to_owned())
            })
            .collect()
    }

    /// Each offline pre-check's `CARGO_HOME`.
    fn meta_homes(&self) -> Vec<String> {
        std::fs::read_to_string(self.log.with_extension("meta"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The slot links (`slot-<i>.cargo-home`) of this pool.
    fn links(&self) -> Vec<PathBuf> {
        let mut v = vec![];
        for ck in std::fs::read_dir(self.home.join("pools"))
            .into_iter()
            .flatten()
            .flatten()
        {
            for e in std::fs::read_dir(ck.path()).unwrap().flatten() {
                if e.file_name().to_string_lossy().ends_with(".cargo-home") {
                    v.push(e.path());
                }
            }
        }
        v
    }

    /// The real `CARGO_HOME` of these runs ([`rf`]).
    fn real_home(&self) -> PathBuf {
        self.home.with_file_name("cargo-home")
    }

    /// Logged invocations whose argv starts with `sub`.
    fn calls(&self, sub: &str) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|l| l.split(' ').next() == Some(sub))
            .collect()
    }

    /// The target dir each build was given (`unset` if none).
    fn targets(&self) -> Vec<String> {
        std::fs::read_to_string(self.log.with_extension("target"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn manifest(&self) -> String {
        let ws = self.ws.canonicalize().unwrap();
        ws.join("Cargo.toml").display().to_string()
    }

    fn resolve_line(&self) -> String {
        format!(
            "metadata --offline --locked --all-features --format-version 1 --manifest-path {} offline=unset",
            self.manifest()
        )
    }

    fn fetch_line(&self) -> String {
        format!(
            "fetch --locked --manifest-path {} offline=unset",
            self.manifest()
        )
    }
}

/// Offline is an argument right after the subcommand, never `CARGO_NET_OFFLINE`.
fn offline(line: &str) -> bool {
    line.split(' ').nth(1) == Some("--offline") && line.ends_with(" offline=unset")
}

/// Cargo can't resolve offline, so the run re-checks under the fetch lock, fetches,
/// and builds offline, once. The next run resolves offline and doesn't fetch.
#[test]
fn failing_metadata_check_triggers_fetch() {
    let f = Fake::new();
    // An empty CARGO_TARGET_DIR means "unset" to the pool; the fetch must not see it.
    let o = f
        .cmd(&["build"])
        .env("CARGO_TARGET_DIR", "")
        .env("FAKE_RESOLVE_EXIT", "101")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let (resolve, fetch) = (f.resolve_line(), f.fetch_line());
    assert_eq!(
        f.lines(),
        [
            resolve.as_str(),
            resolve.as_str(),
            fetch.as_str(),
            "build --offline offline=unset",
        ]
    );
    // Fetch output never reaches cargo's stdout (it may be --message-format json).
    assert!(!String::from_utf8_lossy(&o.stdout).contains("fake-fetch"));
    assert!(text(&o).contains("fake-fetch-stdout"), "{}", text(&o));

    let o = f
        .cmd(&["build"])
        .env("FAKE_RESOLVE_EXIT", "101")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(f.calls("fetch").len(), 1, "{:?}", f.lines());
    assert_eq!(
        f.lines()[4..],
        [resolve.as_str(), "build --offline offline=unset"]
    );
}

#[test]
fn passing_metadata_check_skips_fetch() {
    let f = Fake::new();
    f.run(&["build"]);
    assert_eq!(
        f.lines(),
        [f.resolve_line().as_str(), "build --offline offline=unset"]
    );
    // Short aliases are build-like too.
    f.run(&["c"]);
    f.run(&["t", "--no-run"]);
    assert!(f.calls("fetch").is_empty(), "{:?}", f.lines());
    assert_eq!(f.calls("c"), ["c --offline offline=unset"]);
    assert_eq!(f.calls("t"), ["t --offline --no-run offline=unset"]);
}

/// A run that builds std needs std's own dependencies too, which cargo's offline resolution
/// does not look at: it never gets `--offline`, however it asks for std.
#[test]
fn std_builds_stay_online() {
    let f = Fake::new();
    f.run(&["build", "-Zbuild-std=core,alloc"]);
    f.run(&["build", "-Z", "build-std"]);
    let o = f
        .cmd(&["build"])
        .env("CARGO_UNSTABLE_BUILD_STD", "core")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    write(
        &f.ws.join(".cargo/config.toml"),
        "[unstable]\nbuild-std = [\"core\"]\n",
    );
    f.run(&["build"]);
    assert_eq!(
        f.lines(),
        [
            "build -Zbuild-std=core,alloc offline=unset",
            "build -Z build-std offline=unset",
            "build offline=unset",
            "build offline=unset",
        ]
    );
    // An option of std's alone builds no std.
    write(
        &f.ws.join(".cargo/config.toml"),
        "[unstable]\nbuild-std-features = [\"panic_immediate_abort\"]\n",
    );
    f.run(&["check"]);
    assert_eq!(f.calls("check"), ["check --offline offline=unset"]);
}

/// Without a `Cargo.lock` both `--locked` steps would fail: the build runs online without them.
#[test]
fn no_lock_file_builds_online() {
    let f = Fake::new();
    std::fs::remove_file(f.ws.join("Cargo.lock")).unwrap();
    f.run(&["build"]);
    assert_eq!(f.lines(), ["build offline=unset"]);
}

/// An optional dependency behind a feature that was never downloaded. A default-features
/// resolve passes, and `build --features x` would then fail offline where plain cargo succeeds;
/// the all-features pre-check notices, so the run fetches first.
#[test]
fn feature_gated_optional_dep_triggers_fetch() {
    let f = Fake::new();
    let o = f
        .cmd(&["build", "--features", "x"])
        .env("FAKE_OPTIONAL_MISSING", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let (resolve, fetch) = (f.resolve_line(), f.fetch_line());
    assert_eq!(
        f.lines(),
        [
            resolve.as_str(),
            resolve.as_str(),
            fetch.as_str(),
            "build --offline --features x offline=unset",
        ]
    );
}

/// There is no rerun path. A failing offline build is the answer, printed once.
#[test]
fn failing_build_runs_exactly_once() {
    let f = Fake::new();
    let o = f
        .cmd(&["build"])
        .env("FAKE_OFFLINE_EXIT", "101")
        .env("FAKE_EXIT", "101")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(101), "{}", text(&o));
    assert_eq!(f.calls("build"), ["build --offline offline=unset"]);
    assert!(f.calls("fetch").is_empty(), "{:?}", f.lines());
}

/// A panic in mmrc's part of `mmrc cargo` never fails a cargo that would
/// have worked. Before cargo started, cargo runs as asked, without the pool; after, cargo ran
/// once and its exit code stands.
#[test]
fn panic_in_the_pool_never_fails_cargo() {
    let f = Fake::new();
    let o = f
        .cmd(&["build"])
        .env("MMRC_TEST_POOL_PANIC", "start")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert_eq!(f.calls("build"), ["build offline=unset"], "{}", text(&o));
    assert_eq!(f.targets(), ["unset"], "not pooled");
    let f = Fake::new();
    let o = f
        .cmd(&["build"])
        .env("MMRC_TEST_POOL_PANIC", "end")
        .env("FAKE_OFFLINE_EXIT", "3")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));
    assert_eq!(f.calls("build").len(), 1, "{:?}", f.lines());
}

/// `--offline` goes right after the subcommand (after `+toolchain` and global
/// flags, before `--`), so nested cargo runs (xtask, test fixtures) never inherit offline mode.
#[test]
fn offline_is_an_argument_not_env() {
    let f = Fake::new();
    f.run(&["+stable", "-q", "run", "--", "--x"]);
    f.run(&["--color", "never", "clippy", "--all-targets"]);
    // The pre-check runs with the same toolchain: `+stable metadata ...`.
    let runs: Vec<String> = f
        .calls("+stable")
        .into_iter()
        .filter(|l| !l.starts_with("+stable metadata "))
        .collect();
    assert_eq!(
        runs,
        vec!["+stable -q run --offline -- --x offline=unset".to_owned()]
    );
    assert_eq!(
        f.calls("--color"),
        vec!["--color never clippy --offline --all-targets offline=unset".to_owned()]
    );
}

/// Runs that can't resolve offline queue on the fetch lock; the first fetches, the rest find
/// everything there on their re-check.
#[test]
fn concurrent_runs_fetch_once() {
    let f = Fake::new();
    let kids: Vec<_> = (0..8)
        .map(|_| {
            f.cmd(&["build"])
                .env("FAKE_RESOLVE_EXIT", "101")
                .env("FAKE_FETCH_SLEEP", "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for k in kids {
        let o = k.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
    }
    assert_eq!(f.calls("fetch").len(), 1, "{:?}", f.calls("fetch"));
    let builds = f.calls("build");
    assert_eq!(builds.len(), 8, "{builds:?}");
    assert!(builds.iter().all(|l| offline(l)), "{builds:?}");
}

/// Runs queued on the fetch lock behind a fetch that fails (no network, say) build
/// online at once instead of each failing the same fetch in turn.
#[test]
fn concurrent_runs_fail_a_fetch_once() {
    let f = Fake::new();
    let kids: Vec<_> = (0..6)
        .map(|_| {
            f.cmd(&["build"])
                .env("FAKE_RESOLVE_EXIT", "101")
                .env("FAKE_FETCH_EXIT", "101")
                .env("FAKE_FETCH_SLEEP", "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for k in kids {
        let o = k.wait_with_output().unwrap();
        assert!(o.status.success(), "{}", text(&o));
    }
    assert_eq!(f.calls("fetch").len(), 1, "{:?}", f.calls("fetch"));
    let builds = f.calls("build");
    assert_eq!(builds, vec!["build offline=unset"; 6]);
}

/// An agent adds a dependency to a member `Cargo.toml` and builds. The lock is
/// stale, so both `--locked` steps fail (the offline resolve and the fetch); the one build runs
/// online, never offline.
#[test]
fn manifest_edit_never_forces_offline() {
    let f = Fake::new();
    f.run(&["build"]);
    assert!(offline(&f.calls("build")[0]));
    write(
        &f.ws.join("m/Cargo.toml"),
        "[package]\nname = \"m\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nserde = \"1\"\n",
    );
    let o = f
        .cmd(&["build"])
        .env("FAKE_RESOLVE_EXIT", "101")
        .env("FAKE_FETCH_EXIT", "101")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let (resolve, fetch) = (f.resolve_line(), f.fetch_line());
    assert_eq!(
        f.lines()[2..],
        [
            resolve.as_str(),
            resolve.as_str(),
            fetch.as_str(),
            "build offline=unset",
        ]
    );
}

/// The user's own choice wins and mmrc adds nothing to cargo's argv and fetches
/// nothing (a user's offline run still gets the overlay's pre-check). Cargo 1.100
/// reads `CARGO_NET_OFFLINE` as exactly `true` or `false` (anything else is an error once cargo
/// reads `net.offline`), and `--config` beats the environment.
#[test]
fn user_offline_skips_fetch() {
    let f = Fake::new();
    f.run(&["build", "--offline"]);
    f.run(&["build", "--frozen"]);
    f.run(&["build", "--config", "net.offline=true"]);
    f.run(&["build", "--config=net.offline = false"]);
    for v in ["true", "false", "1", "0"] {
        let o = f
            .cmd(&["build"])
            .env("CARGO_NET_OFFLINE", v)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o));
    }
    assert!(f.calls("fetch").is_empty(), "{:?}", f.lines());
    assert_eq!(
        f.calls("build"),
        [
            "build --offline offline=unset",
            "build --frozen offline=unset",
            "build --config net.offline=true offline=unset",
            "build --config=net.offline = false offline=unset",
            "build offline=true",
            "build offline=false",
            "build offline=1",
            "build offline=0",
        ]
    );
}

#[test]
fn non_build_subcommands_untouched() {
    let f = Fake::new();
    f.run(&["update"]);
    f.run(&["add", "serde"]);
    f.run(&["generate-lockfile"]);
    f.run(&["--locked", "metadata", "--format-version", "1"]);
    f.run(&["--directory", "m", "metadata"]);
    assert!(f.calls("fetch").is_empty(), "{:?}", f.calls("fetch"));
    assert!(f.calls("metadata").is_empty(), "{:?}", f.calls("metadata"));
    for sub in [
        "update",
        "add",
        "generate-lockfile",
        "--locked",
        "--directory",
    ] {
        let c = f.calls(sub);
        assert_eq!(c.len(), 1, "{sub}: {c:?}");
        assert!(!c[0].contains("--offline"), "{c:?}");
        assert!(c[0].ends_with(" offline=unset"), "{c:?}");
    }
}

/// A target dir configured anywhere cargo reads one (here `build.target-dir` in
/// `.cargo/config.toml`, and `CARGO_BUILD_TARGET_DIR`) makes the pool step aside, exactly as
/// `--target-dir` does: cargo is given no slot.
#[test]
fn config_target_dir_respected() {
    let f = Fake::new();
    f.run(&["build"]);
    let pooled = &f.targets()[0];
    assert!(
        pooled.contains("slot-"),
        "the default target dir is pooled: {pooled}"
    );
    // The slot is the build dir too, on the command line.
    let bd = std::fs::read_to_string(f.log.with_extension("build_dir")).unwrap();
    assert_eq!(
        bd.trim(),
        format!(
            "build.build-dir={}",
            toml_edit::Value::from(pooled.as_str())
        )
    );
    let o = f
        .cmd(&["build"])
        .env("CARGO_BUILD_TARGET_DIR", f.ws.join("envtgt"))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(f.targets()[1], "unset", "CARGO_BUILD_TARGET_DIR overridden");
    write(
        &f.ws.join(".cargo/config.toml"),
        "[build]\ntarget-dir = \"tgt\"\n",
    );
    f.run(&["build"]);
    assert_eq!(f.targets()[2], "unset", "build.target-dir overridden");
    assert_eq!(f.targets().len(), 3);
}

/// The daemon's eviction pass removes slots idle past `pool_idle`, then the least recently
/// used unleased slots until the pools fit `pool_max_bytes`. A leased slot is never touched.
#[test]
fn pool_evicts_idle_and_lru_unleased_slots() {
    use mmrc::config::Config;
    use mmrc::pool::{evict_pools, pool_bytes};
    use std::time::{Duration, SystemTime};
    const GIB: u64 = 1 << 30;
    let t = tempfile::tempdir().unwrap();
    let pools = t.path().join("pools");
    let now = SystemTime::now();
    let hours_ago = |h: u64| now - Duration::from_secs(h * 3600);
    // A slot of `size` bytes (a sparse file) last used at `at`.
    let slot = |base: &Path, i: usize, size: u64, at: SystemTime| -> PathBuf {
        let dir = base.join(format!("slot-{i}"));
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        std::fs::File::create(dir.join("debug/blob"))
            .unwrap()
            .set_len(size)
            .unwrap();
        let used = std::fs::File::create(base.join(format!("slot-{i}.last-used"))).unwrap();
        used.set_modified(at).unwrap();
        dir
    };
    let base = pools.join("0123456789abcdef");
    let oldest = slot(&base, 0, 2 * GIB, hours_ago(3));
    let leased = slot(&base, 1, 2 * GIB, hours_ago(5));
    let newest = slot(&base, 2, 2 * GIB, hours_ago(1));
    let idle = slot(&pools.join("fedcba9876543210"), 0, 10, hours_ago(8 * 24));
    let lock = std::fs::File::create(base.join("slot-1.lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB).unwrap();
    let cfg = |gb: u64| Config {
        pool_root: Some(pools.clone()),
        pool_max_gb: Some(gb),
        ..Config::default()
    };
    assert_eq!(pool_bytes(&cfg(100)), 6 * GIB + 10);

    // Under the cap: only the idle slot goes.
    assert_eq!(evict_pools(&cfg(100)).unwrap(), 10);
    assert!(!idle.exists());
    assert!(oldest.exists() && leased.exists() && newest.exists());
    // 2.5 slots: the least recently used unleased slot goes first.
    assert_eq!(evict_pools(&cfg(5)).unwrap(), 2 * GIB);
    assert!(!oldest.exists());
    assert!(leased.exists() && newest.exists());
    // 1.5 slots: the next one goes; the leased one (the oldest of all) survives.
    assert_eq!(evict_pools(&cfg(3)).unwrap(), 2 * GIB);
    assert!(!newest.exists());
    assert!(leased.join("debug/blob").exists());
    assert_eq!(pool_bytes(&cfg(3)), 2 * GIB);
    assert_eq!(
        evict_pools(&cfg(1)).unwrap(),
        0,
        "a leased slot is never touched"
    );
    drop(lock);
}

/// Pool eviction and the reclaim of a deleted checkout's pool (`<pools>/<ck>` whole) work
/// while `slot-<i>.cargo-home` links name the real `CARGO_HOME` (a temp stand-in), and neither
/// measures nor deletes through them: the links go, the home stays whole and uncounted.
#[test]
fn pool_reclaim_never_follows_cargo_home_links() {
    use mmrc::config::Config;
    use mmrc::pool::{evict_pools, pool_bytes, reclaim_stale, stale_pools};
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("real-cargo-home");
    let pkg = home.join("registry/src/index-0123456789abcdef/dep-0.1.0");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("big"), vec![1u8; 100_000]).unwrap();
    let pools = t.path().join("pools");
    let slot = |base: &Path, i: usize| -> PathBuf {
        let dir = base.join(format!("slot-{i}"));
        std::fs::create_dir_all(dir.join("debug")).unwrap();
        std::fs::write(dir.join("debug/blob"), vec![2u8; 10]).unwrap();
        mmrc::sys::fs::symlink(&home, base.join(format!("slot-{i}.cargo-home"))).unwrap();
        dir
    };
    let cfg = Config {
        pool_root: Some(pools.clone()),
        pool_idle_days: Some(0),
        ..Config::default()
    };
    // Eviction: the idle slot goes, with its link.
    let evicted = pools.join("0123456789abcdef");
    slot(&evicted, 0);
    assert_eq!(pool_bytes(&cfg), 10, "the home is not counted");
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert_eq!(evict_pools(&cfg).unwrap(), 10);
    assert!(!evicted.join("slot-0").exists());
    assert!(std::fs::symlink_metadata(evicted.join("slot-0.cargo-home")).is_err());
    assert!(pkg.join("big").is_file());

    // A deleted checkout's pool goes whole.
    let stale = pools.join("fedcba9876543210");
    slot(&stale, 0);
    slot(&stale, 1);
    std::fs::write(
        stale.join("root"),
        t.path()
            .join("deleted-checkout")
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let root_len = std::fs::metadata(stale.join("root")).unwrap().len();
    // Each link counts its own size, as removing it frees that, never the
    // home's 100 000 bytes behind it.
    let links: u64 = (0..2)
        .map(|i| {
            let m = std::fs::symlink_metadata(stale.join(format!("slot-{i}.cargo-home"))).unwrap();
            assert!(m.file_type().is_symlink());
            m.len()
        })
        .sum();
    assert!(links < 100_000, "{links}");
    assert_eq!(
        stale_pools(&pools),
        [(stale.clone(), 20 + root_len + links)]
    );
    let r = reclaim_stale(&pools);
    assert_eq!((r.pools, r.leased), (1, 0), "{r:?}");
    assert!(!stale.exists());
    assert_eq!(
        std::fs::read(pkg.join("big")).unwrap().len(),
        100_000,
        "the home is whole"
    );
}

/// A bad config is reported once on stderr, and the build still runs.
#[test]
fn config_error_printed_once() {
    let f = Fake::new();
    let bad = f.home.with_file_name("bad.toml");
    write(&bad, "cores = [\n");
    let o = f.cmd(&["build"]).env("MMRC_CONFIG", &bad).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("config error")).collect();
    assert_eq!(lines.len(), 1, "{err}");
    // `ConfigError` prints `<path>: <message>`, or `<path>:<line>:<col>: <message>`.
    let want = format!("mmrc: config error: {}:", bad.display());
    assert!(lines[0].starts_with(&want), "{err}");
    assert!(lines[0].ends_with(". Using defaults"), "{err}");
    assert_eq!(f.calls("build").len(), 1, "{:?}", f.lines());
}

/// With a last good config kept in the state dir, a bad config falls back
/// to it, and the notice names it rather than the defaults.
#[test]
fn config_error_falls_back_to_last_good() {
    let f = Fake::new();
    std::fs::create_dir_all(&f.home).unwrap();
    write(&f.home.join(mmrc::config::LAST_GOOD), "cores = 3\n");
    let bad = f.home.with_file_name("bad.toml");
    write(&bad, "cores = [\n");
    let o = f.cmd(&["build"]).env("MMRC_CONFIG", &bad).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let err = String::from_utf8_lossy(&o.stderr);
    let lines: Vec<&str> = err.lines().filter(|l| l.contains("config error")).collect();
    assert_eq!(lines.len(), 1, "{err}");
    assert!(lines[0].ends_with(". Using last good config"), "{err}");
    assert_eq!(f.calls("build").len(), 1, "{:?}", f.lines());
}

/// An offline run (resolved offline by the pre-check, or the user's `--offline`) gets
/// a `CARGO_HOME` overlay of its own under `<state dir>/cargo-home/`, through the slot's stable
/// link `slot-<i>.cargo-home`, with `MMRC_CARGO_HOME_REAL` naming the real one. After the
/// run the link names the real `CARGO_HOME` and the overlay is gone. A cargo version not
/// tested runs with the real one, through the same link.
#[test]
fn offline_run_uses_overlay() {
    let f = Fake::new();
    std::fs::create_dir_all(f.real_home()).unwrap();
    let real = f.real_home().display().to_string();
    f.run(&["build"]);
    f.run(&["build", "--offline"]);
    let homes = f.homes();
    assert_eq!(homes.len(), 2, "{homes:?}");
    for (home, named_real, during) in &homes {
        let link = Path::new(home);
        assert_eq!(link.file_name().unwrap(), "slot-0.cargo-home", "{home}");
        assert!(link.starts_with(f.home.join("pools")), "{home}");
        assert_eq!(named_real, &real);
        assert!(
            Path::new(during).starts_with(f.home.join("cargo-home")),
            "{during}"
        );
        assert_eq!(std::fs::read_link(link).unwrap(), f.real_home());
    }
    let left: Vec<_> = std::fs::read_dir(f.home.join("cargo-home"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(f.calls("build").iter().all(|l| l.contains("--offline")));

    let o = f
        .cmd(&["build"])
        .env("FAKE_CARGO_MINOR", "99")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(f.homes()[2], (homes[0].0.clone(), real.clone(), real));
}

/// A run that builds online, without an overlay, uses the real `CARGO_HOME` through the
/// same slot link as the slot's overlay runs (cargo's fingerprints keep each registry
/// package's path, so a switch of path would rebuild every one), with
/// `MMRC_CARGO_HOME_REAL` naming the real one, so the wrapper remaps and keys it as such.
/// Without a real `CARGO_HOME` dir (cargo creates it, which it could not do through a link) the
/// run gets cargo's own.
#[test]
fn online_run_uses_the_slot_link_to_the_real_home() {
    let f = Fake::new();
    let online = || {
        let o = f
            .cmd(&["build"])
            .env("FAKE_RESOLVE_EXIT", "101")
            .env("FAKE_FETCH_EXIT", "101")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o));
    };
    let real = f.real_home().display().to_string();
    online();
    assert_eq!(f.homes(), [(real.clone(), "unset".into(), "unset".into())]);
    std::fs::create_dir_all(f.real_home()).unwrap();
    f.run(&["build"]);
    online();
    assert_eq!(
        f.calls("build"),
        [
            "build offline=unset",
            "build --offline offline=unset",
            "build offline=unset"
        ]
    );
    let homes = f.homes();
    let link = &homes[1].0;
    assert!(link.ends_with("slot-0.cargo-home"), "{homes:?}");
    assert_eq!(homes[2], (link.clone(), real.clone(), real));
}

/// The offline pre-check of a run that gets an overlay runs inside the overlay (its
/// own lock files), never against the real `CARGO_HOME`; the build then uses that overlay.
#[test]
fn precheck_runs_inside_the_overlay() {
    let f = Fake::new();
    f.run(&["build"]);
    let metas = f.meta_homes();
    assert_eq!(metas.len(), 1, "{metas:?}");
    assert!(
        Path::new(&metas[0]).starts_with(f.home.join("cargo-home")),
        "{metas:?}"
    );
    let homes = f.homes();
    assert_eq!(homes.len(), 1, "{homes:?}");
    assert!(homes[0].0.ends_with("slot-0.cargo-home"), "{homes:?}");
    assert_eq!(homes[0].2, metas[0], "the overlay the pre-check ran in");
}

/// A user's `--offline` run gets an overlay only when cargo resolves offline in it;
/// otherwise it runs as the user asked, with the real `CARGO_HOME`, and nothing is fetched.
#[test]
fn user_offline_run_gets_the_precheck() {
    let f = Fake::new();
    let o = f
        .cmd(&["build", "--offline"])
        .env("FAKE_RESOLVE_EXIT", "101")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(f.meta_homes().len(), 1, "the pre-check ran");
    let real = f.real_home().display().to_string();
    assert_eq!(f.homes(), [(real, "unset".into(), "unset".into())]);
    assert!(f.calls("fetch").is_empty(), "{:?}", f.lines());
}

/// A `mmrc cargo` run inside an overlaid one (`MMRC_CARGO_HOME_REAL` set,
/// `CARGO_HOME` the overlay's link) runs cargo with the real `CARGO_HOME` and without the
/// variable, as a plain cargo would.
#[test]
fn nested_run_restores_real_cargo_home() {
    let f = Fake::new();
    let o = f
        .cmd(&["build"])
        .env("FAKE_RESOLVE_EXIT", "101")
        .env("FAKE_FETCH_EXIT", "101")
        .env("CARGO_HOME", f.home.join("pools/x/slot-0.cargo-home"))
        .env("MMRC_CARGO_HOME_REAL", f.real_home())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let real = f.real_home().display().to_string();
    assert_eq!(f.homes(), [(real, "unset".into(), "unset".into())]);
}

/// A slot link left naming a dead run's overlay (a run killed outright) names the
/// real `CARGO_HOME` again once the slot is leased, by an online run too.
#[test]
fn dangling_slot_link_repaired_on_lease() {
    let f = Fake::new();
    f.run(&["build"]);
    let links = f.links();
    assert_eq!(links.len(), 1, "{links:?}");
    std::fs::remove_file(&links[0]).unwrap();
    mmrc::sys::fs::symlink(f.home.join("cargo-home/1-2-3"), &links[0]).unwrap();
    let o = f
        .cmd(&["build"])
        .env("FAKE_RESOLVE_EXIT", "101")
        .env("FAKE_FETCH_EXIT", "101")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read_link(&links[0]).unwrap(), f.real_home());
}

/// Under `test-hooks`, an offline run whose `CARGO_HOME` is the user's real one
/// (here, the one the harness names) refuses to build rather than make an overlay over it.
#[cfg(feature = "test-hooks")]
#[test]
fn overlay_over_the_users_cargo_home_refused() {
    let f = Fake::new();
    let o = f
        .cmd(&["build"])
        .env("MMRC_TEST_REAL_CARGO_HOME", f.real_home())
        .output()
        .unwrap();
    assert!(!o.status.success(), "{}", text(&o));
    assert!(f.homes().is_empty(), "no build ran: {:?}", f.homes());
    let left = std::fs::read_dir(f.home.join("cargo-home")).map_or(0, |d| d.count());
    assert_eq!(left, 0);
}

/// A global `build.build-dir` (as `mmrc setup --build-dir` writes) would
/// make every pooled run of a checkout share one build dir, and its lock; the pool gives each
/// run its slot as the build dir too.
#[test]
fn pooled_run_builds_in_its_slot_despite_a_global_build_dir() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    let shared = t.path().join("shared-build");
    let ch = home.with_file_name("cargo-home");
    std::fs::create_dir_all(&ch).unwrap();
    std::fs::write(
        ch.join("config.toml"),
        format!(
            "[build]\nbuild-dir = {}\n",
            toml_edit::Value::from(format!("{}/{{workspace-path-hash}}", shared.display()))
        ),
    )
    .unwrap();
    let o = rf(&d, &home, &["build"])
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(slots(&home).len(), 1, "{}", text(&o));
    assert!(slots(&home)[0].join("debug/build").is_dir());
    assert!(!shared.exists(), "the global build dir was used");
}

/// The storage folder is missing (a drive unplugged): `mmrc cargo` runs
/// cargo in its own target dir and creates nothing there.
#[test]
fn missing_storage_folder_steps_the_pool_aside() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    let storage = t.path().join("unplugged/rf");
    let cfg = t.path().join("storage.toml");
    std::fs::write(
        &cfg,
        format!(
            "storage = {}\n",
            toml_edit::Value::from(storage.display().to_string())
        ),
    )
    .unwrap();
    let o = rf(&d, &home, &["build"])
        .env("MMRC_CONFIG", &cfg)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("is missing"), "{}", text(&o));
    assert!(d.join("target/debug").is_dir());
    assert!(!storage.exists() && !t.path().join("unplugged").exists());
}

/// `cmd`'s output, once it ends. One that doesn't within `limit` is ended with all it started
/// (a cargo waiting for another's lock would hold its output open) and fails the test.
fn ends_within(cmd: &mut Command, what: &str, limit: std::time::Duration) -> Output {
    let mut c = common::harness::spawn(cmd, what);
    let started = std::time::Instant::now();
    while c.running() {
        if started.elapsed() > limit {
            common::harness::kill_tree(&mut c.child);
            let err = c.err.take().unwrap().join().unwrap();
            panic!(
                "{what} had not ended after {limit:?}: {}",
                String::from_utf8_lossy(&err)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    c.wait()
}

/// Longest a pooled build with a cargo in its build script may take.
const NESTED_LIMIT: std::time::Duration = std::time::Duration::from_secs(180);

/// The pool hands cargo the slot as its build dir on the command
/// line, never through the environment, so a build script that runs a nested cargo with its own
/// `--target-dir` (wasm builders and the like) gets a build dir of its own. With the build dir
/// in the environment the nested cargo waits forever on the outer build's lock.
#[test]
fn nested_cargo_in_a_build_script_gets_its_own_build_dir() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    std::fs::write(
        d.join("build.rs"),
        r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let inner = out.join("inner");
    std::fs::create_dir_all(inner.join("src")).unwrap();
    std::fs::write(
        inner.join("Cargo.toml"),
        "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(inner.join("src/lib.rs"), "pub fn g() {}\n").unwrap();
    assert!(
        std::env::var_os("CARGO_BUILD_BUILD_DIR").is_none(),
        "the build dir reached the build script's environment"
    );
    let st = std::process::Command::new(std::env::var_os("CARGO").unwrap())
        .args(["build", "--offline", "--manifest-path"])
        .arg(inner.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(out.join("inner-target"))
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("RUSTC_WRAPPER")
        .status()
        .unwrap();
    assert!(st.success());
}
"#,
    )
    .unwrap();
    let build = &mut rf(&d, &home, &["build"]);
    let o = ends_within(build, "a pooled build, a cargo in it", NESTED_LIMIT);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(slots(&home).len(), 1, "{}", text(&o));
}

/// A cargo that a build script starts without a `--target-dir` builds in its own project's
/// `target`, as with plain cargo: in the slot it would wait for the lock of the build that waits
/// for it. With a daemon, with none, and with no mmrc as the wrapper.
#[test]
fn nested_cargo_without_a_target_dir_builds_in_its_own() {
    let mmrc = env!("CARGO_BIN_EXE_mmrc");
    for (wrapper, daemon) in [("", false), (mmrc, false), (mmrc, true)] {
        let what = format!("wrapper {wrapper:?}, a daemon: {daemon}");
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let d = fixture(t.path(), false);
        let inner = t.path().join("inner");
        write(
            &inner.join("Cargo.toml"),
            "[package]\nname = \"inner\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(&inner.join("src/lib.rs"), "pub fn g() {}\n");
        write(
            &d.join("build.rs"),
            r#"fn main() {
    let st = std::process::Command::new(std::env::var_os("CARGO").unwrap())
        .args(["build", "--offline", "--manifest-path"])
        .arg(std::env::var_os("FX_INNER").unwrap())
        .status()
        .unwrap();
    assert!(st.success());
}
"#,
        );
        let _daemon = daemon.then(|| {
            std::fs::create_dir_all(&home).unwrap();
            common::harness::start_daemon(&home)
        });
        let mut build = rf(&d, &home, &["build"]);
        build
            .env("RUSTC_WRAPPER", wrapper)
            .env("MMRC_AUTOSTART", "0")
            .env("FX_INNER", inner.join("Cargo.toml"));
        let o = ends_within(&mut build, &what, NESTED_LIMIT);
        assert!(o.status.success(), "{what}: {}", text(&o));
        let unmanaged = text(&o).contains("unmanaged mode");
        assert_eq!(
            unmanaged,
            !wrapper.is_empty() && !daemon,
            "{what}: {}",
            text(&o)
        );
        assert_eq!(slots(&home).len(), 1, "{what}: {}", text(&o));
        assert!(inner.join("target/debug").is_dir(), "{what}: {}", text(&o));
    }
}

/// The pool root and each checkout's pool are private to the user, as in
/// the state dir, wherever they are (a storage folder on a shared drive).
#[test]
fn pool_dirs_are_private() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let d = fixture(t.path(), false);
    // On Windows the shared folder lets every user in.
    let shared = t.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    #[cfg(windows)]
    {
        let o = Command::new("icacls")
            .arg(&shared)
            .args(["/grant", "*S-1-1-0:(OI)(CI)F"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o));
    }
    let pools = shared.join("pools");
    let cfg = t.path().join("pools.toml");
    std::fs::write(
        &cfg,
        format!(
            "pool_root = {}\n",
            toml_edit::Value::from(pools.display().to_string())
        ),
    )
    .unwrap();
    let o = rf(&d, &home, &["build"])
        .env("MMRC_CONFIG", &cfg)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert_private(&pools);
    let bases: Vec<_> = std::fs::read_dir(&pools).unwrap().flatten().collect();
    assert_eq!(bases.len(), 1, "{}", text(&o));
    assert_private(&bases[0].path());
}

/// A state dir others can write is refused: no build goes into a pool there, where another user
/// could change what it runs. It builds in cargo's own target dir.
#[cfg(unix)]
#[test]
fn no_pool_in_a_state_dir_others_can_write() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let d = fixture(t.path(), false);
    let home = t.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o777)).unwrap();
    let o = rf(&d, &home, &["build"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("Running without a pool"), "{}", text(&o));
    assert!(!home.join("pools").exists());
    assert!(d.join("target/debug").exists());
}

/// Dir `p` is this user's alone: mode 0700; on Windows, an access list that lets no account but
/// this user, SYSTEM and the Administrators group write there.
fn assert_private(p: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", p.display());
    }
    #[cfg(windows)]
    {
        let who = mmrc::sys::fs::others_can_write(p).unwrap();
        assert_eq!(who, None, "{}", p.display());
    }
}
