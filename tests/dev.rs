//! Fast development builds (`mmrc dev`) end to end: real `cargo` through the built `mmrc` on
//! copies of `tests/fixtures/ws` (see `tests/e2e.rs`).

use crate::common;

use common::harness::*;
use std::path::Path;
use std::process::Command;

/// `cargo <args>` through mmrc with the build's `MMRC_DEV` set to `mode`.
fn dev(mode: &str, ws: &Path, target: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = cargo(ws, target, dir, args);
    c.env("MMRC_DEV", mode);
    c
}

/// Fast builds are cached and shared like any other, however many cores were free for each
/// compile's threads; they share nothing with builds as cargo asks. The release profile is the
/// same with and without the mode.
#[test]
fn fast_builds_share_among_themselves_and_release_is_untouched() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let build = ["build", "-p", "app"];
    ok(&mut dev("fast", &ws, &w.target("a"), &d.dir, &build), "a");
    assert_eq!(run_bin(&w.target("a"), "app"), APP_OUTPUT_V1);
    let s = d.stats();
    ok(&mut dev("fast", &ws, &w.target("b"), &d.dir, &build), "b");
    let s2 = d.stats();
    assert_eq!(compiled_delta(&s2, &s), 0, "{s2}");
    assert_eq!(run_bin(&w.target("b"), "app"), APP_OUTPUT_V1);
    ok(&mut dev("off", &ws, &w.target("c"), &d.dir, &build), "c");
    let s3 = d.stats();
    assert_eq!(compiled_delta(&s3, &s2), APP_UNITS, "{s3}");

    let release = ["build", "--release", "-p", "app"];
    ok(
        &mut dev("off", &ws, &w.target("c"), &d.dir, &release),
        "release",
    );
    let s4 = d.stats();
    ok(
        &mut dev("fast", &ws, &w.target("a"), &d.dir, &release),
        "release, fast",
    );
    let s5 = d.stats();
    assert_eq!(compiled_delta(&s5, &s4), 0, "{s5}");
}

/// The threads need a key to the compiler's unstable flags; its unstable features stay shut, as
/// a stable compiler has them.
#[test]
fn unstable_features_stay_refused() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let main = ws.join("app/src/main.rs");
    let code = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, format!("#![feature(auto_traits)]\n{code}")).unwrap();
    for (mode, target) in [("off", "a"), ("fast", "b")] {
        let o = dev(
            mode,
            &ws,
            &w.target(target),
            &d.dir,
            &["build", "-p", "app"],
        )
        .output()
        .unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!o.status.success(), "{mode}: {err}");
        assert!(err.contains("auto_traits"), "{mode}: {err}");
    }
}

/// A directory's choice holds for its builds, dependencies outside it too, and `default` ends it.
#[test]
fn a_directory_chooses() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, other) = (w.checkout("ws"), w.checkout("other"));
    let dir = ws.to_string_lossy().into_owned();
    let build = ["build", "-p", "app"];
    ok(
        &mut rf(&d.dir, &["dev", "fast", "opt-level.app=1", "--dir", &dir]),
        "choose",
    );
    let shown = ok(&mut rf(&d.dir, &["dev", "--json"]), "show");
    let v: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(
        v["choices"]["dirs"][0]["mode"], "fast opt-level.app=1",
        "{v}"
    );
    assert_eq!(v["mode"], "off", "{v}");

    ok(&mut cargo(&other, &w.target("a"), &d.dir, &build), "other");
    let s = d.stats();
    ok(&mut cargo(&ws, &w.target("b"), &d.dir, &build), "chosen");
    let s2 = d.stats();
    assert_eq!(compiled_delta(&s2, &s), APP_UNITS, "{s2}");
    ok(&mut rf(&d.dir, &["dev", "default", "--dir", &dir]), "end");
    ok(&mut cargo(&ws, &w.target("c"), &d.dir, &build), "ended");
    let s3 = d.stats();
    assert_eq!(compiled_delta(&s3, &s2), 0, "{s3}");

    let bad = rf(&d.dir, &["dev", "fast", "opt-level=9"])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}

/// A package whose tests run for long at `opt-level=0` is tried a level up, measured, and stays
/// there: nobody sets anything.
#[test]
fn a_package_with_slow_tests_is_raised_by_itself() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let socket = dir.join("daemon.sock");
    let least = [("MMRC_TEST_LEAST_RUN", std::ffi::OsStr::new("0.5"))];
    let d = start_daemon_with(Path::new(BIN), &dir, &socket, &dir, &least);
    let ws = w.checkout("ws");
    let slow = ws.join("slow");
    std::fs::create_dir_all(slow.join("tests")).unwrap();
    let write = |p: &str, text: &str| std::fs::write(slow.join(p), text).unwrap();
    write(
        "Cargo.toml",
        "[package]\nname = \"slow\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    );
    write(
        "tests/sums.rs",
        "#[test]\nfn sums() {\n    assert_ne!(slow::sum(std::hint::black_box(150_000_000)), 1);\n}\n",
    );
    let runner = format!(
        "target.{}.runner=[{}, \"run\"]",
        mmrc::remote::server::host_triple(),
        toml_edit::Value::from(BIN)
    );
    let args = ["--config", &runner, "test", "--test", "sums"];
    let raised = || {
        let text = std::fs::read_to_string(dir.join("dev-raised.json")).unwrap_or_default();
        serde_json::from_str::<serde_json::Value>(&text)
            .map_or(serde_json::Value::Null, |v| v["packages"]["slow"].clone())
    };
    let mut seen = Vec::new();
    for edit in 0..6 {
        write(
            "src.rs",
            &format!(
                "pub fn sum(n: u64) -> u64 {{\n    (0..n).map(|i| i ^ {edit}).filter(|i| i % 3 != 0)\
                 .fold(0, |a, i| a.wrapping_mul(31).wrapping_add(i))\n}}\n"
            ),
        );
        std::fs::create_dir_all(slow.join("src")).unwrap();
        std::fs::rename(slow.join("src.rs"), slow.join("src/lib.rs")).unwrap();
        ok(
            &mut dev("fast", &slow, &w.target("t"), &d.dir, &args),
            "test",
        );
        // The daemon counts a run when it sees the program end.
        std::thread::sleep(std::time::Duration::from_millis(1500));
        seen.push(raised());
        if seen.last().is_some_and(|v| v["less"].is_number()) {
            break;
        }
    }
    let last = seen.last().unwrap();
    assert_eq!(last["trial"], false, "{seen:?}");
    assert!(last["less"].as_f64().unwrap() > 0.15, "{seen:?}");
    assert!(seen.iter().any(|v| v["trial"] == true), "{seen:?}");
    let shown = ok(&mut rf(&d.dir, &["dev"]), "show");
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(shown.contains("slow is compiled a level up"), "{shown}");
}

/// Commands that name different packages build a shared crate once, with the features of all;
/// with `features=keep`, once for each. What a build runs does not see how cargo was asked.
#[test]
fn a_workspace_has_one_feature_set() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.root.join("features");
    let write = |p: &str, text: &str| {
        let p = ws.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    let head =
        |n: &str| format!("[package]\nname = \"{n}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
    );
    write(
        "c/Cargo.toml",
        &format!("{}[features]\nx = []\ny = []\n", head("c")),
    );
    write(
        "c/src/lib.rs",
        "pub fn f() -> [bool; 2] { [cfg!(feature = \"x\"), cfg!(feature = \"y\")] }\n",
    );
    let seen = "std::env::vars().any(|(k, _)| k.starts_with(\"__CARGO_TEST\"))";
    for (n, f) in [("a", "x"), ("b", "y")] {
        let dep = format!("[dependencies]\nc = {{ path = \"../c\", features = [\"{f}\"] }}\n");
        write(&format!("{n}/Cargo.toml"), &format!("{}{dep}", head(n)));
        write(
            &format!("{n}/build.rs"),
            &format!("fn main() {{ assert!(!{seen}); }}\n"),
        );
        write(
            &format!("{n}/src/main.rs"),
            &format!("fn main() {{ assert!(!{seen}); println!(\"{{:?}}\", c::f()); }}\n"),
        );
    }
    let run = |mode: &str, args: &[&str]| {
        let mut c = rf(&d.dir, &["cargo"]);
        c.args(args).current_dir(&ws).env("MMRC_DEV", mode);
        let o = ok(&mut c, mode);
        (
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (out, err) = run("fast", &["run", "-v", "-p", "a"]);
    assert_eq!(out, "[true, true]", "{err}");
    let (out, err) = run("fast", &["run", "-v", "-p", "b"]);
    assert_eq!(out, "[true, true]", "{err}");
    assert!(err.contains("Fresh c "), "{err}");
    assert_eq!(
        run("fast features=keep", &["run", "-p", "a"]).0,
        "[true, false]"
    );
    assert_eq!(run("off", &["run", "-p", "b"]).0, "[false, true]");
    assert_eq!(
        run("fast", &["run", "--release", "-p", "a"]).0,
        "[true, false]"
    );
}
