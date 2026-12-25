//! Build-script runs stored and restored ([`mmrc::daemon::scripts`]): a registry package's run
//! is stored after a first run, trusted after a second in another target dir, and restored
//! from then on; a run that differs, or that names a path outside its package, is never
//! served; a workspace package's run is never looked up.

use crate::common;

use common::harness::*;
use std::path::PathBuf;
use std::process::Command;

/// The build script of the registry-shaped package `bsdep`: it appends a line to the file
/// `BSDEP_RUNS` names on every run, writes `gen.rs` (naming its `OUT_DIR`) and a binary file
/// into its `OUT_DIR`, and passes its `OUT_DIR` on through `rustc-env`. `BSDEP_MODE` (declared)
/// `time` writes the time too; `system` prints a library dir outside everything.
const BUILD_RS: &str = r#"
use std::io::Write;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    let mut runs = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(std::env::var("BSDEP_RUNS").unwrap())
        .unwrap();
    writeln!(runs, "ran").unwrap();
    let mode = std::env::var("BSDEP_MODE").unwrap_or_default();
    std::fs::write(
        format!("{out}/gen.rs"),
        format!("pub const OUT: &str = r\"{out}/gen.rs\";\npub const N: u32 = 7;\n"),
    )
    .unwrap();
    std::fs::create_dir_all(format!("{out}/sub/empty")).unwrap();
    std::fs::write(format!("{out}/sub/data.bin"), [0u8, 1, 2, 255]).unwrap();
    if mode == "time" {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::fs::write(format!("{out}/stamp"), t.to_string()).unwrap();
    }
    if mode == "system" {
        println!("cargo:rustc-link-search=native=/opt/mmrc-test-nowhere/lib");
    }
    while let Ok(gate) = std::env::var("BSDEP_GATE") {
        if std::path::Path::new(&gate).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=BSDEP_MODE");
    println!("cargo:rustc-cfg=bsdep_cfg");
    println!("cargo:rustc-env=BSDEP_OUT={out}");
}
"#;

const LIB_RS: &str = r#"
include!(concat!(env!("OUT_DIR"), "/gen.rs"));
#[cfg(bsdep_cfg)]
pub fn cfg_on() -> bool { true }
pub fn out() -> &'static str { env!("BSDEP_OUT") }
pub fn data() -> &'static [u8] { include_bytes!(concat!(env!("OUT_DIR"), "/sub/data.bin")) }
"#;

/// A daemon, the package `bsdep` in its `CARGO_HOME`'s registry sources, and a workspace `app`
/// (with a build script of its own) that prints what `bsdep` was built with.
struct Fixture {
    d: Daemon,
    ws: PathBuf,
    runs: PathBuf,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with_config("")
    }

    /// [`Fixture::new`], the daemon started with config `config`.
    fn with_config(config: &str) -> Fixture {
        let w = World::new();
        let dir = w.rf_dir("rf");
        common::harness::write_config_in(&dir, config);
        let d = start_daemon(&dir);
        let dep = dir.join(".cargo/registry/src/index.test-0123456789abcdef/bsdep-0.1.0");
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"bsdep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             build = \"build.rs\"\n[lib]\ndoctest = false\n",
        )
        .unwrap();
        std::fs::write(dep.join("build.rs"), BUILD_RS).unwrap();
        std::fs::write(dep.join("src/lib.rs"), LIB_RS).unwrap();
        let ws = w.root.join("app");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\nbsdep = {{ path = {:?} }}\n[workspace]\n\
                 [profile.dev]\nincremental = false\n",
                dep.display().to_string()
            ),
        )
        .unwrap();
        std::fs::write(
            ws.join("build.rs"),
            "fn main() { println!(\"cargo:rerun-if-changed=build.rs\"); }\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/main.rs"),
            "fn main() {\n    assert!(bsdep::cfg_on());\n    \
             println!(\"{} {} {} {:?}\", bsdep::OUT, bsdep::out(), bsdep::N, bsdep::data());\n}\n",
        )
        .unwrap();
        let runs = w.root.join("runs");
        Fixture { w, d, ws, runs }
    }

    /// `cargo build` in target dir `t`, with `BSDEP_MODE` = `mode`.
    fn build(&self, t: &str, mode: &str) -> Command {
        let mut c = cargo(&self.ws, &self.w.target(t), &self.d.dir, &["build"]);
        c.env("BSDEP_RUNS", &self.runs).env("BSDEP_MODE", mode);
        c
    }

    /// How many times `bsdep`'s build script ran.
    fn runs(&self) -> usize {
        std::fs::read_to_string(&self.runs)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.d.stats(), name)
    }

    /// `bsdep`'s `OUT_DIR` in target dir `t` (the one with `gen.rs`): `debug/build/bsdep-<hash>/out`,
    /// or `debug/build/bsdep/<hash>/out` in cargo's newer layout.
    fn out_dir(&self, t: &str) -> PathBuf {
        let build = self.w.target(t).join("debug/build");
        let mut found: Vec<PathBuf> = Vec::new();
        for e in std::fs::read_dir(&build).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("bsdep-") && e.path().join("out/gen.rs").is_file() {
                found.push(e.path().join("out"));
            } else if name == "bsdep" {
                for h in std::fs::read_dir(e.path()).unwrap().flatten() {
                    if h.path().join("out/gen.rs").is_file() {
                        found.push(h.path().join("out"));
                    }
                }
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        found.pop().unwrap()
    }

    /// What `app` built in target dir `t` prints.
    fn app(&self, t: &str) -> String {
        let o = ok(
            &mut Command::new(self.w.target(t).join("debug/app")),
            "run app",
        );
        text(&o.stdout)
    }
}

/// The app prints the paths of its own target dir's `OUT_DIR` and the data the script wrote.
fn check_app(f: &Fixture, t: &str) {
    let out = f.out_dir(t);
    assert_eq!(
        seps(&f.app(t)),
        seps(&format!(
            "{}/gen.rs {} 7 [0, 1, 2, 255]\n",
            out.display(),
            out.display()
        ))
    );
}

/// `s` with each path separator as the OS's own (cargo's `OUT_DIR` on Windows mixes `/` and
/// `\`).
fn seps(s: &str) -> String {
    if cfg!(windows) {
        s.replace('/', "\\")
    } else {
        s.to_string()
    }
}

#[test]
fn registry_run_verified_then_restored() {
    let f = Fixture::new();
    ok(&mut f.build("a", ""), "build a");
    assert_eq!(f.runs(), 1);
    assert_eq!(f.stat("script_candidates"), 1);
    assert_eq!(
        f.stat("script_misses"),
        1,
        "the workspace's own script is never looked up"
    );
    check_app(&f, "a");
    ok(&mut f.build("b", ""), "build b");
    assert_eq!(f.runs(), 2, "a candidate is not served");
    assert_eq!(f.stat("script_verified"), 1);
    check_app(&f, "b");
    ok(&mut f.build("c", ""), "build c");
    assert_eq!(f.runs(), 2, "the trusted run is restored");
    assert_eq!(f.stat("script_hits"), 1);
    check_app(&f, "c");
    let out = f.out_dir("c");
    assert!(out.join("sub/empty").is_dir());
    assert_eq!(
        seps(&std::fs::read_to_string(out.join("gen.rs")).unwrap()),
        seps(&format!(
            "pub const OUT: &str = r\"{}/gen.rs\";\npub const N: u32 = 7;\n",
            out.display()
        ))
    );
    // cargo kept what the restored run printed: a second build is fresh.
    let o = ok(&mut f.build("c", ""), "build c again");
    let err = text(&o.stderr);
    assert!(!err.contains("Compiling"), "{err}");
    assert_eq!(f.runs(), 2);
    // A declared variable that changes misses.
    ok(&mut f.build("d", "other"), "build d");
    assert_eq!(f.runs(), 3);
    assert_eq!(f.stat("script_hits"), 1);
    let status = ok(&mut rf(&f.d.dir, &["status", "--json"]), "status");
    let v: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(v["build_scripts"]["hits"], 1, "{v}");
    assert_eq!(v["build_scripts"]["verified"], 1, "{v}");
}

/// A script that waits for a slot while the same script of another build runs gets that run's
/// result when its turn comes, and does not run.
#[test]
fn a_waiting_run_is_answered_by_one_that_ends_meanwhile() {
    let f = Fixture::with_config("cores = 1\n");
    ok(&mut f.build("a", ""), "build a");
    let gate = f.w.root.join("gate");
    let start = |t: &str| {
        let mut c = f.build(t, "");
        c.env("BSDEP_GATE", &gate);
        spawn(&mut c, "a gated build")
    };
    let (b, c) = (start("b"), start("c"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut since = None;
    // One runs, held at the gate; the other has asked and waits for the only slot.
    while since.is_none_or(|t: std::time::Instant| t.elapsed().as_millis() < 1500) {
        assert!(std::time::Instant::now() < deadline, "{}", f.d.stats());
        let queued = f.runs() == 2 && f.stat("script_misses") == 3;
        since = queued.then(|| since.unwrap_or_else(std::time::Instant::now));
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::fs::write(&gate, "").unwrap();
    check(b.wait(), "build b");
    check(c.wait(), "build c");
    assert_eq!(f.runs(), 2, "the second waited for the first's result");
    assert_eq!(f.stat("script_hits"), 1);
    assert_eq!(f.stat("script_misses"), 3, "asking again is no miss");
    check_app(&f, "b");
    check_app(&f, "c");
}

#[test]
fn differing_runs_never_served() {
    let f = Fixture::new();
    for (i, t) in ["a", "b", "c"].into_iter().enumerate() {
        ok(&mut f.build(t, "time"), "build");
        assert_eq!(f.runs(), i + 1);
    }
    assert_eq!(f.stat("script_nondeterministic"), 1);
    assert_eq!(f.stat("script_verified"), 0);
    assert_eq!(f.stat("script_hits"), 0);
}

#[test]
fn run_naming_a_system_path_never_stored() {
    let f = Fixture::new();
    for (i, t) in ["a", "b", "c"].into_iter().enumerate() {
        ok(&mut f.build(t, "system"), "build");
        assert_eq!(f.runs(), i + 1);
    }
    assert_eq!(f.stat("script_unstorable"), 1);
    assert_eq!(f.stat("script_candidates"), 0);
    assert_eq!(f.stat("script_hits"), 0);
}

#[test]
fn switched_off_runs_every_time() {
    let f = Fixture::with_config("cache_build_scripts = false\n");
    for (i, t) in ["a", "b", "c"].into_iter().enumerate() {
        ok(&mut f.build(t, ""), "build");
        assert_eq!(f.runs(), i + 1);
    }
    assert_eq!(f.stat("script_candidates"), 0);
    assert_eq!(f.stat("script_misses"), 0);
}

/// A variable the script reads without declaring it is keyed once the config lists it in
/// `env_extra`.
#[test]
fn env_extra_keys_a_run() {
    let f = Fixture::with_config("env_extra = [\"BSDEP_EXTRA\"]\n");
    let build = |t: &str, extra: &str| {
        ok(f.build(t, "").env("BSDEP_EXTRA", extra), "build");
        f.runs()
    };
    assert_eq!(build("a", "1"), 1);
    assert_eq!(build("b", "1"), 2);
    assert_eq!(build("c", "1"), 2, "restored");
    assert_eq!(build("d", "2"), 3, "another value");
}

/// A header changed in a dir that `CPATH` or `CFLAGS` names: the run made with the old one is no
/// longer served, though every variable reads the same.
#[test]
fn a_changed_header_on_a_search_path_runs_again() {
    for (var, flag) in [("CPATH", ""), ("CFLAGS", "-I")] {
        let f = Fixture::new();
        let inc = f.w.root.join("inc");
        std::fs::create_dir_all(inc.join("z")).unwrap();
        std::fs::write(inc.join("z/z.h"), "#define Z 1\n").unwrap();
        let build = |t: &str| {
            let dirs = format!("{flag}{}", inc.display());
            ok(f.build(t, "").env(var, dirs), "build");
            f.runs()
        };
        assert_eq!(build("a"), 1);
        assert_eq!(build("b"), 2);
        assert_eq!(build("c"), 2, "{var}: restored");
        std::fs::write(inc.join("z/z.h"), "#define Z 2\n").unwrap();
        // What the dir held is remembered for a second.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(build("d"), 3, "{var}: another header");
    }
}

/// A package the config lists in `local_only` has its script run every time.
#[test]
fn local_only_package_runs_every_time() {
    let f = Fixture::with_config("local_only = [\"bsdep\"]\n");
    for (i, t) in ["a", "b", "c"].into_iter().enumerate() {
        ok(&mut f.build(t, ""), "build");
        assert_eq!(f.runs(), i + 1);
    }
    assert_eq!(f.stat("script_candidates"), 0);
}
