//! The `cache-first` mode end to end: real `cargo` through the built `mmrc` on copies of
//! `tests/fixtures/ws` (see `tests/e2e.rs`). A workspace unit is looked up in the cache
//! first; a miss compiles with `-C incremental` and is not stored. `-p app` builds five
//! workspace units (macros, gen's build script, gen, core_lib, app) and one out-of-tree path
//! crate (`ext`), which is cached as in any mode.

use crate::common;

use common::harness::*;
use std::path::Path;
use std::process::Command;

/// Workspace units of `cargo build -p app`.
const WS_UNITS: u64 = APP_UNITS - 1;

/// `cargo <args>` through mmrc in the `cache-first` mode.
fn cache_first(ws: &Path, target: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = cargo(ws, target, dir, args);
    c.env("MMRC_INCREMENTAL", "cache-first");
    c
}

/// The app's output with `data` as the shared data's line.
fn output(data: &str) -> String {
    APP_OUTPUT_V1.replace("hello from shared data v1", data)
}

fn set_data(ws: &Path, data: &str) {
    std::fs::write(ws.join("shared/data.txt"), format!("{data}\n")).unwrap();
}

/// Whether `target`'s dev profile has incremental state for a crate named `krate`.
fn has_incremental(target: &Path, krate: &str) -> bool {
    std::fs::read_dir(target.join("debug/incremental"))
        .map(|d| {
            d.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{krate}-"))
            })
        })
        .unwrap_or(false)
}

/// Misses compile incrementally and are not stored: a second target dir in the mode misses
/// again. Once a build without the mode stored them, the mode hits them all and writes no
/// incremental state.
#[test]
fn misses_compile_incrementally_unstored_and_hits_are_used() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b, c, e) = (w.target("a"), w.target("b"), w.target("c"), w.target("e"));

    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "a",
    );
    let s = d.stats();
    assert_eq!(n(&s, "cache_first_misses"), WS_UNITS, "{s}");
    assert_eq!(n(&s, "cache_first_hits"), 0, "{s}");
    // `ext` has no checkout: cached as always.
    assert_eq!(n(&s, "local_cached"), 1, "{s}");
    assert!(has_incremental(&a, "core_lib"), "no incremental state in a");
    assert!(has_incremental(&a, "app"), "no incremental state in a");
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);

    ok(
        &mut cache_first(&ws, &b, &d.dir, &["build", "-p", "app"]),
        "b",
    );
    let s2 = d.stats();
    assert_eq!(delta(&s2, &s, "cache_first_misses"), WS_UNITS, "{s2}");
    assert_eq!(delta(&s2, &s, "hits"), 1, "{s2}");

    ok(
        &mut cargo(&ws, &c, &d.dir, &["build", "-p", "app"]),
        "c, mode off",
    );
    let s3 = d.stats();
    assert_eq!(delta(&s3, &s2, "local_cached"), WS_UNITS, "{s3}");
    assert_eq!(delta(&s3, &s2, "cache_first_misses"), 0, "{s3}");
    assert!(
        !has_incremental(&c, "core_lib"),
        "incremental state without the mode"
    );

    ok(
        &mut cache_first(&ws, &e, &d.dir, &["build", "-p", "app"]),
        "e",
    );
    let s4 = d.stats();
    assert_eq!(delta(&s4, &s3, "cache_first_hits"), WS_UNITS, "{s4}");
    assert_eq!(delta(&s4, &s3, "cache_first_misses"), 0, "{s4}");
    assert_eq!(compiled_delta(&s4, &s3), 0, "{s4}");
    assert!(
        !has_incremental(&e, "core_lib"),
        "a hit wrote incremental state"
    );
    assert_eq!(run_bin(&e, "app"), APP_OUTPUT_V1);
}

/// Cached units and incremental ones link together both ways (an incremental dependent of
/// cached crates, an incremental crate between cached ones and an incremental dependent), and a
/// hit that replaced an incremental unit's outputs, followed by an edit, compiles right from
/// the stale incremental state.
#[test]
fn cached_and_incremental_units_mix_and_stale_state_compiles_right() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    ok(
        &mut cargo(&ws, &b, &d.dir, &["build", "-p", "app"]),
        "v1 stored",
    );

    // Only app changed: it compiles incrementally against cached crates.
    let main = ws.join("app/src/main.rs");
    let orig = std::fs::read_to_string(&main).unwrap();
    std::fs::write(&main, format!("{orig}\n// edited\n")).unwrap();
    let s0 = d.stats();
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "app edited",
    );
    let s1 = d.stats();
    assert_eq!(delta(&s1, &s0, "cache_first_misses"), 1, "{s1}");
    assert_eq!(delta(&s1, &s0, "cache_first_hits"), WS_UNITS - 1, "{s1}");
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);

    // core_lib changed: incremental between cached gen and macros and an incremental app.
    set_data(&ws, "hello from shared data v2");
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "v2",
    );
    let s2 = d.stats();
    assert_eq!(delta(&s2, &s1, "cache_first_misses"), 2, "{s2}");
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v2"));
    assert!(has_incremental(&a, "core_lib"));

    // Back to what is stored: core_lib and app are hits over their incremental outputs.
    set_data(&ws, "hello from shared data v1");
    std::fs::write(&main, &orig).unwrap();
    let s3 = d.stats();
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "v1 again",
    );
    let s4 = d.stats();
    assert_eq!(delta(&s4, &s3, "cache_first_misses"), 0, "{s4}");
    assert_eq!(delta(&s4, &s3, "cache_first_hits"), 2, "{s4}");
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);

    // An edit after the hits: rustc starts from the v2 state left in the incremental dir.
    set_data(&ws, "hello from shared data v3");
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "v3",
    );
    let s5 = d.stats();
    assert_eq!(delta(&s5, &s4, "cache_first_misses"), 2, "{s5}");
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v3"));
    // And a clean rebuild of v3 in another dir agrees.
    let fresh = w.target("fresh");
    ok(
        &mut cargo(&ws, &fresh, &d.dir, &["build", "-p", "app"]),
        "v3 off",
    );
    assert_eq!(run_bin(&fresh, "app"), output("hello from shared data v3"));
}

/// `cargo check`, `cargo build` and `cargo test` in one target dir, in and out of the mode,
/// before and after an edit: every step succeeds and the tests pass.
#[test]
fn check_build_and_test_mix() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let a = w.target("a");
    let tests_pass = |o: std::process::Output| {
        let out = text(&o.stdout);
        assert_eq!(out.matches("test result: ok").count(), 2, "{out}");
    };
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["check", "-p", "app"]),
        "check",
    );
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "build, mode off",
    );
    tests_pass(ok(
        &mut cache_first(&ws, &a, &d.dir, &["test", "-p", "app"]),
        "test",
    ));
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);
    set_data(&ws, "hello from shared data v2");
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["check", "-p", "app"]),
        "check v2",
    );
    tests_pass(ok(
        &mut cache_first(&ws, &a, &d.dir, &["test", "-p", "app"]),
        "test v2",
    ));
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "build v2, mode off",
    );
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v2"));
    ok(
        &mut cache_first(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "build v2",
    );
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v2"));
    let s = d.stats();
    assert!(n(&s, "cache_first_misses") > 0, "{s}");
}

/// Two worktrees under a directory chosen with `mmrc incremental cache-first --dir`: each
/// keeps its own incremental state in its own target dir, and an edit in one never shows in
/// the other.
#[test]
fn two_worktrees_keep_their_own_state() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (one, two) = (w.checkout("one"), w.checkout("two"));
    let (a, b) = (w.target("a"), w.target("b"));
    let root = w.root.to_string_lossy().into_owned();
    ok(
        &mut rf(&d.dir, &["incremental", "cache-first", "--dir", &root]),
        "choose",
    );
    let shown = ok(&mut rf(&d.dir, &["incremental", "--json"]), "show");
    let v: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(v["choices"]["dirs"][0]["mode"], "cache-first", "{v}");

    ok(&mut cargo(&one, &a, &d.dir, &["build", "-p", "app"]), "one");
    ok(&mut cargo(&two, &b, &d.dir, &["build", "-p", "app"]), "two");
    let s = d.stats();
    assert_eq!(n(&s, "cache_first_misses"), 2 * WS_UNITS, "{s}");
    assert!(has_incremental(&a, "core_lib") && has_incremental(&b, "core_lib"));

    set_data(&one, "hello from shared data v2");
    ok(
        &mut cargo(&one, &a, &d.dir, &["build", "-p", "app"]),
        "one v2",
    );
    ok(
        &mut cargo(&two, &b, &d.dir, &["build", "-p", "app"]),
        "two again",
    );
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v2"));
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
    set_data(&two, "hello from shared data v3");
    ok(
        &mut cargo(&two, &b, &d.dir, &["build", "-p", "app"]),
        "two v3",
    );
    ok(
        &mut cargo(&one, &a, &d.dir, &["build", "-p", "app"]),
        "one again",
    );
    assert_eq!(run_bin(&a, "app"), output("hello from shared data v2"));
    assert_eq!(run_bin(&b, "app"), output("hello from shared data v3"));

    // Off again for that directory: workspace units are cached once more.
    ok(
        &mut rf(&d.dir, &["incremental", "default", "--dir", &root]),
        "default",
    );
    let before = d.stats();
    ok(
        &mut cargo(&one, &w.target("c"), &d.dir, &["build", "-p", "app"]),
        "off",
    );
    let after = d.stats();
    assert_eq!(delta(&after, &before, "cache_first_misses"), 0, "{after}");
    assert!(delta(&after, &before, "local_cached") >= 2, "{after}");
}

/// With population on, a unit seen for the first time compiles without incremental and is
/// stored, and writes no incremental state. A second target dir then finds every unit, and
/// edits in the first compile the units they change incrementally, unstored, the first time
/// and after.
#[test]
fn population_stores_cold_units_then_compiles_incrementally() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    let populate = |t: &Path, what: &str| {
        let mut c = cache_first(&ws, t, &d.dir, &["build", "-p", "app"]);
        c.env("MMRC_INCREMENTAL_POPULATE", "1");
        ok(&mut c, what);
    };
    populate(&a, "a");
    let s = d.stats();
    assert_eq!(n(&s, "cache_first_cold"), WS_UNITS, "{s}");
    assert_eq!(n(&s, "cache_first_misses"), 0, "{s}");
    assert_eq!(n(&s, "local_cached"), APP_UNITS, "{s}");
    assert!(
        !has_incremental(&a, "core_lib"),
        "a cold unit wrote incremental state"
    );
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);

    populate(&b, "b");
    let s1 = d.stats();
    assert_eq!(delta(&s1, &s, "cache_first_hits"), WS_UNITS, "{s1}");
    assert_eq!(compiled_delta(&s1, &s), 0, "{s1}");
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);

    for (i, data) in ["v2", "v3"].iter().enumerate() {
        let before = d.stats();
        set_data(&ws, &format!("hello from shared data {data}"));
        populate(&a, data);
        let after = d.stats();
        assert_eq!(
            delta(&after, &before, "cache_first_misses"),
            2,
            "{i}: {after}"
        );
        assert_eq!(
            delta(&after, &before, "cache_first_cold"),
            0,
            "{i}: {after}"
        );
        assert_eq!(delta(&after, &before, "local_cached"), 0, "{i}: {after}");
        assert!(has_incremental(&a, "core_lib"), "{i}: no incremental state");
        assert_eq!(
            run_bin(&a, "app"),
            output(&format!("hello from shared data {data}"))
        );
    }
}
