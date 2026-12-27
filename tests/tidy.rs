//! Set-and-forget storage. Daemons the tests start tidy without disk
//! pressure (`MMRC_TEST_FREE_BYTES` reports plenty everywhere): superseded units inside
//! live target dirs, target dirs of removed worktrees and long idle ones, toolchains mmrc
//! installed; and `status` reports it. Builds use real cargo; every target dir, checkout and
//! state dir is in a temp dir; `rustup` is a fake on the daemon's `PATH`.
//!
//! Passes: the watchdog's timer stays at its day (except in `status_reports_storage`), the
//! pass after the first build is waited for, and then each pass is asked for with `SIGUSR1`
//! (a test hook) and waited for by its count, so passes run exactly when a test says.
//!
//! The storage folder's budget: daemons with a storage folder and a budget set
//! (`MMRC_TEST_STORAGE_BUDGET_BYTES`) run a budget pass as they start and in each tidy pass.
//! Those tests build cargo's build-dir layout (`<storage>/build/<a>/<b>/debug/build/<pkg>/<hash>`)
//! by hand, with the targets and units a daemon would have recorded, or build into it with
//! real cargo (`CARGO_BUILD_BUILD_DIR`).

use crate::common;

use common::harness::*;
use common::loopback::PeerWorld;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Passes a retried wait asks for before it may fail.
const RETRY_PASSES: u32 = 5;

/// A keep, in ms, that nothing in a test outlives.
const NEVER: &str = "4000000000000";

/// A daemon whose volumes all report plenty of free space, and its world.
struct Rig {
    d: Daemon,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

impl Rig {
    /// `config` is its config file's text; `extra` goes into its environment.
    fn start(config: &str, extra: &[(&str, &str)]) -> Rig {
        Rig::start_in(World::new(), config, extra)
    }

    /// [`Rig::start`] in world `w`, its state dir `<root>/rf`.
    fn start_in(w: World, config: &str, extra: &[(&str, &str)]) -> Rig {
        let dir = w.rf_dir("rf");
        let free = w.root.join("free-bytes");
        std::fs::write(&free, (1u64 << 50).to_string()).unwrap();
        let config_file = w.root.join("config.toml");
        std::fs::write(&config_file, config).unwrap();
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_FREE_BYTES", free.as_os_str()),
            ("MMRC_CONFIG", config_file.as_os_str()),
        ];
        env.extend(extra.iter().map(|(k, v)| (*k, OsStr::new(*v))));
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
        Rig { w, d }
    }

    /// A new daemon on the same state dir, config and free space (the old one has exited);
    /// `extra` goes into its environment.
    fn restart(&mut self, extra: &[(&str, &str)]) {
        self.d.kill();
        let dir = self.d.dir.clone();
        let free = self.w.root.join("free-bytes");
        let config_file = self.w.root.join("config.toml");
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_FREE_BYTES", free.as_os_str()),
            ("MMRC_CONFIG", config_file.as_os_str()),
        ];
        env.extend(extra.iter().map(|(k, v)| (*k, OsStr::new(*v))));
        self.d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
    }

    /// `cargo <args>` in `ws` into `target`, through the daemon.
    fn cargo(&self, ws: &Path, target: &Path, args: &[&str]) {
        ok(&mut cargo(ws, target, &self.d.dir, args), "cargo");
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.d.stats(), name)
    }

    /// Wait until counter `name` reaches `n`, for as long as the daemon answers (a dead one
    /// fails [`Rig::stat`] at once), up to [`PATIENCE`].
    fn wait_count(&self, name: &str, n: u64) {
        let deadline = Instant::now() + PATIENCE;
        while self.stat(name) < n {
            assert!(Instant::now() < deadline, "{name} never reached {n}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until `tidy_passes` reaches `n`.
    fn wait_passes(&self, n: u64) {
        self.wait_count("tidy_passes", n);
    }

    /// The pass that runs once the first build's cargo exits.
    fn wait_start_pass(&self) {
        self.wait_passes(1);
    }

    /// One tidy pass now ([`tidy_now`]), and its end.
    fn pass(&self) {
        let before = self.stat("tidy_passes");
        tidy_now(self.d.child.as_ref().unwrap().pid);
        self.wait_passes(before + 1);
    }

    /// Passes until `done` holds (another test's fork may hold a dup of a lock's descriptor
    /// for a moment: the pass then rightly skips the dir).
    /// Fails only after [`RETRY_PASSES`] passes and [`DAEMON_PATIENCE`] both.
    fn pass_until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        for k in 1.. {
            self.pass();
            if done() {
                return;
            }
            assert!(
                k < RETRY_PASSES || start.elapsed() < DAEMON_PATIENCE,
                "never: {what}"
            );
        }
    }

    /// Wait until `budget_passes` reaches `n`.
    fn wait_budget(&self, n: u64) {
        self.wait_count("budget_passes", n);
    }

    /// Wait until `done` holds, asking for passes meanwhile; fails only after
    /// [`RETRY_PASSES`] passes and [`DAEMON_PATIENCE`] both.
    fn until(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        let mut k = 0;
        while !done() {
            assert!(
                k < RETRY_PASSES || start.elapsed() < DAEMON_PATIENCE,
                "never: {what}"
            );
            self.pass();
            k += 1;
        }
    }

    /// The storage folder's usage as `status` reports it.
    fn usage(&self) -> serde_json::Value {
        let s = status_json(&self.d.dir).expect("status");
        s["storage"]["usage"].clone()
    }

    /// The janitor's events, one JSON object per line.
    fn events(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(self.d.dir.join("janitor.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

/// A workspace whose dependency `a` (with a build script, and a feature `x`) is built by `app`.
fn feature_ws(root: &Path) -> PathBuf {
    let ws = root.join("fws");
    let w = |rel: &str, text: &str| {
        let p = ws.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    w(
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"a\", \"app\"]\n\n\
         [profile.dev]\nincremental = false\n",
    );
    w(
        "a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n\n\
         [features]\nx = []\n",
    );
    w(
        "a/build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    \
         let out = std::path::PathBuf::from(std::env::var(\"OUT_DIR\").unwrap());\n    \
         std::fs::write(out.join(\"v.rs\"), \"pub const V: u32 = 7;\").unwrap();\n}\n",
    );
    w(
        "a/src/lib.rs",
        "include!(concat!(env!(\"OUT_DIR\"), \"/v.rs\"));\n\
         #[cfg(feature = \"x\")]\npub fn x() -> u32 { 1 }\npub fn v() -> u32 { V }\n",
    );
    w(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\na = { path = \"../a\" }\n",
    );
    w(
        "app/src/main.rs",
        "fn main() { println!(\"{}\", a::v()); }\n",
    );
    ws
}

/// Whether cargo built package `pkg` into `target`'s `debug` profile in cargo 1.100's
/// build-dir layout (`debug/build/<pkg>/<hash>`). The tests that prune units compare whole
/// unit dirs, which only that layout has: with the classic one (`debug/build/<pkg>-<hash>`
/// and `debug/deps`, an older cargo) they say so and stop there. `src/daemon/tidy.rs`'s unit
/// tests cover the classic layout.
fn build_dir_layout(target: &Path, pkg: &str) -> bool {
    let debug = target.join("debug");
    if debug.join("build").join(pkg).is_dir() {
        return true;
    }
    let names = |dir: &str| -> Vec<String> {
        std::fs::read_dir(debug.join(dir))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    };
    let classic = names("build")
        .iter()
        .any(|n| n.starts_with(&format!("{pkg}-")))
        || names("deps")
            .iter()
            .any(|n| n.starts_with(&format!("lib{pkg}-")));
    assert!(classic, "no unit of {pkg} in {}", debug.display());
    mmrc::test_util::skip(&format!(
        "cargo built {} in the classic layout, not cargo 1.100's build-dir layout",
        target.display()
    ));
    false
}

/// The unit dirs of package `pkg` in `target`'s `debug` profile (cargo 1.100's build-dir
/// layout: `debug/build/<pkg>/<hash>`).
fn unit_dirs(target: &Path, pkg: &str) -> BTreeSet<PathBuf> {
    std::fs::read_dir(target.join("debug/build").join(pkg))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect()
}

/// A build script's compile dir (it holds the compiled script): never pruned per unit.
fn build_script_compile(unit: &Path) -> bool {
    std::fs::read_dir(unit.join("out"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("build_script_build")
        })
}

/// Every file under `dir` with its bytes (links as their target text), by path.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let t = e.file_type().unwrap();
            if t.is_dir() {
                todo.push(e.path());
            } else if t.is_symlink() {
                let to = std::fs::read_link(e.path()).unwrap();
                out.insert(e.path(), to.into_os_string().into_encoded_bytes());
            } else {
                out.insert(e.path(), std::fs::read(e.path()).unwrap());
            }
        }
    }
    out
}

/// Any `*.mmrc-trash-*` within two levels of `target`.
fn trash_left(target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(target).unwrap().flatten() {
        let mut level = vec![e.path()];
        if e.file_type().unwrap().is_dir() {
            level.extend(
                std::fs::read_dir(e.path())
                    .unwrap()
                    .flatten()
                    .map(|e| e.path()),
            );
        }
        out.extend(
            level
                .into_iter()
                .filter(|p| p.to_string_lossy().contains(".mmrc-trash-")),
        );
    }
    out
}

/// Two builds of `app` into `t`: with `a/x`, then without. Returns the unit dirs of each.
struct TwoBuilds {
    ws: PathBuf,
    t: PathBuf,
    old: BTreeSet<PathBuf>,
    new: BTreeSet<PathBuf>,
}

/// `None` (the test skipped) if cargo uses the classic layout ([`build_dir_layout`]).
fn two_builds(r: &Rig) -> Option<TwoBuilds> {
    let ws = feature_ws(&r.w.root);
    let t = r.w.target("t");
    r.cargo(&ws, &t, &["build", "-p", "app", "--features", "a/x"]);
    if !build_dir_layout(&t, "a") {
        return None;
    }
    r.wait_start_pass();
    let old: BTreeSet<PathBuf> = unit_dirs(&t, "a")
        .into_iter()
        .chain(unit_dirs(&t, "app"))
        .collect();
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    let all: BTreeSet<PathBuf> = unit_dirs(&t, "a")
        .into_iter()
        .chain(unit_dirs(&t, "app"))
        .collect();
    let new: BTreeSet<PathBuf> = all.difference(&old).cloned().collect();
    // a's build script compile, its run, its lib; app's bin: each again for the other feature
    // set.
    assert_eq!((old.len(), new.len()), (4, 4), "{old:?} {new:?}");
    Some(TwoBuilds { ws, t, old, new })
}

/// The units of the first build that a pass should prune: all but the build script's compile.
fn superseded(b: &TwoBuilds) -> Vec<&PathBuf> {
    b.old.iter().filter(|d| !build_script_compile(d)).collect()
}

#[test]
fn superseded_unit_pruned_current_untouched() {
    let r = Rig::start("", &[("MMRC_TEST_UNIT_KEEP_MS", "1000")]);
    let Some(b) = two_builds(&r) else { return };
    assert_eq!(superseded(&b).len(), 3);
    std::thread::sleep(Duration::from_secs(2));
    // Every file of the current build's units, the kept build script compile and the
    // uplifted binary.
    let kept_before: Vec<BTreeMap<PathBuf, Vec<u8>>> = (b.new.iter())
        .chain(b.old.iter().filter(|d| build_script_compile(d)))
        .map(|d| tree(d))
        .collect();
    let app_bin = std::fs::read(app_in(&b.t)).unwrap();
    r.pass_until("the old units pruned", || {
        superseded(&b).iter().all(|d| !d.exists())
    });
    for d in &b.old {
        assert_eq!(d.exists(), build_script_compile(d), "{}", d.display());
    }
    assert!(b.new.iter().all(|d| d.is_dir()));
    assert_eq!(r.stat("tidy_units_pruned"), 3);
    assert!(r.stat("tidy_bytes") > 0);
    assert_eq!(trash_left(&b.t), Vec::<PathBuf>::new(), "trash left");
    let events = r.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["why"], "superseded units");
    assert_eq!(events[0]["units"], 3);
    // Then the build is fresh: no rustc request reaches the daemon, and nothing it kept
    // changed.
    let before = r.d.stats();
    r.cargo(&b.ws, &b.t, &["build", "-p", "app"]);
    assert_eq!(delta(&r.d.stats(), &before, "requests"), 0, "not fresh");
    let kept_after: Vec<BTreeMap<PathBuf, Vec<u8>>> = (b.new.iter())
        .chain(b.old.iter().filter(|d| build_script_compile(d)))
        .map(|d| tree(d))
        .collect();
    assert!(kept_before == kept_after, "a kept unit's files changed");
    assert_eq!(std::fs::read(app_in(&b.t)).unwrap(), app_bin);
    assert_eq!(run_bin(&b.t, "app"), "7\n");
}

/// The app binary a build of the fixture leaves in `target`.
fn app_in(target: &Path) -> PathBuf {
    target.join("debug").join(mmrc::sys::fs::exe_name("app"))
}

/// Ask the daemon `pid` for one tidy pass now, through a test hook: SIGUSR1 on Unix, its
/// `tidy` event on Windows (made as it starts: waited for).
fn tidy_now(pid: mmrc::sys::Pid) {
    #[cfg(unix)]
    // SAFETY: a signal to the daemon this test started.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGUSR1) }, 0);
    #[cfg(windows)]
    {
        let deadline = Instant::now() + PATIENCE;
        while !mmrc::sys::set_event_of(pid, "tidy") {
            assert!(Instant::now() < deadline, "the daemon has no tidy event");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Hold an exclusive lock on `p` (`flock`, `LockFileEx`), as a building cargo does.
fn hold(p: &Path) -> std::fs::File {
    let f = std::fs::File::options().read(true).open(p).unwrap();
    mmrc::sys::flock(&f, mmrc::sys::LOCK_EX).unwrap();
    f
}

#[test]
fn prune_waits_for_cargo_lock() {
    let r = Rig::start("", &[("MMRC_TEST_UNIT_KEEP_MS", "1000")]);
    let Some(b) = two_builds(&r) else { return };
    std::thread::sleep(Duration::from_secs(2));
    let held = hold(&b.t.join("debug/.cargo-lock"));
    r.pass();
    assert!(b.old.iter().all(|d| d.is_dir()), "pruned under a held lock");
    assert_eq!(r.stat("tidy_skipped_locked"), 1);
    assert_eq!(r.stat("tidy_units_pruned"), 0);
    drop(held);
    r.pass_until("pruned once released", || {
        superseded(&b).iter().all(|d| !d.exists())
    });
    assert_eq!(r.stat("tidy_units_pruned"), 3);
}

/// The daemon dies with a prune's files moved into the trash. The
/// next daemon deletes that trash, puts nothing back, and the builds after are right.
#[test]
fn interrupted_prune_trash_deleted_not_restored() {
    let unit_keep = ("MMRC_TEST_UNIT_KEEP_MS", "1000");
    let mut r = Rig::start("", &[unit_keep, ("MMRC_TEST_PRUNE_EXIT", "1")]);
    let Some(b) = two_builds(&r) else { return };
    std::thread::sleep(Duration::from_secs(2));
    tidy_now(r.d.child.as_ref().unwrap().pid);
    let deadline = Instant::now() + PATIENCE;
    let c = r.d.child.as_mut().unwrap();
    while c.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the daemon never died mid-prune");
        std::thread::sleep(Duration::from_millis(50));
    }
    let trash = trash_left(&b.t);
    assert!(!trash.is_empty(), "no trash left by the cut-short prune");
    assert!(superseded(&b).iter().all(|d| !d.exists()), "not moved");
    r.restart(&[unit_keep]);
    let deadline = Instant::now() + PATIENCE;
    while !trash_left(&b.t).is_empty() {
        r.stat("tidy_passes");
        assert!(Instant::now() < deadline, "the trash was never deleted");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        superseded(&b).iter().all(|d| !d.exists()),
        "pruned files put back"
    );
    assert!(b.new.iter().all(|d| d.is_dir()), "a current unit went");
    // The current build is fresh, and the pruned one is rebuilt, right.
    let before = r.d.stats();
    r.cargo(&b.ws, &b.t, &["build", "-p", "app"]);
    assert_eq!(delta(&r.d.stats(), &before, "requests"), 0, "not fresh");
    assert_eq!(run_bin(&b.t, "app"), "7\n");
    r.cargo(&b.ws, &b.t, &["build", "-p", "app", "--features", "a/x"]);
    assert_eq!(run_bin(&b.t, "app"), "7\n");
}

/// `cargo check` and `cargo build` of the same crates, one after the other and
/// again: neither prunes the other's units.
#[test]
fn check_and_build_never_prune_each_other() {
    let r = Rig::start("", &[("MMRC_TEST_UNIT_KEEP_MS", "1000")]);
    let ws = feature_ws(&r.w.root);
    let t = r.w.target("t");
    let units = || -> BTreeSet<PathBuf> {
        unit_dirs(&t, "a")
            .into_iter()
            .chain(unit_dirs(&t, "app"))
            .collect()
    };
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    if !build_dir_layout(&t, "a") {
        return;
    }
    r.wait_start_pass();
    let built = units();
    r.cargo(&ws, &t, &["check", "-p", "app"]);
    let all = units();
    assert!(all.len() > built.len(), "check made no units of its own");
    for cmd in ["check", "build", "check", "build"] {
        std::thread::sleep(Duration::from_secs(2));
        r.pass();
        r.pass();
        let gone: Vec<&PathBuf> = all.iter().filter(|d| !d.exists()).collect();
        assert!(gone.is_empty(), "pruned before `cargo {cmd}`: {gone:?}");
        r.cargo(&ws, &t, &[cmd, "-p", "app"]);
    }
    assert_eq!(r.stat("tidy_units_pruned"), 0);
    assert_eq!(run_bin(&t, "app"), "7\n");
}

#[test]
fn unrecorded_units_never_pruned() {
    let r = Rig::start("", &[("MMRC_TEST_UNIT_KEEP_MS", "1000")]);
    let Some(b) = two_builds(&r) else { return };
    let d = b.t.join("debug");
    // Units mmrc never saw: classic layout files, and a build-dir layout unit.
    let fakes = [
        d.join("deps/libzzz-deadbeef.rlib"),
        d.join(".fingerprint/zzz-deadbeef/lib-zzz"),
        d.join("build/zzz/00000000deadbeef/out/libzzz-00000000deadbeef.rlib"),
    ];
    for f in &fakes {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, b"zzz").unwrap();
    }
    let sixty_days = Duration::from_secs(60 * 86_400);
    for f in &fakes {
        for p in f.ancestors().take_while(|p| *p != d) {
            age(p, sixty_days);
        }
    }
    std::thread::sleep(Duration::from_secs(2));
    r.pass_until("the superseded units pruned", || {
        superseded(&b).iter().all(|d| !d.exists())
    });
    r.pass();
    for f in &fakes {
        assert_eq!(std::fs::read(f).unwrap(), b"zzz", "{}", f.display());
    }
}

/// The fixture workspace as a git repository with a worktree `wt` beside it; returns both.
fn repo_with_worktree(r: &Rig) -> (PathBuf, PathBuf) {
    let ws = r.w.checkout("ws");
    git(&ws, &["init", "-q"]);
    git(&ws, &["add", "-A"]);
    git(&ws, &["commit", "-q", "-m", "fixture"]);
    let wt = r.w.root.join("wt");
    git(&ws, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    (ws, wt)
}

#[test]
fn removed_worktree_target_reclaimed_without_pressure() {
    let mut r = Rig::start("", &[("MMRC_TEST_GONE_IDLE_MS", "1000")]);
    let (ws, wt) = repo_with_worktree(&r);
    // Both target dirs outside their checkouts.
    let (tw, tmain) = (r.w.target("wt"), r.w.target("main"));
    r.cargo(&wt, &tw, &["build", "-p", "app"]);
    r.wait_start_pass();
    r.cargo(&ws, &tmain, &["build", "-p", "app"]);
    git(
        &ws,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    std::thread::sleep(Duration::from_secs(2));
    r.pass_until("the removed worktree's target dir reclaimed", || {
        !tw.exists()
    });
    assert!(app_in(&tmain).is_file(), "a live checkout's target went");
    assert_eq!(r.stat("tidy_dirs_reclaimed"), 1);
    // Its checkout present: kept until `stale_idle`, then reclaimed.
    // Stopped, not killed: the record of `tmain` must be on disk.
    r.d.stop();
    r.restart(&[("MMRC_TEST_STALE_IDLE_MS", "1000")]);
    std::thread::sleep(Duration::from_secs(2));
    r.pass_until("the idle target dir reclaimed", || !tmain.exists());
    assert!(ws.join("Cargo.toml").is_file(), "the checkout was touched");
    assert_eq!(
        r.stat("janitor_reclaimed_dirs"),
        0,
        "reclaimed as under pressure"
    );
    let why: Vec<(String, String)> = r
        .events()
        .iter()
        .map(|e| {
            (
                e["dir"].as_str().unwrap().into(),
                e["why"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        why,
        [
            (tw.display().to_string(), "worktree gone".to_string()),
            (tmain.display().to_string(), "idle".to_string()),
        ]
    );
}

/// `janitor = false` keeps whole target dirs, tidying or not (removed worktree, idle
/// past `stale_idle`).
#[test]
fn janitor_off_keeps_target_dirs() {
    let r = Rig::start(
        "janitor = false\n",
        &[
            ("MMRC_TEST_GONE_IDLE_MS", "1000"),
            ("MMRC_TEST_STALE_IDLE_MS", "1000"),
        ],
    );
    let (ws, wt) = repo_with_worktree(&r);
    let (tw, tmain) = (r.w.target("wt"), r.w.target("main"));
    r.cargo(&wt, &tw, &["build", "-p", "app"]);
    r.wait_start_pass();
    r.cargo(&ws, &tmain, &["build", "-p", "app"]);
    git(
        &ws,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    std::thread::sleep(Duration::from_secs(2));
    r.pass();
    r.pass();
    assert!(app_in(&tw).is_file(), "a removed worktree's target went");
    assert!(app_in(&tmain).is_file(), "an idle target dir went");
    assert_eq!(r.stat("tidy_dirs_reclaimed"), 0);
    assert_eq!(r.stat("janitor_reclaimed_dirs"), 0);
}

#[test]
fn tidy_off_keeps_everything() {
    let r = Rig::start(
        "tidy = false\n",
        &[
            ("MMRC_TEST_UNIT_KEEP_MS", "1000"),
            ("MMRC_TEST_GONE_IDLE_MS", "1000"),
            ("MMRC_TEST_STALE_IDLE_MS", "1000"),
        ],
    );
    // Superseded units, in a target dir idle past `stale_idle`.
    let Some(b) = two_builds(&r) else { return };
    // A removed worktree's target dir.
    let (ws, wt) = repo_with_worktree(&r);
    let tw = r.w.target("wt");
    r.cargo(&wt, &tw, &["build", "-p", "app"]);
    git(
        &ws,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    std::thread::sleep(Duration::from_secs(2));
    r.pass();
    r.pass();
    assert!(b.old.iter().all(|d| d.is_dir()), "a superseded unit went");
    assert!(app_in(&b.t).is_file(), "an idle target dir went");
    assert!(app_in(&tw).is_file(), "a removed worktree's target went");
    for c in [
        "tidy_units_pruned",
        "tidy_dirs_reclaimed",
        "tidy_bytes",
        "tidy_toolchains_removed",
        "janitor_reclaimed_dirs",
    ] {
        assert_eq!(r.stat(c), 0, "{c}");
    }
    assert!(r.events().is_empty());
}

/// [`fake_rustup`] as a program, for Windows: its log and host are constants put in front.
#[cfg(windows)]
const FAKE_RUSTUP: &str = r#"
use std::io::Write;
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(LOG).unwrap();
    f.write_all(format!("{}\n", a.join(" ")).as_bytes()).unwrap();
    let arg = |i: usize| a.get(i).map_or("", String::as_str);
    let ok = match arg(0) {
        "default" => {
            println!("0.0.3-{HOST} (default)");
            true
        }
        "override" if arg(1) == "list" => {
            print!("/some/project\t0.0.2-{HOST}\n");
            true
        }
        "toolchain" => arg(1) == "uninstall" || arg(1) == "list",
        _ => false,
    };
    std::process::exit(if ok { 0 } else { 1 });
}
"#;

/// A fake `rustup` at `<dir>/rustup` that appends its arguments to `<dir>/rustup.log`: the
/// default is `0.0.3`, `0.0.2` is a directory override, and `toolchain uninstall` succeeds.
fn fake_rustup(dir: &Path, host: &str) {
    std::fs::create_dir_all(dir).unwrap();
    #[cfg(unix)]
    common::loopback::write_script(
        &dir.join("rustup"),
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
case "$1" in
default) echo "0.0.3-{host} (default)" ;;
override) [ "$2" = list ] && printf '/some/project\t0.0.2-{host}\n' ;;
toolchain) [ "$2" = uninstall ] || [ "$2" = list ] ;;
*) exit 1 ;;
esac
"#,
            log = dir.join("rustup.log").display(),
        ),
    );
    #[cfg(windows)]
    common::program::build(
        &[("LOG", &dir.join("rustup.log")), ("HOST", &host)],
        FAKE_RUSTUP,
        &dir.join("rustup.exe"),
    );
}

/// A daemon with a configured peer that reports its toolchains (this machine's own rustc's
/// release), a fake `rustup` on its `PATH`, and a rustup home holding the toolchains mmrc
/// recorded installing 60 days ago: an unused one (`0.0.1`), the default (`0.0.3`), an
/// override (`0.0.2`) and the peer's. The user's own (`0.0.0`) is in no record. Releases
/// `0.0.*` are no real rustc's, so none is ever the peer's.
struct Toolchains {
    r: Rig,
    bin: PathBuf,
    installed: PathBuf,
    host: String,
    release: String,
    rustup_home: PathBuf,
    _peer: mmrc::spawn::LongChild,
    _pw: PeerWorld,
}

impl Toolchains {
    fn start() -> Toolchains {
        let host = mmrc::remote::server::host_triple();
        let pw = PeerWorld::new();
        let p = pw.peer("b", "");
        let release = {
            let o = ok(Command::new("rustc").arg("-vV"), "rustc -vV");
            let vv = text(&o.stdout);
            vv.lines()
                .find_map(|l| l.strip_prefix("release: "))
                .unwrap()
                .to_string()
        };
        let w = World::new();
        let dir = w.rf_dir("rf");
        PeerWorld::one_farm(&[(&dir, "rf"), (&p.join("state"), "b")]);
        let peer = pw.start_daemon(&p, &[]);
        PeerWorld::introduce(
            &dir,
            &PeerWorld::key_of(&p.join("state")),
            PeerWorld::address(&p.join("state")),
        );
        let bin = w.root.join("bin");
        fake_rustup(&bin, &host);
        write_config_in(&dir, "farm_port = 0\n");
        let rustup_home = w.root.join("rustup-home");
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(60 * 86_400);
        let mut recorded = String::new();
        for v in ["0.0.1", "0.0.3", "0.0.2", &release] {
            let name = format!("{v}-{host}");
            std::fs::create_dir_all(rustup_home.join("toolchains").join(&name).join("bin"))
                .unwrap();
            recorded.push_str(&format!(
                "{}\n",
                mmrc::daemon::janitor::installed_line(&name, long_ago)
            ));
        }
        let installed = dir.join(mmrc::daemon::janitor::INSTALLED_TOOLCHAINS);
        std::fs::write(&installed, recorded).unwrap();
        let path = std::env::join_paths(
            std::iter::once(bin.clone())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let free = w.root.join("free-bytes");
        std::fs::write(&free, (1u64 << 50).to_string()).unwrap();
        let env: Vec<(&str, &OsStr)> = vec![
            ("PATH", path.as_os_str()),
            ("RUSTUP_HOME", rustup_home.as_os_str()),
            ("MMRC_TEST_HOST", OsStr::new("rf")),
            ("MMRC_TEST_TOOLCHAIN_KEEP_MS", OsStr::new("1000")),
            ("MMRC_TEST_FREE_BYTES", free.as_os_str()),
        ];
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
        let r = Rig { w, d };
        // The peer has reported its toolchains.
        let deadline = Instant::now() + PATIENCE;
        while !status_json(&dir).is_some_and(|s| !s["peers"][0]["node"].is_null()) {
            assert!(Instant::now() < deadline, "the peer never connected");
            std::thread::sleep(Duration::from_millis(50));
        }
        Toolchains {
            r,
            bin,
            installed,
            host,
            release,
            rustup_home,
            _peer: peer,
            _pw: pw,
        }
    }

    /// The `rustup toolchain uninstall` calls so far.
    fn uninstalls(&self) -> Vec<String> {
        std::fs::read_to_string(self.bin.join("rustup.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("toolchain uninstall"))
            .map(str::to_string)
            .collect()
    }

    /// Stopped, so it ends its links.
    fn stop(self) {
        let mut d = self.r.d;
        d.stop();
    }
}

#[test]
fn only_mmrc_installed_toolchains_removed() {
    let tc = Toolchains::start();
    tc.r.pass();
    let host = &tc.host;
    assert_eq!(
        tc.uninstalls(),
        [format!("toolchain uninstall 0.0.1-{host}")],
    );
    assert_eq!(tc.r.stat("tidy_toolchains_removed"), 1);
    let left = std::fs::read_to_string(&tc.installed).unwrap();
    assert!(!left.contains("0.0.1"), "{left}");
    for v in ["0.0.2", "0.0.3", tc.release.as_str()] {
        assert!(
            left.contains(&format!("{v}-{host}")),
            "{v} forgotten: {left}"
        );
    }
    tc.stop();
}

/// A live process in the unused toolchain's dir keeps it; once gone, the next pass
/// uninstalls it.
#[test]
fn toolchain_in_use_is_kept() {
    let tc = Toolchains::start();
    let dir = tc
        .rustup_home
        .join("toolchains")
        .join(format!("0.0.1-{}", tc.host));
    let mut user = common::program::sleep_command()
        .arg("120")
        .current_dir(dir.join("bin"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tc.r.pass();
    tc.r.pass();
    assert_eq!(tc.uninstalls(), Vec::<String>::new(), "uninstalled in use");
    assert_eq!(tc.r.stat("tidy_toolchains_removed"), 0);
    assert!(
        std::fs::read_to_string(&tc.installed)
            .unwrap()
            .contains("0.0.1")
    );
    let _ = user.kill();
    let _ = user.wait();
    tc.r.pass();
    assert_eq!(
        tc.uninstalls(),
        [format!("toolchain uninstall 0.0.1-{}", tc.host)],
    );
    tc.stop();
}

#[test]
fn status_reports_storage() {
    let r = Rig::start(
        "",
        &[
            ("MMRC_TEST_TIDY_EVERY_MS", "300"),
            ("MMRC_TEST_STALE_IDLE_MS", "1000"),
        ],
    );
    let ws = r.w.checkout("ws");
    let t = r.w.target("t");
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    // The watchdog's passes reclaim it once idle.
    let deadline = Instant::now() + PATIENCE;
    while t.exists() || r.stat("tidy_dirs_reclaimed") < 1 {
        assert!(Instant::now() < deadline, "the timer never tidied");
        std::thread::sleep(Duration::from_millis(100));
    }
    let s = status_json(&r.d.dir).expect("status");
    let st = &s["storage"];
    assert_eq!(st["auto"], true, "{st}");
    assert!(st["cache_budget"].as_u64().unwrap() > 0, "{st}");
    assert_eq!(st["free_bytes"], 1u64 << 50, "{st}");
    assert_eq!(st["week_dirs"], 1, "{st}");
    assert!(st["week_bytes"].as_u64().unwrap() > 0, "{st}");
    assert_eq!(st["tidy"], true, "{st}");
    let o = ok(&mut rf(&r.d.dir, &["status"]), "mmrc status");
    let text = text(&o.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("storage "))
        .unwrap_or_else(|| panic!("no storage line: {text}"));
    assert!(
        line.contains("(auto)") && line.contains("this week (1 dirs"),
        "{line}"
    );
}

/// A storage folder as `mmrc setup --storage` makes it in `root`: the chosen folder (by its
/// real path) and mmrc's folder in it.
fn storage_folder(root: &Path) -> (PathBuf, PathBuf) {
    let chosen = root.join("drive");
    std::fs::create_dir_all(&chosen).unwrap();
    let chosen = mmrc::sys::fs::simplified(&chosen.canonicalize().unwrap());
    let storage = mmrc::storage::owned_in(&chosen);
    mmrc::storage::make_owned(&storage).unwrap();
    mmrc::storage::mark_ready(&storage).unwrap();
    (chosen, storage)
}

/// The config of a daemon whose storage folder is in `chosen`.
fn storage_config(chosen: &Path) -> String {
    format!(
        "storage = {}\n",
        toml_edit::Value::from(chosen.display().to_string())
    )
}

/// A build dir `<storage>/build/<a>/<b>` as cargo makes one: marked, with its lock file.
fn fake_workspace(storage: &Path, a: &str, b: &str) -> PathBuf {
    let ws = storage.join("build").join(a).join(b);
    std::fs::create_dir_all(ws.join("debug/build")).unwrap();
    std::fs::write(
        ws.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    std::fs::write(ws.join("debug/.cargo-build-lock"), "").unwrap();
    ws
}

const MIB: u64 = 1 << 20;

/// A unit dir of cargo's build-dir layout in `ws`'s `debug` profile holding a MiB:
/// `debug/build/<pkg>/<hash>/{fingerprint/lib-<pkg>,out/lib<pkg>-<hash>.rlib}`.
fn fake_unit(ws: &Path, pkg: &str, hash: &str) -> PathBuf {
    let d = ws.join("debug/build").join(pkg).join(hash);
    std::fs::create_dir_all(d.join("fingerprint")).unwrap();
    std::fs::create_dir_all(d.join("out")).unwrap();
    std::fs::write(d.join("fingerprint").join(format!("lib-{pkg}")), hash).unwrap();
    std::fs::write(
        d.join("out").join(format!("lib{pkg}-{hash}.rlib")),
        vec![7u8; MIB as usize],
    )
    .unwrap();
    d
}

/// A unit a daemon recorded: (package, hash, build, inputs (package, hash), how long ago).
type Unit<'a> = (&'a str, &'a str, u64, &'a [(&'a str, &'a str)], Duration);

/// Record in state dir `dir` what a daemon that served them saves at exit: target dir `ws`
/// (built from `checkout`), and units `units` of its `debug` profile (`lib <pkg>`, `bin app`).
fn record(dir: &Path, ws: &Path, checkout: Option<&Path>, units: &[Unit]) {
    use mmrc::daemon::janitor::{TARGETS_FILE, Targets};
    let targets = Targets::open(&dir.join(TARGETS_FILE));
    targets.seen(ws, checkout);
    targets.save_at_exit();
    record_units(dir, ws, units);
}

/// Record in state dir `dir` units `units` of `ws`'s `debug` profile, as [`record`] does,
/// and no target dir.
fn record_units(dir: &Path, ws: &Path, units: &[Unit]) {
    use mmrc::daemon::tidy::{UNITS_FILE, UnitId, Units};
    let profile: std::sync::Arc<Path> = ws.join("debug").into();
    let id = |pkg: &str, hash: &str| UnitId {
        profile_dir: profile.clone(),
        name: pkg.to_string(),
        hash: hash.to_string(),
    };
    let kind = |pkg: &str| match pkg {
        "app" => "bin app".to_string(),
        p => format!("lib {p}"),
    };
    let recorded = Units::open(&dir.join(UNITS_FILE));
    let now = std::time::SystemTime::now();
    for (pkg, hash, build, inputs, ago) in units {
        let inputs = (inputs.iter()).map(|(p, h)| (id(p, h), kind(p))).collect();
        recorded.seen(id(pkg, hash), &kind(pkg), inputs, *build, now - *ago);
        // Each by the same command, a build of the package.
        let target = 100 + pkg.bytes().map(u64::from).sum::<u64>();
        recorded.asked_for(&id(pkg, hash), target, 7, *build, now - *ago);
    }
    recorded.save_at_exit();
}

const HOUR: Duration = Duration::from_secs(3600);

/// Two builds of a workspace's `core` and `app`: the first's units superseded by the
/// second's. Returns the first build's unit dirs and the second's.
fn superseded_tree(dir: &Path, ws: &Path, checkout: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (c1, c2, a1, a2) = (
        "00000000000000c1",
        "00000000000000c2",
        "00000000000000a1",
        "00000000000000a2",
    );
    let old = vec![fake_unit(ws, "core", c1), fake_unit(ws, "app", a1)];
    let new = vec![fake_unit(ws, "core", c2), fake_unit(ws, "app", a2)];
    record(
        dir,
        ws,
        Some(checkout),
        &[
            ("core", c1, 1, &[], 6 * HOUR),
            ("app", a1, 1, &[("core", c1)], 6 * HOUR),
            ("core", c2, 2, &[], 3 * HOUR),
            ("app", a2, 2, &[("core", c2)], 3 * HOUR),
        ],
    );
    (old, new)
}

/// In cargo's build-dir layout in the storage folder, a pass within the budget prunes
/// nothing; over it, the superseded units go and the current build's stay.
#[test]
fn over_budget_superseded_units_pruned_current_kept() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    let huge = (1u64 << 50).to_string();
    let mut r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &huge),
        ],
    );
    r.wait_budget(1);
    r.pass();
    assert!(
        old.iter().chain(&new).all(|d| d.is_dir()),
        "pruned within budget"
    );
    assert_eq!(r.stat("budget_units_pruned"), 0);
    let u = r.usage();
    assert_eq!(u["workspaces"], 1, "{u}");
    assert!(u["build"].as_u64().unwrap() >= 4 * MIB, "{u}");
    assert_eq!(u["budget"].as_u64().unwrap(), 1u64 << 50, "{u}");
    // Over budget: the first build's units go, the second's stay.
    let budget = (3 * MIB + MIB / 2).to_string();
    r.restart(&[
        ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
        ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
        ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget),
    ]);
    r.until("the superseded units pruned", || {
        old.iter().all(|d| !d.exists())
    });
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
    let events = r.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["why"], "superseded units");
    assert_eq!(events[0]["units"], 2);
    assert_eq!(events[0]["dir"], ws.to_str().unwrap());
    let u = r.usage();
    let total =
        u["store"].as_u64().unwrap() + u["pools"].as_u64().unwrap() + u["build"].as_u64().unwrap();
    assert!(total <= 3 * MIB + MIB / 2, "{u}");
    // Under budget again: the current units stay, pass after pass.
    r.pass();
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
}

/// Older builds go from the storage folder whatever the budget: superseded units no build used
/// lately, not the current build's. With `tidy = false` they stay.
#[test]
fn older_builds_go_whatever_the_budget() {
    for tidy in [true, false] {
        let w = World::new();
        let (chosen, storage) = storage_folder(&w.root);
        let dir = w.rf_dir("rf");
        let ws = fake_workspace(&storage, "aa", "0123456789abcd");
        let co = w.root.join("co");
        std::fs::create_dir_all(&co).unwrap();
        let (old, new) = superseded_tree(&dir, &ws, &co);
        let budget = (1000 * MIB).to_string();
        let r = Rig::start_in(
            w,
            &format!("{}tidy = {tidy}\n", storage_config(&chosen)),
            &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget)],
        );
        r.wait_budget(1);
        r.pass();
        assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
        if !tidy {
            assert!(old.iter().all(|d| d.is_dir()), "pruned with tidy off");
            continue;
        }
        r.until("the older units pruned", || old.iter().all(|d| !d.exists()));
        assert_eq!(r.events()[0]["why"], "units a newer build replaced");
    }
}

/// What a new build replaces goes from its target dir as soon as the build has ended, with no
/// pass asked for, and the same command again compiles nothing. What other commands built stays,
/// so that they compile nothing either: other features, a check, another profile.
#[test]
fn a_replaced_build_goes_at_once_and_nothing_is_built_again() {
    let r = Rig::start("", &[]);
    let ws = feature_ws(&r.w.root);
    let t = r.w.target("t");
    let commands: [&[&str]; 4] = [
        &["build", "--workspace"],
        &["build", "-p", "app", "--features", "a/x"],
        &["check", "--workspace"],
        &["test", "--workspace", "--no-run"],
    ];
    let units = || -> BTreeSet<PathBuf> {
        let all = unit_dirs(&t, "a").into_iter().chain(unit_dirs(&t, "app"));
        // Cargo makes an empty dir, with no fingerprint, for a unit it never compiles.
        all.filter(|d| !build_script_compile(d) && d.join("fingerprint").is_dir())
            .collect()
    };
    let build_all = || commands.iter().for_each(|c| r.cargo(&ws, &t, c));
    // Each command again asks mmrc for nothing: all is fresh.
    let nothing_to_build = |when: &str| {
        for c in commands {
            let before = r.stat("requests");
            r.cargo(&ws, &t, c);
            assert_eq!(r.stat("requests"), before, "{when}: {c:?} compiled");
        }
    };
    build_all();
    if !build_dir_layout(&t, "a") {
        return;
    }
    r.wait_start_pass();
    let old = units();
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(units(), old, "nothing was replaced");
    nothing_to_build("before");
    // Every unit of both packages is another one from here on.
    for p in ["a", "app"] {
        let f = ws.join(p).join("Cargo.toml");
        let text = std::fs::read_to_string(&f).unwrap();
        std::fs::write(&f, text.replace("0.1.0", "0.2.0")).unwrap();
    }
    let passes = (r.stat("tidy_passes"), r.stat("budget_passes"));
    build_all();
    let deadline = Instant::now() + PATIENCE;
    while old.iter().any(|d| d.exists()) {
        let left: Vec<_> = old.iter().filter(|d| d.exists()).collect();
        assert!(Instant::now() < deadline, "never went: {left:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!((r.stat("tidy_passes"), r.stat("budget_passes")), passes);
    assert!(!units().is_empty());
    nothing_to_build("after");
    assert!(
        r.events()
            .iter()
            .all(|e| e["why"] == "units a newer build replaced")
    );
}

/// Where only the program itself is built again, what its dependencies' build scripts were built
/// from stays while what no build used lately goes: the next build compiles nothing.
#[test]
fn what_a_build_script_was_built_from_stays_while_its_run_is_used() {
    let budget = (1000 * MIB).to_string();
    let env = [
        ("MMRC_TEST_UNUSED_KEEP_MS", "1000"),
        ("MMRC_TEST_STORAGE_BUDGET_BYTES", budget.as_str()),
    ];
    let r = Rig::start("", &env);
    let ws = feature_ws(&r.w.root);
    let t = r.w.target("t");
    let write = |rel: &str, text: &str| {
        let p = ws.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let edit = |rel: &str, from: &str, to: &str| {
        let text = std::fs::read_to_string(ws.join(rel)).unwrap();
        assert!(text.contains(from), "{rel}: {text}");
        write(rel, &text.replace(from, to));
    };
    // `a`'s build script needs `helper`; nothing needs `once`, a program built once.
    edit("Cargo.toml", "\"app\"", "\"app\", \"helper\", \"once\"");
    for (name, file, text) in [
        ("helper", "lib.rs", "pub fn seven() -> u32 { 7 }\n"),
        ("once", "main.rs", "fn main() { println!(\"once\"); }\n"),
    ] {
        let manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        write(&format!("{name}/Cargo.toml"), &manifest);
        write(&format!("{name}/src/{file}"), text);
    }
    edit(
        "a/Cargo.toml",
        "[features]",
        "[build-dependencies]\nhelper = { path = \"../helper\" }\n\n[features]",
    );
    edit(
        "a/build.rs",
        "fn main() {",
        "fn main() {\n    helper::seven();",
    );
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    r.cargo(&ws, &t, &["build", "-p", "once"]);
    if !build_dir_layout(&t, "a") {
        return;
    }
    let once = unit_dirs(&t, "once");
    std::thread::sleep(Duration::from_secs(2));
    edit("app/src/main.rs", "a::v()", "a::v() + 1");
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    r.until("the program built once pruned", || {
        once.iter().all(|d| !d.exists())
    });
    assert_eq!(r.events()[0]["why"], "older or unused units");
    let before = r.stat("requests");
    r.cargo(&ws, &t, &["build", "-p", "app"]);
    assert_eq!(r.stat("requests"), before, "compiled again");
    assert_eq!(run_bin(&t, "app"), "8\n");
}

/// With nothing free on the drive a build still ends, its compiles one at a time, and `status`
/// says why it is slow, in words and as a problem, until there is room again.
#[test]
fn a_build_ends_on_a_full_drive_and_status_says_why_it_is_slow() {
    let r = Rig::start("", &[]);
    let low = || {
        let s = status_json(&r.d.dir).expect("status");
        s["storage"]["drive_low"].as_str().map(String::from)
    };
    let wait = |full: bool| {
        let deadline = Instant::now() + PATIENCE;
        while low().is_some() != full {
            assert!(Instant::now() < deadline, "never: full {full}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    assert_eq!(low(), None);
    let free = r.w.root.join("free-bytes");
    std::fs::write(&free, "0").unwrap();
    wait(true);
    assert!(low().unwrap().contains("only 1 compile runs at once"));
    let deadline = Instant::now() + PATIENCE;
    loop {
        let o = ok(&mut rf(&r.d.dir, &["status"]), "mmrc status");
        let text = text(&o.stdout);
        let said = |l: &str| l.starts_with("problem ") && l.contains("only 1 compile runs");
        if text.lines().any(said) {
            break;
        }
        assert!(Instant::now() < deadline, "no problem line: {text}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let ws = feature_ws(&r.w.root);
    let target = r.w.root.join("t");
    r.cargo(&ws, &target, &["build", "--workspace"]);
    assert!(app_in(&target).is_file());
    std::fs::write(&free, (1u64 << 50).to_string()).unwrap();
    wait(false);
}

/// Older builds go from a target dir outside the storage folder too, and with no such folder at
/// all; a dir no daemon recorded stays as it is.
#[test]
fn older_builds_go_from_target_dirs_elsewhere() {
    for folder in [true, false] {
        let w = World::new();
        let (chosen, _) = storage_folder(&w.root);
        let dir = w.rf_dir("rf");
        let elsewhere = w.root.join("elsewhere");
        let ws = fake_workspace(&elsewhere, "aa", "used");
        let unknown = fake_workspace(&elsewhere, "aa", "unknown");
        let theirs = [
            fake_unit(&unknown, "core", "00000000000000c1"),
            fake_unit(&unknown, "core", "00000000000000c2"),
        ];
        let co = w.root.join("co");
        std::fs::create_dir_all(&co).unwrap();
        let (old, new) = superseded_tree(&dir, &ws, &co);
        let budget = (100 * MIB).to_string();
        let config = if folder {
            storage_config(&chosen)
        } else {
            String::new()
        };
        let r = Rig::start_in(w, &config, &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget)]);
        r.until("the older units pruned", || old.iter().all(|d| !d.exists()));
        assert_eq!(r.events()[0]["why"], "units a newer build replaced");
        assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
        assert!(theirs.iter().all(|d| d.is_dir()), "an unrecorded dir");
    }
}

/// A target dir outside the storage folder whose checkout is gone goes with the first budget
/// pass, not only with the daily tidy pass. Kept: one whose checkout is there, one in use, one
/// that holds a file cargo did not make, and one no daemon recorded.
#[test]
fn target_dirs_elsewhere_go_with_their_checkout() {
    let w = World::new();
    let (chosen, _) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let elsewhere = w.root.join("elsewhere");
    let there = w.root.join("co");
    std::fs::create_dir_all(&there).unwrap();
    let make = |name: &str, recorded: bool| {
        let ws = fake_workspace(&elsewhere, "aa", name);
        fake_unit(&ws, "core", "00000000000000c1");
        fake_unit(&ws, "app", "00000000000000a1");
        let co = w.root.join(format!("co-{name}"));
        std::fs::create_dir_all(&co).unwrap();
        if recorded {
            let co = if name == "live" { &there } else { &co };
            record(&dir, &ws, Some(co), &[]);
        }
        std::fs::remove_dir(&co).unwrap();
        ws
    };
    let gone = make("gone", true);
    let live = make("live", true);
    let busy = make("busy", true);
    let mixed = make("mixed", true);
    let unknown = make("unknown", false);
    std::fs::write(mixed.join("notes.txt"), "mine").unwrap();
    let lock = hold(&busy.join("debug/.cargo-build-lock"));
    let budget = (100 * MIB).to_string();
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget),
            ("MMRC_TEST_GONE_IDLE_MS", "0"),
        ],
    );
    r.wait_budget(1);
    let deadline = Instant::now() + PATIENCE;
    while gone.exists() {
        assert!(Instant::now() < deadline, "never reclaimed");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.stat("tidy_passes"), 0, "a tidy pass did it");
    for d in [&live, &busy, &mixed, &unknown] {
        assert!(d.join("debug/build/core").is_dir(), "{}", d.display());
    }
    assert_eq!(r.events()[0]["why"], "worktree gone");
    drop(lock);
}

/// Target dirs elsewhere on the storage folder's drive count toward its budget: over it, their
/// superseded units go; what is left stays, however far over the budget, while the drive has
/// room.
#[test]
fn target_dirs_elsewhere_count_toward_the_budget() {
    let w = World::new();
    let (chosen, _) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&w.root.join("elsewhere"), "aa", "used");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &MIB.to_string()),
        ],
    );
    r.until("the superseded units pruned", || {
        old.iter().all(|d| !d.exists())
    });
    let before = r.stat("budget_passes");
    r.pass();
    r.wait_budget(before + 1);
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
    let u = r.usage();
    assert_eq!(
        (&u["outside_dirs"], &u["workspaces"]),
        (&1.into(), &0.into())
    );
    let outside = u["outside"].as_u64().unwrap();
    assert!((2 * MIB..4 * MIB).contains(&outside), "{u}");
}

/// Still over budget with nothing superseded, units no recent build used go, with what only they
/// were built from: a program built once is superseded by nothing. The newest build's stay.
#[test]
fn over_budget_units_no_recent_build_used_go() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (once, dep, core, app) = (
        "00000000000000b1",
        "00000000000000b2",
        "00000000000000c2",
        "00000000000000a2",
    );
    let old = [fake_unit(&ws, "once", once), fake_unit(&ws, "dep", dep)];
    let new = [fake_unit(&ws, "core", core), fake_unit(&ws, "app", app)];
    record(
        &dir,
        &ws,
        Some(&co),
        &[
            ("dep", dep, 1, &[], 6 * HOUR),
            ("once", once, 1, &[("dep", dep)], 6 * HOUR),
            ("core", core, 2, &[], 3 * HOUR),
            ("app", app, 2, &[("core", core)], 3 * HOUR),
        ],
    );
    let budget = MIB.to_string();
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget),
        ],
    );
    r.until("the unused units pruned", || {
        old.iter().all(|d| !d.exists())
    });
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
    let events = r.events();
    assert_eq!(events[0]["why"], "units no recent build used", "{events:?}");
    assert_eq!(events[0]["units"], 2);
}

/// On a nearly full drive units no recent build used go whatever the budget, before anything is
/// measured; the newest build's stay.
#[test]
fn units_no_recent_build_used_go_from_a_nearly_full_drive() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (once, app) = ("00000000000000b1", "00000000000000a2");
    let old = fake_unit(&ws, "once", once);
    let new = fake_unit(&ws, "app", app);
    std::fs::write(old.join("out/data"), vec![7u8; 2 * MIB as usize]).unwrap();
    record(
        &dir,
        &ws,
        Some(&co),
        &[
            ("once", once, 1, &[], 6 * HOUR),
            ("app", app, 2, &[], 3 * HOUR),
        ],
    );
    let budget = (10_000 * MIB).to_string();
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget),
            ("MMRC_TEST_FREE_BYTES", "0"),
        ],
    );
    r.until("the unused unit pruned", || !old.exists());
    r.wait_budget(1);
    assert!(new.is_dir(), "the current unit went");
    let events = r.events();
    assert_eq!(events[0]["why"], "units no recent build used", "{events:?}");
}

/// Over budget, superseded units that hold next to nothing stay: pruning them would walk and lock
/// the workspace for a few KB.
#[test]
fn over_budget_units_that_hold_next_to_nothing_stay() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    std::fs::write(new[1].join("out/data"), vec![7u8; 200 * MIB as usize]).unwrap();
    let small = |d: &PathBuf| {
        for f in std::fs::read_dir(d.join("out")).unwrap().flatten() {
            std::fs::write(f.path(), "x").unwrap();
        }
    };
    old.iter().for_each(small);
    let held: u64 = old.iter().map(|d| allocated_bytes(d)).sum();
    let budget = 199 * MIB;
    assert!(held < mmrc::daemon::budget::prune_least(budget), "{held}");
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget.to_string()),
        ],
    );
    r.wait_budget(1);
    r.pass();
    assert!(old.iter().chain(&new).all(|d| d.is_dir()), "a unit went");
    assert_eq!(r.stat("budget_units_pruned"), 0);
    assert!(r.events().is_empty());
}

/// A pruned output whose uplifted hard link stays in the workspace frees nothing: the pass that
/// prunes it reports what the folder still holds, as a fresh measure finds it.
#[test]
fn a_pruned_output_with_a_link_left_still_counts() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    let out = old[1].join("out/libapp-00000000000000a1.rlib");
    std::fs::hard_link(&out, ws.join("debug/app")).unwrap();
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[(
            "MMRC_TEST_STORAGE_BUDGET_BYTES",
            &(3 * MIB + MIB / 2).to_string(),
        )],
    );
    // The first pass prunes, and no other is asked for: a later one would measure again.
    r.wait_budget(1);
    r.until("the superseded units pruned", || {
        old.iter().all(|d| !d.exists())
    });
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
    let u = r.usage();
    assert_eq!(u["build"].as_u64().unwrap(), fresh_measure(&storage), "{u}");
}

/// `storage_share` sizes the folder's budget from its drive and an edit to it is followed by
/// the next pass, while `cache_size_gb` caps the store under a budget that leaves it more.
#[test]
fn storage_share_sizes_the_budget_and_cache_size_caps_the_store() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let config = |share: u64| {
        format!(
            "{}storage_share = {share}\ncache_size_gb = 1\n",
            storage_config(&chosen)
        )
    };
    let r = Rig::start_in(w, &config(70), &[]);
    r.wait_budget(1);
    let drive = mmrc::store::volume_bytes(&storage).expect("the drive's size");
    let u = r.usage();
    assert_eq!(u["auto"], true, "{u}");
    assert_eq!(u["share"], 70, "{u}");
    assert_eq!(u["drive"], drive, "{u}");
    assert_eq!(u["budget"], drive / 100 * 70, "{u}");
    assert_eq!(u["store_cap"], 1u64 << 30, "{u}");
    let o = ok(&mut rf(&r.d.dir, &["status"]), "mmrc status");
    let text = text(&o.stdout);
    // GB on macOS, GiB elsewhere, as each system's own tools count.
    assert!(text.contains("B (70% of drive): store "), "{text}");
    std::fs::write(r.w.root.join("config.toml"), config(60)).unwrap();
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while r.usage()["share"] != 60 {
        assert!(Instant::now() < deadline, "the edit was never followed");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(r.usage()["budget"], drive / 100 * 60);
}

/// Over budget, a workspace not built for a month goes whole before any superseded unit is
/// pruned, its own included, and the workspace built two hours ago stays.
#[test]
fn over_budget_idle_workspace_reclaimed_before_pruning() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let month = 30 * 24 * HOUR;
    let (c1, c2, a1, a2) = (
        "00000000000000c1",
        "00000000000000c2",
        "00000000000000a1",
        "00000000000000a2",
    );
    let old_ws = fake_workspace(&storage, "aa", "00000000000001");
    fake_unit(&old_ws, "core", c1);
    fake_unit(&old_ws, "app", a1);
    fake_unit(&old_ws, "core", c2);
    fake_unit(&old_ws, "app", a2);
    record_units(
        &dir,
        &old_ws,
        &[
            ("core", c1, 1, &[], month + HOUR),
            ("app", a1, 1, &[("core", c1)], month + HOUR),
            ("core", c2, 2, &[], month),
            ("app", a2, 2, &[("core", c2)], month),
        ],
    );
    age_tree(&old_ws, month);
    let recent = fake_workspace(&storage, "bb", "00000000000002");
    fake_unit(&recent, "core", "00000000000000b1");
    age_tree(&recent, 2 * HOUR);
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_OLDER_KEEP_MS", NEVER),
            ("MMRC_TEST_UNUSED_KEEP_MS", NEVER),
            (
                "MMRC_TEST_STORAGE_BUDGET_BYTES",
                &(4 * MIB + MIB / 2).to_string(),
            ),
        ],
    );
    r.until("the old workspace reclaimed", || !old_ws.exists());
    assert!(recent.is_dir(), "the workspace built lately went");
    let why: Vec<(String, String)> = r
        .events()
        .iter()
        .map(|e| {
            (
                e["dir"].as_str().unwrap().into(),
                e["why"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(why, [(old_ws.display().to_string(), "idle".to_string())]);
    assert_eq!(r.stat("budget_units_pruned"), 0);
}

/// Over budget, a workspace idle for hours only loses its superseded units, not all it holds,
/// when they are enough.
#[test]
fn over_budget_workspace_idle_for_hours_pruned_first() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "00000000000001");
    let old = [("core", "00000000000000c1"), ("app", "00000000000000a1")];
    let new = [("core", "00000000000000c2"), ("app", "00000000000000a2")];
    let dirs = |of: &[(&str, &str)]| -> Vec<PathBuf> {
        (of.iter()).map(|(p, h)| fake_unit(&ws, p, h)).collect()
    };
    let (old_dirs, new_dirs) = (dirs(&old), dirs(&new));
    record_units(
        &dir,
        &ws,
        &[
            ("core", old[0].1, 1, &[], 6 * HOUR),
            ("app", old[1].1, 1, &[("core", old[0].1)], 6 * HOUR),
            ("core", new[0].1, 2, &[], 5 * HOUR),
            ("app", new[1].1, 2, &[("core", new[0].1)], 5 * HOUR),
        ],
    );
    age_tree(&ws, 5 * HOUR);
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &(3 * MIB).to_string())],
    );
    r.until("the superseded units pruned", || {
        old_dirs.iter().all(|d| !d.exists())
    });
    r.wait_budget(1);
    assert!(new_dirs.iter().all(|d| d.is_dir()), "the workspace went");
    assert_eq!(r.stat("budget_units_pruned"), 2);
    assert_eq!(r.stat("budget_dirs_reclaimed"), 0);
}

/// Over budget, the build dir of a workspace whose checkout is gone goes first, then
/// those not built for long (one no request recorded, and a pool slot); the one built lately
/// stays.
#[test]
fn over_budget_stale_workspaces_reclaimed() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let co = |name: &str| {
        let c = w.root.join(name);
        std::fs::create_dir_all(&c).unwrap();
        c
    };
    // Built lately, from a checkout that is there.
    let live = fake_workspace(&storage, "aa", "00000000000001");
    fake_unit(&live, "core", "00000000000000c2");
    fake_unit(&live, "app", "00000000000000a2");
    record(
        &dir,
        &live,
        Some(&co("live")),
        &[
            ("core", "00000000000000c2", 2, &[], HOUR),
            (
                "app",
                "00000000000000a2",
                2,
                &[("core", "00000000000000c2")],
                HOUR,
            ),
        ],
    );
    // Its checkout removed.
    let gone = fake_workspace(&storage, "bb", "00000000000002");
    fake_unit(&gone, "core", "00000000000000b1");
    fake_unit(&gone, "app", "00000000000000b2");
    let gone_co = co("gone");
    record(&dir, &gone, Some(&gone_co), &[]);
    std::fs::remove_dir_all(&gone_co).unwrap();
    // Not built for two days, never recorded: a build dir and a pool slot.
    let stale = fake_workspace(&storage, "cc", "00000000000003");
    fake_unit(&stale, "core", "00000000000000d1");
    fake_unit(&stale, "app", "00000000000000d2");
    let slot = storage
        .join("pools")
        .join("0123456789abcdef")
        .join("slot-0");
    std::fs::create_dir_all(slot.join("debug/build")).unwrap();
    std::fs::write(slot.join(".rustc_info.json"), "{}").unwrap();
    std::fs::write(slot.join("debug/.cargo-lock"), "").unwrap();
    std::fs::write(slot.with_extension("lock"), "").unwrap();
    fake_unit(&slot, "core", "00000000000000e1");
    for d in [&stale, &slot] {
        age_tree(d, 48 * HOUR);
    }
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", &(3 * MIB).to_string()),
            ("MMRC_TEST_BUDGET_GONE_IDLE_MS", "0"),
        ],
    );
    r.until("the stale workspaces reclaimed", || {
        !gone.exists() && !stale.exists() && !slot.exists()
    });
    assert!(live.join("debug/build/core/00000000000000c2").is_dir());
    assert!(live.join("debug/build/app/00000000000000a2").is_dir());
    let mut why: Vec<(String, String)> = r
        .events()
        .iter()
        .map(|e| {
            (
                e["dir"].as_str().unwrap().into(),
                e["why"].as_str().unwrap().into(),
            )
        })
        .collect();
    why.sort();
    let mut want = vec![
        (gone.display().to_string(), "worktree gone".to_string()),
        (stale.display().to_string(), "idle".to_string()),
        (slot.display().to_string(), "idle".to_string()),
    ];
    want.sort();
    assert_eq!(why, want);
    assert_eq!(r.stat("budget_dirs_reclaimed"), 3);
    assert!(
        slot.with_extension("lock").is_file(),
        "the slot's lease file went"
    );
}

/// Over budget, a workspace whose cargo lock is held (a build running) is left alone,
/// superseded units and all, as is a pool slot someone leases; once they are released the
/// next pass frees them.
#[test]
fn over_budget_locked_workspace_left_alone() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    let slot = storage
        .join("pools")
        .join("0123456789abcdef")
        .join("slot-0");
    std::fs::create_dir_all(slot.join("debug/build")).unwrap();
    std::fs::write(slot.join(".rustc_info.json"), "{}").unwrap();
    std::fs::write(slot.with_extension("lock"), "").unwrap();
    fake_unit(&slot, "core", "00000000000000e1");
    age_tree(&slot, 48 * HOUR);
    let building = hold(&ws.join("debug/.cargo-build-lock"));
    let leased = hold(&slot.with_extension("lock"));
    let r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &(3 * MIB).to_string())],
    );
    r.wait_budget(1);
    r.pass();
    assert!(
        old.iter().chain(&new).all(|d| d.is_dir()),
        "pruned under a held lock"
    );
    assert!(slot.is_dir(), "a leased slot was reclaimed");
    assert_eq!(r.stat("budget_units_pruned"), 0);
    assert_eq!(r.stat("budget_dirs_reclaimed"), 0);
    assert!(r.stat("tidy_skipped_locked") >= 2);
    assert!(r.events().is_empty());
    drop(building);
    drop(leased);
    r.until("pruned and reclaimed once released", || {
        old.iter().all(|d| !d.exists()) && !slot.exists()
    });
    assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
}

/// A build dir in which one cargo always waits for the other to end is never found free: a prune
/// waits in line with them, and what is superseded there goes while they build on.
#[cfg(unix)]
#[test]
fn a_dir_that_is_always_built_in_is_pruned_between_two_builds() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let dir = w.rf_dir("rf");
    let ws = fake_workspace(&storage, "aa", "0123456789abcd");
    let co = w.root.join("co");
    std::fs::create_dir_all(&co).unwrap();
    let (old, new) = superseded_tree(&dir, &ws, &co);
    let lock = ws.join("debug/.cargo-build-lock");
    let (stop, builds) = (AtomicBool::new(false), AtomicU32::new(0));
    std::thread::scope(|s| {
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&stop);
        let first = hold(&lock);
        for _ in 0..2 {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _building = hold(&lock);
                    builds.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(300));
                }
            });
        }
        std::thread::sleep(Duration::from_millis(100));
        drop(first);
        let r = Rig::start_in(
            w,
            &storage_config(&chosen),
            &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &(3 * MIB).to_string())],
        );
        r.until("pruned while builds go on", || {
            old.iter().all(|d| !d.exists())
        });
        let so_far = builds.load(Ordering::Relaxed);
        r.until("builds go on", || {
            builds.load(Ordering::Relaxed) > so_far + 2
        });
        assert!(new.iter().all(|d| d.is_dir()), "a current unit went");
        r.until("counted, and its trash deleted", || {
            r.stat("budget_units_pruned") == 2 && trash_left(&ws).is_empty()
        });
        assert!(r.stat("tidy_skipped_locked") >= 1, "never found busy");
    });
}

/// The bytes of the storage folder's build dirs and pools, as a fresh measure finds them now.
fn fresh_measure(storage: &Path) -> u64 {
    let m = mmrc::daemon::budget::Sizes::default().measure(storage, std::time::SystemTime::now());
    m.build + m.pools
}

/// The bytes of the files under `p`, by allocated blocks.
fn allocated_bytes(p: &Path) -> u64 {
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return 0;
    };
    if m.is_dir() {
        (std::fs::read_dir(p).unwrap().flatten())
            .map(|e| allocated_bytes(&e.path()))
            .sum()
    } else {
        mmrc::sys::fs::allocated(&m)
    }
}

/// The store, the pools and the build dirs together hold to the budget. Real builds in the
/// storage folder's build dir put their outputs in the store too (as clones of their blocks,
/// where the volume can clone). Over budget, the store evicts the superseded units' blobs
/// while it keeps the blobs of the live build; where the blobs are clones, the units go too. Each pass measures the folder as it
/// is (a fresh measure finds the same), the folder ends within its budget, and the store still
/// serves the live build.
#[test]
fn store_pools_and_build_dirs_hold_to_one_budget() {
    let w = World::new();
    let (chosen, storage) = storage_folder(&w.root);
    let huge = (1u64 << 50).to_string();
    let mut r = Rig::start_in(
        w,
        &storage_config(&chosen),
        &[("MMRC_TEST_STORAGE_BUDGET_BYTES", &huge)],
    );
    let ws = feature_ws(&r.w.root);
    let t = r.w.target("t");
    let build_in = |r: &Rig, t: &Path, build_dir: &str, args: &[&str]| {
        let mut c = cargo(&ws, t, &r.d.dir, args);
        c.env("CARGO_BUILD_BUILD_DIR", build_dir);
        ok(&mut c, "cargo");
    };
    let in_folder = format!("{}/build/{{workspace-path-hash}}", storage.display());
    let build = |r: &Rig, args: &[&str]| build_in(r, &t, &in_folder, args);
    build(&r, &["build", "-p", "app", "--features", "a/x"]);
    let build_dirs: Vec<PathBuf> = std::fs::read_dir(storage.join("build"))
        .unwrap()
        .flatten()
        .flat_map(|a| {
            std::fs::read_dir(a.path())
                .unwrap()
                .flatten()
                .map(|b| b.path())
        })
        .collect();
    assert_eq!(build_dirs.len(), 1, "{build_dirs:?}");
    let bd = build_dirs[0].clone();
    if !build_dir_layout(&bd, "a") {
        return;
    }
    let units = |pkg: &str| unit_dirs(&bd, pkg);
    let first: BTreeSet<PathBuf> = units("a").into_iter().chain(units("app")).collect();
    build(&r, &["build", "-p", "app"]);
    assert_eq!(run_bin(&t, "app"), "7\n");
    let superseded: Vec<PathBuf> = first
        .iter()
        .filter(|d| !build_script_compile(d))
        .cloned()
        .collect();
    assert_eq!(superseded.len(), 3, "{first:?}");
    let reported = |r: &Rig| {
        let u = r.usage();
        let n = |k: &str| u[k].as_u64();
        Some((n("store")?, n("pools")? + n("build")?))
    };
    let store_bytes = |r: &Rig| {
        status_json(&r.d.dir).unwrap()["store_bytes"]
            .as_u64()
            .unwrap()
    };
    // Two passes: the first may end a pass that began during the build.
    r.pass();
    r.pass();
    let (store, others) = reported(&r).unwrap();
    assert!(store > 0, "nothing stored");
    assert_eq!(others, fresh_measure(&storage), "the build dir as measured");
    // What the superseded units hold, on the disk once: in the build dir, the store's clones.
    let sup: u64 = superseded.iter().map(|d| allocated_bytes(d)).sum();
    let total = store + others;
    assert!(sup > others / 10, "{sup} of the build dir's {others}");
    // A budget the folder is over: it is met once the superseded units and their blobs go.
    let budget = total - sup / 2;
    r.d.stop();
    r.restart(&[
        ("MMRC_TEST_STORAGE_BUDGET_BYTES", &budget.to_string()),
        ("MMRC_TEST_CAP_BYTES", &store.to_string()),
        ("MMRC_TEST_PRESSURE_KEEP_MS", "0"),
    ]);
    // Where the volume can't clone, the store's copies of the superseded units' outputs are
    // bytes of its own, and evicting them can meet the budget before the units go.
    let probe = r.w.root.join("clone-probe");
    std::fs::write(&probe, b"x").unwrap();
    let clones = mmrc::fsutil::clone_file_raw(&probe, &r.w.root.join("clone-probe.clone")).is_ok();
    r.until("the folder within its budget", || {
        (!clones || superseded.iter().all(|d| !d.exists()))
            && reported(&r).is_some_and(|(_, others)| store_bytes(&r) + others <= budget)
    });
    for _ in 0..3 {
        r.pass();
        let (_, others) = reported(&r).unwrap();
        assert_eq!(others, fresh_measure(&storage), "the build dir as measured");
        assert!(store_bytes(&r) + others <= budget, "over budget again");
    }
    // The live build's outputs stayed in the store: a build of it elsewhere is all hits.
    let hits = r.stat("hits");
    let compiled = r.stat("local_cached");
    let t2 = r.w.target("t2");
    let elsewhere = r.w.root.join("bd2").display().to_string();
    build_in(&r, &t2, &elsewhere, &["build", "-p", "app"]);
    assert_eq!(run_bin(&t2, "app"), "7\n");
    assert!(r.stat("hits") > hits, "no hits");
    assert_eq!(
        r.stat("local_cached"),
        compiled,
        "the live build's entries went"
    );
    // The build is right, from what is left and the cache.
    build(&r, &["build", "-p", "app"]);
    assert_eq!(run_bin(&t, "app"), "7\n");
    build(&r, &["build", "-p", "app", "--features", "a/x"]);
    assert_eq!(run_bin(&t, "app"), "7\n");
}
