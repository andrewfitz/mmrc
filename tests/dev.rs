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
