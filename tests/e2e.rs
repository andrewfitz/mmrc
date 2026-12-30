//! End-to-end: real `cargo` with `RUSTC_WRAPPER` = the built `mmrc`, against a daemon each
//! test starts itself (`mmrc daemon`, `MMRC_DIR` = a temp dir), on copies of
//! `tests/fixtures/ws`. Counters come from `mmrc stats`.
//!
//! "Compiled" below means rustc actually ran for a unit: `local_cached + local_uncached +
//! passthrough + follower_reruns`. Everything else the daemon answered from the store (`hits`) or
//! from an identical in-flight compile (`follows`).
//!
//! The machine running these may be heavily loaded: every wait is generous.

use crate::common;

use common::harness::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// Tests

/// A [`Running`] dropped before it is waited for (a test that failed) is killed with
/// everything it started, as a cargo's rustcs and build scripts.
// Unix only: a shell's background job.
#[cfg(unix)]
#[test]
fn dropped_running_kills_what_it_started() {
    let w = World::new();
    let pidfile = w.root.join("grandchild.pid");
    let mut sh = Command::new("/bin/sh");
    scrub(&mut sh).arg("-c").arg(format!(
        "sleep 30 & echo $! > '{}.tmp' && mv '{0}.tmp' '{0}'; wait",
        pidfile.display()
    ));
    let r = spawn(&mut sh, "sh");
    let deadline = Instant::now() + DAEMON_PATIENCE;
    let grandchild: libc::pid_t = loop {
        if let Ok(s) = std::fs::read_to_string(&pidfile) {
            break s.trim().parse().unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "the shell never started its sleep"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(r);
    // Orphaned once killed, it is reaped by init (if there is one): wait until it is gone.
    let deadline = Instant::now() + Duration::from_secs(10);
    while mmrc::sys::alive(grandchild) {
        assert!(Instant::now() < deadline, "the shell's sleep outlived it");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A command may name the developer's rustup home (read only) or one inside the
/// test's temp roots, and no other real one.
#[test]
fn harness_refuses_another_real_rustup_home() {
    let with = |rustup: &Path| {
        let mut env = scrubbed_env();
        set_env(&mut env, "RUSTUP_HOME", rustup);
        std::panic::catch_unwind(|| assert_isolated(&env, "a command")).is_ok()
    };
    if let Some(d) = developer_rustup_home() {
        assert!(with(&d), "the developer's rustup home refused");
    }
    let w = World::new();
    assert!(with(&w.root.join("rustup")), "a temp rustup home refused");
    assert!(
        !with(Path::new("/opt/elsewhere/.rustup")),
        "another real rustup home accepted"
    );
}

#[test]
fn second_target_dir_compiles_nothing() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    let build_and_test = |t: &Path| {
        ok(&mut cargo(&ws, t, &d.dir, &["build", "-p", "app"]), "build");
        let test = ok(&mut cargo(&ws, t, &d.dir, &["test", "-p", "app"]), "test");
        let out = text(&test.stdout);
        assert_eq!(out.matches("test result: ok").count(), 2, "{out}");
    };

    build_and_test(&a);
    let before = d.stats();
    // Units, plus the two test harnesses.
    assert_eq!(n(&before, "local_cached"), APP_UNITS + 2, "{before}");
    assert_eq!(compiled(&before), n(&before, "local_cached"), "{before}");

    build_and_test(&b);
    let after = d.stats();
    assert_eq!(
        n(&after, "local_cached"),
        n(&before, "local_cached"),
        "second target dir compiled cacheable units: {before} -> {after}"
    );
    assert_eq!(
        compiled_delta(&after, &before),
        0,
        "second target dir ran rustc: {before} -> {after}"
    );
    assert_eq!(delta(&after, &before, "hits"), APP_UNITS + 2, "{after}");
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
}

/// A build with a linker configured (`target.<host>.linker`, which cargo passes to every
/// unit as `-C linker` and leaves out of its file names) shares every unit that doesn't link
/// with a plain build: the libraries are hits, the proc macro, the build script and the
/// binary compile again, and the binary runs.
#[test]
fn a_configured_linker_leaves_libraries_shared() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let o = scrub(&mut Command::new("rustc"))
        .arg("-vV")
        .output()
        .unwrap();
    let vv = text(&o.stdout);
    let host = vv
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap_or_else(|| panic!("no host in {vv}"))
        .trim()
        .to_uppercase()
        .replace('-', "_");
    let (a, b) = (w.target("a"), w.target("b"));
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "plain",
    );
    let before = d.stats();
    let mut linked = cargo(&ws, &b, &d.dir, &["build", "-p", "app"]);
    let linker = if cfg!(windows) { "link.exe" } else { "cc" };
    linked.env(format!("CARGO_TARGET_{host}_LINKER"), linker);
    ok(&mut linked, "with a linker");
    let after = d.stats();
    // core_lib, gen and ext; macros, gen's build script and app link. On Windows the MSVC
    // linker stamps each link, so macros links to other bytes and core_lib, which loads it,
    // compiles again.
    let shared = if cfg!(windows) { 2 } else { 3 };
    assert_eq!(delta(&after, &before, "hits"), shared, "{after}");
    assert_eq!(
        delta(&after, &before, "local_cached"),
        6 - shared,
        "{after}"
    );
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
}

/// Compiles run below the priority of what else runs here, and so do the linkers they start:
/// a test's clock runs while it waits for a core. What `cargo run` starts keeps its own.
#[cfg(unix)]
#[test]
fn compiles_run_at_a_lower_priority() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, t) = (w.checkout("ws"), w.target("a"));
    let (linker, seen) = (
        w.rf_dir("tool").join("cc-nice"),
        w.rf_dir("tool").join("nice"),
    );
    std::fs::create_dir_all(linker.parent().unwrap()).unwrap();
    // The daemon asks it for its version too: that is no compile.
    let script = format!(
        "#!/bin/sh\n[ \"$*\" = --version ] || ps -o ni= -p $$ >> '{}'\nexec cc \"$@\"\n",
        seen.display()
    );
    std::fs::write(&linker, script).unwrap();
    std::fs::set_permissions(&linker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut build = cargo(&ws, &t, &d.dir, &["build", "-p", "app"]);
    build.env("RUSTFLAGS", format!("-Clinker={}", linker.display()));
    ok(&mut build, "with a linker that says its priority");
    let mut ps = Command::new("ps");
    let own = ps.args(["-o", "ni=", "-p", &std::process::id().to_string()]);
    let own = own.output().unwrap();
    let own: i32 = text(&own.stdout).trim().parse().unwrap();
    let seen = std::fs::read_to_string(&seen).unwrap();
    let nice: Vec<i32> = seen.lines().map(|l| l.trim().parse().unwrap()).collect();
    assert!(
        !nice.is_empty() && nice.iter().all(|n| *n >= 5.max(own)),
        "{nice:?}, here {own}"
    );
}

/// A `--target` build (here for the host) puts the target's units in `<t>/<triple>`, which
/// cargo marks as a target dir too, beside the host's build scripts and proc macros in
/// `<t>/debug`: a fresh target dir at another path compiles nothing.
#[test]
fn second_target_dir_of_a_target_build_compiles_nothing() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let o = scrub(&mut Command::new("rustc"))
        .arg("-vV")
        .output()
        .unwrap();
    let vv = text(&o.stdout);
    let host = vv
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap_or_else(|| panic!("no host in {vv}"))
        .trim()
        .to_string();
    let (a, b) = (w.target("a"), w.root.join("elsewhere/deeper/b"));
    let build = |t: &Path| {
        ok(
            &mut cargo(&ws, t, &d.dir, &["build", "-p", "app", "--target", &host]),
            "build",
        );
        assert!(t.join(&host).join("CACHEDIR.TAG").is_file());
    };

    build(&a);
    let before = d.stats();
    assert_eq!(compiled(&before), n(&before, "local_cached"), "{before}");

    build(&b);
    let after = d.stats();
    assert_eq!(
        compiled_delta(&after, &before),
        0,
        "second target dir ran rustc: {before} -> {after}"
    );
    assert_eq!(
        delta(&after, &before, "hits"),
        n(&before, "local_cached"),
        "{before} -> {after}"
    );
    assert_eq!(run_bin(&a.join(&host), "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&b.join(&host), "app"), APP_OUTPUT_V1);
}

#[test]
fn concurrent_builds_compile_each_unit_once() {
    let w = World::new();
    let ws = w.checkout("ws");

    // Baseline: how many units one build compiles, on a daemon of its own.
    let units = {
        let mut d = start_daemon(&w.rf_dir("rf-baseline"));
        ok(
            &mut cargo(&ws, &w.target("base"), &d.dir, &["build", "-p", "app"]),
            "baseline build",
        );
        let s = d.stats();
        d.stop();
        assert_eq!(compiled(&s), n(&s, "local_cached"), "uncached units: {s}");
        n(&s, "local_cached")
    };
    assert_eq!(units, APP_UNITS);

    let d = start_daemon(&w.rf_dir("rf"));
    let builds: Vec<Running> = (0..4)
        .map(|i| {
            spawn(
                &mut cargo(
                    &ws,
                    &w.target(&format!("c{i}")),
                    &d.dir,
                    &["build", "-p", "app"],
                ),
                &format!("concurrent build {i}"),
            )
        })
        .collect();
    for (i, b) in builds.into_iter().enumerate() {
        check(b.wait(), &format!("concurrent build {i}"));
    }
    let s = d.stats();
    assert_eq!(n(&s, "local_cached"), units, "{s}");
    assert_eq!(n(&s, "follows") + n(&s, "hits"), 3 * units, "{s}");
    assert_eq!(compiled(&s), units, "{s}");
    for i in 0..4 {
        assert_eq!(run_bin(&w.target(&format!("c{i}")), "app"), APP_OUTPUT_V1);
    }
}

#[test]
fn edit_invalidates_exactly_dependents() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "build A",
    );

    std::fs::write(ws.join("shared/data.txt"), "hello from shared data v2\n").unwrap();

    // In a fresh target dir, everything that does not read data.txt is a hit...
    // (Not `-p macros`: built on its own it is a different unit from macros the build
    // dependency, which cargo builds without debuginfo.)
    for pkg in ["gen", "ext"] {
        let before = d.stats();
        ok(&mut cargo(&ws, &b, &d.dir, &["build", "-p", pkg]), pkg);
        let after = d.stats();
        assert_eq!(
            compiled_delta(&after, &before),
            0,
            "{pkg} recompiled after an unrelated edit: {before} -> {after}"
        );
        assert!(delta(&after, &before, "hits") >= 1, "{after}");
    }
    // ... and exactly two of macros, core_lib and app compile: core_lib and app, since app
    // prints the new data and no entry for either existed.
    let before = d.stats();
    ok(&mut cargo(&ws, &b, &d.dir, &["build", "-p", "app"]), "app");
    let after = d.stats();
    assert_eq!(
        delta(&after, &before, "local_cached"),
        2,
        "{before} -> {after}"
    );
    assert_eq!(compiled_delta(&after, &before), 2, "{before} -> {after}");
    assert_eq!(
        run_bin(&b, "app"),
        APP_OUTPUT_V1.replace("data v1", "data v2")
    );

    // Target A sees the edit through cargo's own freshness check, and the daemon's cache.
    let before = d.stats();
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "app"]),
        "rebuild A",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(
        run_bin(&a, "app"),
        APP_OUTPUT_V1.replace("data v1", "data v2")
    );
}

/// Two checkouts edit a library and build in turn: the cache holds one build of it and of the
/// program for each, the earlier ones go within seconds, and a new target dir of either checkout
/// compiles nothing.
#[test]
fn earlier_builds_go_once_a_checkout_has_newer_ones() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (one, two) = (w.checkout("one"), w.checkout("two"));
    let (a, b) = (w.target("a"), w.target("b"));
    let build = |ws: &Path, t: &Path| {
        ok(&mut cargo(ws, t, &d.dir, &["build", "-p", "app"]), "build");
    };
    // The builds stored of the library and of the program.
    let stored = || {
        let mut found = [0, 0];
        mmrc::store::read_entries(&d.dir.join("store"), &mut |_, e| {
            let of = |s: &str| (e.unit.as_ref()).is_some_and(|u| u.package.replace('-', "_") == s);
            found[0] += usize::from(of("core_lib"));
            found[1] += usize::from(of("app"));
        })
        .unwrap();
        found
    };
    let source = Path::new("core_lib/src/lib.rs");
    let first = std::fs::read_to_string(one.join(source)).unwrap();
    for n in 0..4 {
        for (ws, t, name) in [(&one, &a, "one"), (&two, &b, "two")] {
            let text = format!("{first}\npub fn {name}_{n}() -> u32 {{ {n} }}\n");
            std::fs::write(ws.join(source), text).unwrap();
            build(ws, t);
        }
    }
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while stored() != [2, 2] {
        assert!(Instant::now() < deadline, "stored: {:?}", stored());
        std::thread::sleep(Duration::from_millis(100));
    }
    let before = d.stats();
    build(&one, &w.target("c"));
    build(&two, &w.target("d"));
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(stored(), [2, 2]);
}

/// A binary that bakes its target dir is not shared across target dirs, and
/// still is within one.
#[test]
fn dir_bound_binary_not_shared() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    let out_dir_of = |t: &Path| {
        let o = run_bin(t, "baker");
        let p = PathBuf::from(o.trim());
        assert!(p.ends_with("out"), "{o}");
        p
    };

    ok(&mut cargo(&ws, &a, &d.dir, &["build", "-p", "baker"]), "A");
    let before = d.stats();
    ok(&mut cargo(&ws, &b, &d.dir, &["build", "-p", "baker"]), "B");
    let after = d.stats();
    // The build script is shared; the binary is not.
    assert_eq!(compiled_delta(&after, &before), 1, "{before} -> {after}");
    let (oa, ob) = (out_dir_of(&a), out_dir_of(&b));
    assert!(oa.starts_with(&a), "A's baker prints {}", oa.display());
    assert!(ob.starts_with(&b), "B's baker prints {}", ob.display());
    assert!(oa.is_dir() && ob.is_dir());

    // Within one target dir it is shared: rebuild A's baker from scratch.
    ok(
        &mut cargo(&ws, &a, &d.dir, &["clean", "-p", "baker"]),
        "clean",
    );
    assert!(!a.join("debug/baker").exists());
    let before = d.stats();
    ok(
        &mut cargo(&ws, &a, &d.dir, &["build", "-p", "baker"]),
        "A again",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(out_dir_of(&a), oa);
}

/// A dir-bound entry is bound to its target dir as spelled. Built in `t/a`, then
/// (with `t/a` gone) in `t/.//a`, the same dir spelled otherwise: baker compiles again and
/// prints the spelled `OUT_DIR`, as plain cargo would, not the other spelling's.
#[test]
fn dir_bound_entry_not_shared_across_spellings() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let a = w.target("a");
    let spelled = PathBuf::from(format!("{}/.//a", w.root.join("t").display()));
    ok(&mut cargo(&ws, &a, &d.dir, &["build", "-p", "baker"]), "a");
    std::fs::remove_dir_all(&a).unwrap();
    let before = d.stats();
    ok(
        &mut cargo(&ws, &spelled, &d.dir, &["build", "-p", "baker"]),
        "spelled",
    );
    let after = d.stats();
    // The build script is shared; the binary, bound to `t/.//a`, is not.
    assert_eq!(compiled_delta(&after, &before), 1, "{before} -> {after}");
    let printed = run_bin(&spelled, "baker");
    let want = spelled.join("debug").join("build").join("baker");
    let want = want.display().to_string();
    assert!(printed.trim().starts_with(&want), "{printed} vs {want}");
}

/// A hit replays its text with the request's own spelling of the target dir. An
/// `env!`-read variable naming the target dir as spelled (`t/.//a/gen`) is in the `.d` cargo
/// reads after a hit; replayed with another spelling, cargo would see the variable changed and
/// rebuild the unit on every build.
#[test]
fn spelled_env_dep_stays_fresh_after_a_hit() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    std::fs::write(
        ws.join("baker/src/main.rs"),
        "fn main() {\n    println!(\"{}\", env!(\"OUT_DIR\"));\n    \
         println!(\"{}\", env!(\"RF_GEN\"));\n}\n",
    )
    .unwrap();
    let t = PathBuf::from(format!("{}/.//a", w.root.join("t").display()));
    let gen_dir = format!("{}/gen", t.display());
    let build = |what: &str| {
        let mut c = cargo(&ws, &t, &d.dir, &["build", "-p", "baker"]);
        ok(c.env("RF_GEN", &gen_dir), what)
    };
    build("first");
    ok(
        cargo(&ws, &t, &d.dir, &["clean", "-p", "baker"]).env("RF_GEN", &gen_dir),
        "clean",
    );
    let before = d.stats();
    build("hit");
    let hit = d.stats();
    assert_eq!(compiled_delta(&hit, &before), 0, "{before} -> {hit}");
    build("fresh");
    let after = d.stats();
    assert_eq!(
        n(&after, "requests"),
        n(&hit, "requests"),
        "{hit} -> {after}"
    );
    assert!(run_bin(&t, "baker").contains(&gen_dir));
}
#[test]
fn daemon_killed_mid_build_still_succeeds() {
    let w = World::new();
    let mut d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let a = w.target("a");
    // gen's build script sleeps, so the build is surely still going when the daemon dies.
    let mut build = spawn(
        cargo(&ws, &a, &d.dir, &["build", "-p", "app"]).env("FIXTURE_BUILD_SLEEP_MS", "8000"),
        "build",
    );
    let deadline = Instant::now() + PATIENCE;
    while n(&d.stats(), "requests") == 0 {
        assert!(Instant::now() < deadline, "no request reached the daemon");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        build.running(),
        "build finished before the daemon was killed"
    );
    d.kill();
    let o = check(build.wait(), "build with the daemon killed");
    // The rest runs through the fallback cap: said once for the build, not per
    // compile.
    let stderr = text(&o.stderr);
    let ours: Vec<&str> = stderr.lines().filter(|l| l.contains("mmrc:")).collect();
    assert!(
        ours.len() == 1 && ours[0].starts_with("mmrc: ") && ours[0].contains(": unmanaged mode ("),
        "{stderr}"
    );
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);
    // Killed with SIGKILL: its socket file is left behind, and the next build still works.
    assert!(d.socket().exists());
    let b = w.target("b");
    ok(
        &mut cargo(&ws, &b, &d.dir, &["build", "-p", "app"]),
        "next build",
    );
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
}

/// Stops an autostarted daemon when dropped.
struct StopOnDrop(PathBuf);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = rf(&self.0, &["stop"]).output();
    }
}
#[test]
fn stale_socket_still_succeeds() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let _stop = StopOnDrop(dir.clone());
    let sock = dir.join("daemon.sock");
    stale_socket(&sock); // socket file, nobody listening
    let ws = w.checkout("ws");

    let a = w.target("a");
    ok(
        &mut cargo(&ws, &a, &dir, &["build", "-p", "app"]),
        "no autostart",
    );
    assert_eq!(run_bin(&a, "app"), APP_OUTPUT_V1);

    // With autostart the wrapper asks the service manager (the fake `launchctl`) for a
    // daemon, which binds over the stale socket.
    let b = w.target("b");
    ok(
        cargo(&ws, &b, &dir, &["build", "-p", "app"])
            .env_remove("MMRC_AUTOSTART")
            .env("MMRC_TEST_LAUNCHCTL", fake_launchctl(&w.root)),
        "autostart",
    );
    // On macOS, a `launchctl print` first: is the socket a loaded on-demand job's? On
    // Windows a `/Create` first: the on-demand task, then its `/Run`.
    let calls = launchctl_calls(&w.root);
    let asks: Vec<_> = (calls.iter())
        .filter(|c| !c.starts_with("print ") && !c.starts_with("/Create "))
        .collect();
    assert_eq!(asks.len(), 1, "{calls:?}");
    assert_eq!(run_bin(&b, "app"), APP_OUTPUT_V1);
    let deadline = Instant::now() + DAEMON_PATIENCE;
    while !rf(&dir, &["status"]).output().unwrap().status.success() {
        assert!(
            Instant::now() < deadline,
            "autostarted daemon never answered"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    ok(&mut rf(&dir, &["stop"]), "stop");
}
#[test]
fn compile_error_reported_once_per_cargo() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let mut followed = 0;
    // Each round uses fresh target dirs; repeat until the three runs overlapped on the failing
    // unit (failures are never cached, so every round compiles it again).
    for round in 0..3 {
        let before = d.stats();
        let runs: Vec<Running> = (0..3)
            .map(|i| {
                spawn(
                    &mut cargo(
                        &ws,
                        &w.target(&format!("r{round}-{i}")),
                        &d.dir,
                        &["build", "-p", "broken", "--features", "broken"],
                    ),
                    &format!("broken build {i}"),
                )
            })
            .collect();
        for (i, r) in runs.into_iter().enumerate() {
            let o = r.wait();
            let err = text(&o.stderr);
            assert!(!o.status.success(), "run {i} succeeded:\n{err}");
            assert_eq!(err.matches("error[E0308]").count(), 1, "run {i}:\n{err}");
            assert_eq!(
                err.matches("mismatched types").count(),
                1,
                "run {i}:\n{err}"
            );
            assert_eq!(
                err.matches("could not compile `broken`").count(),
                1,
                "run {i}:\n{err}"
            );
        }
        let after = d.stats();
        followed += delta(&after, &before, "follows");
        if followed > 0 {
            break;
        }
    }
    assert!(followed > 0, "the three cargo runs never shared a compile");
}

/// Compiler messages of a `--message-format=json` build, rendered, with target dirs replaced.
fn rendered(o: &Output, targets: &[&Path]) -> Vec<String> {
    let mut v: Vec<String> = text(&o.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|m| m["reason"] == "compiler-message")
        .map(|m| {
            let mut r = format!(
                "{}: {}",
                m["target"]["name"].as_str().unwrap_or("?"),
                m["message"]["rendered"].as_str().unwrap_or("")
            );
            for t in targets {
                r = r.replace(t.to_str().unwrap(), "<TARGET>");
            }
            r
        })
        .collect();
    v.sort();
    v
}

/// Human-readable stderr without cargo's progress lines (their order and timings vary), target
/// dirs replaced.
fn human(o: &Output, t: &Path) -> String {
    text(&o.stderr)
        .lines()
        .filter(|l| {
            let l = l.trim_start();
            !["Compiling ", "Finished ", "Blocking "]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .map(|l| l.replace(t.to_str().unwrap(), "<TARGET>") + "\n")
        .collect()
}

#[test]
fn diagnostics_identical_to_plain_cargo() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (p, a, b) = (w.target("plain"), w.target("a"), w.target("b"));
    let json = ["build", "-p", "app", "--message-format=json"];

    let plain = ok(&mut plain_cargo(&ws, &p, &json), "plain cargo");
    let cold = ok(&mut cargo(&ws, &a, &d.dir, &json), "mmrc cold");
    let before = d.stats();
    let hit = ok(&mut cargo(&ws, &b, &d.dir, &json), "mmrc hit");
    let after = d.stats();
    assert!(delta(&after, &before, "hits") >= 1, "{before} -> {after}");
    // Every diagnostic of the second run was replayed from the store.
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");

    let expected = rendered(&plain, &[&p]);
    assert_eq!(expected.len(), 2, "{expected:#?}");
    assert!(expected.iter().any(|m| m.contains("unused_helper")));
    assert!(expected.iter().any(|m| m.contains("unused variable")));
    assert_eq!(rendered(&cold, &[&a]), expected, "cold run");
    assert_eq!(rendered(&hit, &[&b]), expected, "hit run");

    // Human output, one job at a time so that the warnings come in a fixed order.
    let human_args = ["build", "-p", "app", "-j1"];
    let plain = ok(
        &mut plain_cargo(&ws, &w.target("plain-h"), &human_args),
        "plain cargo",
    );
    let expected = human(&plain, &w.target("plain-h"));
    assert!(expected.contains("warning: unused variable"), "{expected}");
    let ah = w.target("a-h");
    let cold = ok(&mut cargo(&ws, &ah, &d.dir, &human_args), "mmrc");
    assert_eq!(human(&cold, &ah), expected);
    let bh = w.target("b-h");
    let hit = ok(&mut cargo(&ws, &bh, &d.dir, &human_args), "mmrc");
    assert_eq!(human(&hit, &bh), expected);
}

/// The `UNIT_DATA` array of a `--timings` report.
fn unit_data(target: &Path) -> Vec<Value> {
    let html = std::fs::read_to_string(target.join("cargo-timings/cargo-timing.html")).unwrap();
    let start = html.find("const UNIT_DATA = ").expect("UNIT_DATA") + "const UNIT_DATA = ".len();
    let end = start + html[start..].find("];").unwrap() + 1;
    serde_json::from_str(&html[start..end]).unwrap()
}

/// A `--timings` unit by package name (library target).
fn timing_unit<'a>(units: &'a [Value], name: &str) -> &'a Value {
    units
        .iter()
        .find(|u| u["name"] == name && u["target"] == "")
        .unwrap_or_else(|| panic!("no unit {name}: {units:#?}"))
}

/// cargo started `dependent` on `dep`'s rmeta notification, not on its exit.
fn unblocked_by_rmeta(dep: &Value, dependent: &Value) -> bool {
    dep["unblocked_rmeta_units"]
        .as_array()
        .unwrap()
        .contains(&dependent["i"])
}

/// A compile through mmrc (the leader's wrapper streams rustc's output) keeps cargo's
/// pipelining: core_lib starts while gen is still in codegen.
#[test]
fn pipelining_preserved() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let a = w.target("a");
    ok(
        cargo(
            &ws,
            &a,
            &d.dir,
            &["build", "-p", "core_lib", "-j2", "--timings"],
        )
        .env("FIXTURE_GEN_BULK", "1500"),
        "build",
    );
    let units = unit_data(&a);
    let (dep, core) = (timing_unit(&units, "gen"), timing_unit(&units, "core_lib"));
    assert!(
        unblocked_by_rmeta(dep, core),
        "gen: {dep:#}\ncore_lib: {core:#}"
    );
    let f = |v: &Value| v.as_f64().unwrap();
    assert!(
        f(&core["start"]) < f(&dep["start"]) + f(&dep["duration"]),
        "core_lib did not start before gen ended\ngen: {dep:#}\ncore_lib: {core:#}"
    );
}

/// On a hit run the replayed rmeta notification still reaches cargo before the unit ends.
/// cargo's own timing data can't show it on a hit: a replay takes a few ms, and cargo counts
/// a unit's exit as its rmeta too when no notification came (so "core_lib was not unblocked
/// by gen's completion" held whether or not the notification came). So run B's wrapper is
/// watched from outside: a `RUSTC_WRAPPER` that runs mmrc and copies its stderr, as it
/// streams, to a log per crate. gen's and ext's replays carry their rmeta notification
/// before their link one. And after mmrc exits, gen's and ext's wrappers stay until
/// core_lib's has started: cargo starts core_lib before they end only on their notifications
/// (without, they wait out [`HOLD_SECS`] and the test fails). No timing is assumed.
// Unix only: a shell-script rustc wrapper.
#[cfg(unix)]
#[test]
fn pipelining_preserved_on_hits() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    // Jobs enough for gen and ext to be held while core_lib starts.
    let args = ["build", "-p", "core_lib", "-j4"];
    ok(&mut cargo(&ws, &a, &d.dir, &args), "A");
    let before = d.stats();
    let logs = w.root.join("stderr-logs");
    std::fs::create_dir_all(&logs).unwrap();
    let tee = stderr_tee(&w.root, &logs);
    ok(
        cargo(&ws, &b, &d.dir, &args).env("RUSTC_WRAPPER", &tee),
        "B (hits)",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    for name in ["gen", "ext"] {
        let text = std::fs::read_to_string(logs.join(format!("{name}.err"))).unwrap();
        let at = |emit: &str| {
            text.lines().position(|l| {
                l.contains("\"artifact\"") && l.contains(&format!("\"emit\":\"{emit}\""))
            })
        };
        let (rmeta, link) = (at("metadata"), at("link"));
        assert!(
            rmeta.is_some() && rmeta < link,
            "{name}: no rmeta notification before the link one:\n{text}"
        );
        let held = std::fs::read_to_string(logs.join(format!("{name}.held"))).unwrap();
        assert_eq!(
            held.trim(),
            "core_lib started",
            "cargo held core_lib back until {name} ended"
        );
    }
}

/// How long [`stderr_tee`] holds a dependency of core_lib open, at most, waiting for core_lib.
#[cfg(unix)]
const HOLD_SECS: u32 = 120;

/// A `RUSTC_WRAPPER` at `<dir>/stderr-tee` that runs mmrc, copying its stderr as it streams
/// to `<logs>/<crate>.err` (library compiles only) and on to cargo. core_lib's first marks
/// `<logs>/core_lib.started`; gen's and ext's then wait for that mark (at most [`HOLD_SECS`])
/// before they exit, writing to `<logs>/<crate>.held` whether it came.
#[cfg(unix)]
fn stderr_tee(dir: &Path, logs: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("stderr-tee");
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\n\
             name=; prev=; lib=; for a in \"$@\"; do\n\
             [ \"$prev\" = --crate-name ] && name=$a\n\
             [ \"$prev\" = --crate-type ] && [ \"$a\" = lib ] && lib=1\n\
             prev=$a; done\n\
             [ -n \"$lib\" ] || exec '{bin}' \"$@\"\n\
             [ \"$name\" = core_lib ] && : > '{logs}/core_lib.started'\n\
             code=$(mktemp)\n\
             {{ '{bin}' \"$@\" 2>&1 1>&3 3>&-; echo $? > \"$code\"; }} 3>&1 | tee -a '{logs}/'\"$name\".err >&2\n\
             c=$(cat \"$code\"); rm -f \"$code\"\n\
             case $name in gen|ext)\n\
               i=0; while [ ! -e '{logs}/core_lib.started' ] && [ $i -lt {tenths} ]; do\n\
                 sleep 0.1; i=$((i + 1)); done\n\
               s='timed out'; [ -e '{logs}/core_lib.started' ] && s='core_lib started'\n\
               echo \"$s\" > '{logs}/'\"$name\".held;;\n\
             esac\n\
             exit \"$c\"\n",
            bin = BIN,
            logs = logs.display(),
            tenths = HOLD_SECS * 10,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// Slot dirs of the pool under `dir` that have been built in.
fn pool_slots(dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![];
    for ck in std::fs::read_dir(dir.join("pools")).unwrap().flatten() {
        // The pools' own lock lies beside them.
        for s in std::fs::read_dir(ck.path()).into_iter().flatten().flatten() {
            let name = s.file_name().to_string_lossy().into_owned();
            if name.starts_with("slot-") && !name.contains('.') && s.path().join("debug").exists() {
                v.push(s.path());
            }
        }
    }
    v.sort();
    v
}

fn rf_cargo(ws: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut c = rf(dir, &["cargo"]);
    c.args(args)
        .current_dir(ws)
        .env("RUSTC_WRAPPER", BIN)
        .env("MMRC_AUTOSTART", "0");
    c
}

/// `mmrc cargo` leases warm target dirs per checkout; a second checkout shares every unit,
/// its own workspace members included (the checkout root is normalized like the target dir).
#[test]
fn mmrc_cargo_pool_reuses_and_shares() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws1, ws2) = (w.checkout("ws1"), w.checkout("ws2"));
    let build = ["build", "-p", "app"];

    let runs: Vec<Running> = (0..2)
        .map(|i| spawn(&mut rf_cargo(&ws1, &d.dir, &build), &format!("pool {i}")))
        .collect();
    for r in runs {
        check(r.wait(), "pool build");
    }
    let slots = pool_slots(&d.dir);
    assert_eq!(slots.len(), 2, "{slots:?}");
    for s in &slots {
        assert_eq!(run_bin(s, "app"), APP_OUTPUT_V1);
    }
    let s1 = d.stats();
    assert_eq!(compiled(&s1), APP_UNITS, "{s1}");

    // Warm reuse: cargo finds a slot up to date and runs no rustc at all.
    ok(&mut rf_cargo(&ws1, &d.dir, &build), "warm");
    let s2 = d.stats();
    assert_eq!(n(&s2, "requests"), n(&s1, "requests"), "{s1} -> {s2}");
    assert_eq!(pool_slots(&d.dir).len(), 2);

    // Second checkout: the crate from outside both checkouts compiles zero units.
    ok(
        &mut rf_cargo(&ws2, &d.dir, &["build", "-p", "ext"]),
        "ws2 ext",
    );
    let s3 = d.stats();
    assert_eq!(compiled_delta(&s3, &s2), 0, "{s2} -> {s3}");
    assert_eq!(delta(&s3, &s2, "hits"), 1, "{s2} -> {s3}");
    ok(&mut rf_cargo(&ws2, &d.dir, &build), "ws2 app");
    let s4 = d.stats();
    assert_eq!(compiled_delta(&s4, &s3), 0, "{s3} -> {s4}");
    assert_eq!(delta(&s4, &s3, "hits"), APP_UNITS - 1, "{s3} -> {s4}");
    assert_eq!(pool_slots(&d.dir).len(), 3);
}

/// Two checkouts of the same commit (each with its own target dir) share every unit.
#[test]
fn two_worktrees_same_commit_share_every_unit() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let (ta, tb) = (w.target("tA"), w.target("tB"));
    let build = ["build", "-p", "app"];
    ok(&mut cargo(&a, &ta, &d.dir, &build), "A");
    let before = d.stats();
    assert_eq!(compiled(&before), APP_UNITS, "{before}");
    ok(&mut cargo(&b, &tb, &d.dir, &build), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(
        delta(&after, &before, "hits"),
        APP_UNITS,
        "{before} -> {after}"
    );
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
    // B's binary is a restore of A's, so equal to it by construction; what must
    // hold is that the hit equals B's own local compile.
    assert_hits_equal_local_compile(&w, &b, &tb, &build);
}

/// With a global build dir on the storage drive (`mmrc setup --build-dir`:
/// `build.build-dir = "<storage>/build/{workspace-path-hash}"`), each worktree's intermediates
/// live there (cargo marks that dir with `CACHEDIR.TAG`, so it is the unit's target dir) and its
/// final binaries in its target dir. A second worktree compiles nothing: every unit is a hit.
#[test]
fn build_dir_layout_worktrees_share_every_unit() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let (ta, tb) = (w.target("tA"), w.target("tB"));
    let build_root = w.root.join("storage/build");
    let build = ["build", "-p", "app"];
    let with_build_dir = |ws: &Path, t: &Path| {
        let mut c = cargo(ws, t, &d.dir, &build);
        c.env(
            "CARGO_BUILD_BUILD_DIR",
            format!("{}/{{workspace-path-hash}}", build_root.display()),
        );
        c
    };
    ok(&mut with_build_dir(&a, &ta), "A");
    let before = d.stats();
    assert_eq!(compiled(&before), APP_UNITS, "{before}");
    // Intermediates went to the build dir, one per worktree, marked by cargo.
    let tags: Vec<PathBuf> = walk_files(&build_root)
        .into_iter()
        .filter(|p| p.ends_with("CACHEDIR.TAG"))
        .collect();
    assert_eq!(tags.len(), 1, "{tags:?}");
    ok(&mut with_build_dir(&b, &tb), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(
        delta(&after, &before, "hits"),
        APP_UNITS,
        "{before} -> {after}"
    );
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// The build dir as `mmrc setup --build-dir` really sets it,
/// an optional include of `<storage>/cargo-build-dir.toml` in `$CARGO_HOME/config.toml`:
/// intermediates go to the storage folder while the file is there; with the drive unplugged
/// (the file gone) cargo skips the include and builds in the target dir, every unit a hit.
#[test]
fn optional_build_dir_include_falls_back_to_the_target_dir() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let (ta, tb) = (w.target("tA"), w.target("tB"));
    let storage = w.root.join("drive/mmrc");
    std::fs::create_dir_all(&storage).unwrap();
    let file = mmrc::storage::build_dir_file(&storage).unwrap();
    let home = d.dir.join(".cargo");
    std::fs::create_dir_all(&home).unwrap();
    let config = home.join("config.toml");
    let plan = mmrc::cargo_config::include_plan(&config, &file).unwrap();
    mmrc::cargo_config::apply(&config, &[&plan]).unwrap();
    let build = ["build", "-p", "app"];
    ok(&mut cargo(&a, &ta, &d.dir, &build), "A");
    let tags = || -> Vec<PathBuf> {
        walk_files(&storage.join("build"))
            .into_iter()
            .filter(|p| p.ends_with("CACHEDIR.TAG"))
            .collect()
    };
    assert_eq!(tags().len(), 1, "{:?}", tags());
    let before = d.stats();
    std::fs::remove_file(&file).unwrap();
    ok(&mut cargo(&b, &tb, &d.dir, &build), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(
        delta(&after, &before, "hits"),
        APP_UNITS,
        "{before} -> {after}"
    );
    assert_eq!(
        tags().len(),
        1,
        "B built on the storage drive: {:?}",
        tags()
    );
    assert!(tb.join("debug/build").is_dir());
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// Every file under `dir`.
fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            out.extend(walk_files(&e.path()));
        } else {
            out.push(e.path());
        }
    }
    out
}

/// The common worktree layout, each checkout's target dir inside it
/// (`<checkout>/target`). The target dir's needle nests in the checkout's, the binary's debug
/// map names objects under `<A>/target`, and the target remap, given after the checkout's,
/// must win. B compiles nothing, and what it restores names nothing of A and is what B
/// compiles itself.
#[test]
fn worktrees_with_target_inside_share_every_unit() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let (ta, tb) = (a.join("target"), b.join("target"));
    let build = ["build", "-p", "app"];
    ok(&mut cargo(&a, &ta, &d.dir, &build), "A");
    let before = d.stats();
    assert_eq!(compiled(&before), APP_UNITS, "{before}");
    ok(&mut cargo(&b, &tb, &d.dir, &build), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(
        delta(&after, &before, "hits"),
        APP_UNITS,
        "{before} -> {after}"
    );
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
    let needles: Vec<String> = [a.clone(), a.canonicalize().unwrap()]
        .iter()
        .map(|p| p.to_str().unwrap().to_string())
        .collect();
    for (name, bytes) in outputs(&tb) {
        // A Mach-O binary's debug map names A's objects (README, "macOS debug maps"), as do
        // a Windows link's side files (README, "Windows PDBs").
        if common::equiv::is_link_side_file(Path::new(&name)) {
            continue;
        }
        let bytes = match is_macho(&bytes) {
            true => without_debug_map(&tb.join("debug").join(&name)),
            false => bytes,
        };
        for n in &needles {
            assert!(
                !bytes.windows(n.len()).any(|x| x == n.as_bytes()),
                "B's {name} names checkout A ({n})"
            );
        }
    }
    assert_hits_equal_local_compile(&w, &b, &tb, &build);
}

/// What a build left under `<target>/debug`, by path relative to it: every file but cargo's
/// own bookkeeping (fingerprints, locks, timestamps), which records times, not outputs.
fn outputs(target: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(dir: &Path, base: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let (p, name) = (e.path(), e.file_name().to_string_lossy().into_owned());
            if name == ".fingerprint" || name == ".cargo-lock" || name.ends_with(".timestamp") {
                continue;
            }
            let t = e.file_type().unwrap();
            if t.is_dir() {
                walk(&p, base, out);
            } else if t.is_file() {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let base = target.join("debug");
    let mut out = std::collections::BTreeMap::new();
    walk(&base, &base, &mut out);
    out
}

/// A hit equals a local compile: move `target`, which
/// a run of `build` in `ws` filled from the store, aside; build `ws` into the same path again
/// with a fresh daemon and an empty store, so every unit compiles here; and assert the two runs
/// left the same files with the same bytes. One known exception (README, "macOS debug maps"):
/// a Mach-O binary restored from the store names the objects of the target dir that first
/// built it, so a Mach-O file must be the same once its debug map is stripped. On Windows a
/// link's outputs ([`common::equiv::link_stamped`]) differ between any two links, so only
/// their names are compared.
fn assert_hits_equal_local_compile(w: &World, ws: &Path, target: &Path, build: &[&str]) {
    let hit = outputs(target);
    let hit_dir = target.with_extension("hit");
    std::fs::rename(target, &hit_dir).unwrap();
    let name = format!("fresh-{}", ws.file_name().unwrap().to_string_lossy());
    let fresh = start_daemon(&w.rf_dir(&name));
    ok(
        &mut cargo(ws, target, &fresh.dir, build),
        "fresh local build",
    );
    let s = fresh.stats();
    assert_eq!(n(&s, "hits"), 0, "{s}");
    let local = outputs(target);
    assert_eq!(
        hit.keys().collect::<Vec<_>>(),
        local.keys().collect::<Vec<_>>(),
        "the hit run and the local build left different files"
    );
    let differ: Vec<&String> = hit
        .keys()
        .filter(|k| hit[*k] != local[*k])
        .filter(|k| !common::equiv::link_stamped(Path::new(k), &hit[*k]))
        .filter(|k| {
            let (h, l) = (hit_dir.join("debug").join(k), target.join("debug").join(k));
            !(is_macho(&hit[*k]) && without_debug_map(&h) == without_debug_map(&l))
        })
        .collect();
    assert!(
        differ.is_empty(),
        "restored from the store, these differ from the local compile: {differ:?}"
    );
}

/// Whether `bytes` is a 64-bit Mach-O file (macOS only: elsewhere every file compares whole).
fn is_macho(bytes: &[u8]) -> bool {
    cfg!(target_os = "macos") && bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
}

/// The Mach-O file at `path` with its debug map stripped (`strip -S`). `strip` signs its
/// output again under the output's file name, so every copy gets the same name.
fn without_debug_map(path: &Path) -> Vec<u8> {
    let td = tempfile::tempdir().unwrap();
    let out = td.path().join("stripped");
    ok(
        Command::new("strip")
            .arg("-S")
            .arg(path)
            .arg("-o")
            .arg(&out),
        "strip -S",
    );
    std::fs::read(&out).unwrap()
}

/// Checkouts at different commits share every unit whose inputs are identical.
#[test]
fn worktrees_at_different_commits_share_identical_units() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    // B is a commit ahead: core_lib gained a function (app depends on core_lib).
    let lib = b.join("core_lib/src/lib.rs");
    let mut text = std::fs::read_to_string(&lib).unwrap();
    text.push_str("\npub fn added_in_b() -> u32 {\n    3\n}\n");
    std::fs::write(&lib, text).unwrap();
    let build = ["build", "-p", "app"];
    ok(&mut cargo(&a, &w.target("tA"), &d.dir, &build), "A");
    let before = d.stats();
    ok(&mut cargo(&b, &w.target("tB"), &d.dir, &build), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 2, "{before} -> {after}");
    assert_eq!(
        delta(&after, &before, "local_cached"),
        2,
        "{before} -> {after}"
    );
    assert_eq!(
        delta(&after, &before, "hits"),
        APP_UNITS - 2,
        "{before} -> {after}"
    );
    assert_eq!(run_bin(&w.target("tB"), "app"), APP_OUTPUT_V1);
}

/// Two checkouts building at once compile each unit once between them.
#[test]
fn concurrent_worktrees_compile_each_unit_once() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let build = ["build", "-p", "app"];
    let runs = [
        spawn(&mut cargo(&a, &w.target("tA"), &d.dir, &build), "A"),
        spawn(&mut cargo(&b, &w.target("tB"), &d.dir, &build), "B"),
    ];
    for r in runs {
        let what = r.what.clone();
        check(r.wait(), &what);
    }
    let s = d.stats();
    assert_eq!(compiled(&s), APP_UNITS, "{s}");
    assert_eq!(n(&s, "follows") + n(&s, "hits"), APP_UNITS, "{s}");
    assert_eq!(run_bin(&w.target("tA"), "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&w.target("tB"), "app"), APP_OUTPUT_V1);
}

/// A binary baking `env!("CARGO_MANIFEST_DIR")` names its own checkout in each
/// worktree; it is bound to its checkout, not shared.
#[test]
fn manifest_dir_baked_binary_bound_to_checkout() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (a, b) = (w.checkout("A"), w.checkout("B"));
    let (ta, tb) = (w.target("tA"), w.target("tB"));
    let build = ["build", "-p", "mdir"];
    let printed = |t: &Path| {
        let o = run_bin(t, "mdir");
        PathBuf::from(o.trim()).canonicalize().unwrap()
    };
    ok(&mut cargo(&a, &ta, &d.dir, &build), "A");
    let before = d.stats();
    ok(&mut cargo(&b, &tb, &d.dir, &build), "B");
    let after = d.stats();
    assert_eq!(printed(&ta), a.join("mdir").canonicalize().unwrap());
    assert_eq!(printed(&tb), b.join("mdir").canonicalize().unwrap());
    assert_eq!(compiled_delta(&after, &before), 1, "{before} -> {after}");
}

/// `gen` `include!`s a file from its OUT_DIR, which is inside the target dir; the remap
/// makes its outputs identical across target dirs, so a fresh target dir compiles nothing.
#[test]
fn fresh_target_dir_with_out_dir_include_is_shared() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let (a, b) = (w.target("a"), w.target("b"));
    ok(&mut cargo(&ws, &a, &d.dir, &["build", "-p", "gen"]), "A");
    let before = d.stats();
    ok(&mut cargo(&ws, &b, &d.dir, &["build", "-p", "gen"]), "B");
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{before} -> {after}");
    assert_eq!(delta(&after, &before, "hits"), 2, "{before} -> {after}");
    let rlib = |t: &Path| {
        let p = find_file(&t.join("debug"), &|n| {
            n.starts_with("libgen-") && n.ends_with(".rlib")
        })
        .expect("libgen rlib");
        std::fs::read(p).unwrap()
    };
    assert!(
        rlib(&a) == rlib(&b),
        "gen's rlib differs between target dirs"
    );
}

/// With the default jobserver (`cores` tokens, one pool with admission), every rustc a cargo
/// build runs through the daemon draws on the daemon's FIFO jobserver, not on cargo's own.
// Unix only: a FIFO jobserver, seen by a shell-script rustc.
#[cfg(unix)]
#[test]
fn cargo_builds_use_the_machine_jobserver() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    // A `RUSTC` that logs the make flags of each compile (not cargo's `___` probe, which never
    // reaches the daemon), then runs the real rustc.
    let log = w.root.join("makeflags.log");
    let shim = w.root.join("rustc-shim");
    std::fs::write(
        &shim,
        "#!/bin/sh\n\
         case \" $* \" in *' --crate-name ___ '*) ;; *' --crate-name '*) printf '%s\\n' \"$CARGO_MAKEFLAGS\" >> \"$SHIM_LOG\";; esac\n\
         exec rustc \"$@\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ok(
        cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "gen"])
            .env("RUSTC", &shim)
            .env("SHIM_LOG", &log),
        "build",
    );
    let s = d.stats();
    assert_eq!(n(&s, "local_cached"), 2, "{s}");
    let lines = std::fs::read_to_string(&log).unwrap();
    // Each compile's codegen loan of the daemon's first jobserver,
    // `jobserver-<pid>-<nanos hex>-0-loan-<slot>.fifo` (the pid and its creation time tell it
    // from an earlier daemon's).
    let pid = d.child.as_ref().unwrap().pid;
    let prefix = format!(
        "--jobserver-auth=fifo:{}",
        d.dir.join(format!("jobserver-{pid}-")).display()
    );
    let ours = |l: &str| -> Option<String> {
        let rest = &l[l.find(&prefix)? + prefix.len()..];
        let name = rest.split(' ').next()?;
        let (nanos, slot) = name.strip_suffix(".fifo")?.split_once("-0-loan-")?;
        let hex = |t: &str, radix| !t.is_empty() && t.chars().all(|c| c.is_digit(radix));
        (hex(nanos, 16) && hex(slot, 10)).then(|| name.to_string())
    };
    assert_eq!(lines.lines().count(), 2, "{lines}");
    let mut fifos = std::collections::BTreeSet::new();
    for l in lines.lines() {
        let fifo = ours(l);
        assert!(
            fifo.is_some(),
            "compile not on the machine jobserver: {l:?}"
        );
        fifos.extend(fifo);
        assert_eq!(l.matches("--jobserver-auth=").count(), 1, "{l:?}");
    }
    assert_eq!(fifos.len(), 2, "a loan per compile: {lines}");
}

/// The operator commands against a live daemon: status, stats, doctor, clean, stop (which
/// persists stats).
#[test]
fn cli_status_stats_doctor_clean_stop() {
    let w = World::new();
    let mut d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    ok(
        &mut cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "gen"]),
        "build",
    );

    let st = ok(&mut rf(&d.dir, &["status"]), "status");
    let st = text(&st.stdout);
    assert!(st.contains("slots"), "{st}");
    assert!(st.contains("store"), "{st}");
    let js = ok(&mut rf(&d.dir, &["status", "--json"]), "status --json");
    let js: Value = serde_json::from_slice(&js.stdout).unwrap();
    assert!(js["slots_total"].as_u64().unwrap() >= 1, "{js}");
    assert!(js["store_bytes"].as_u64().unwrap() > 0, "{js}");

    let doc = ok(
        rf(&d.dir, &["doctor"])
            .current_dir(&ws)
            .env("RUSTC_WRAPPER", BIN),
        "doctor",
    );
    let doc = text(&doc.stdout);
    for want in [
        "daemon",
        "writable",
        "clone",
        "rustc",
        "config",
        "store",
        "RUSTC_WRAPPER",
    ] {
        assert!(doc.contains(want), "doctor output lacks {want:?}:\n{doc}");
    }
    let wrapper_line = doc
        .lines()
        .find(|l| l.contains("RUSTC_WRAPPER:"))
        .unwrap_or_else(|| panic!("no RUSTC_WRAPPER line:\n{doc}"));
    assert!(
        wrapper_line.starts_with("ok") && wrapper_line.contains("RUSTC_WRAPPER: mmrc ("),
        "{wrapper_line}"
    );

    // An empty config: `clean` empties every `[[store]]` root, never the developer's.
    let config = d.dir.join("clean-config.toml");
    std::fs::write(&config, "").unwrap();
    let cl = ok(rf(&d.dir, &["clean"]).env("MMRC_CONFIG", &config), "clean");
    assert!(text(&cl.stdout).contains("freed"), "{}", text(&cl.stdout));
    let js = ok(&mut rf(&d.dir, &["status", "--json"]), "status --json");
    let js: Value = serde_json::from_slice(&js.stdout).unwrap();
    assert_eq!(js["store_bytes"], 0, "{js}");
    // After clean, a fresh target dir compiles again.
    let before = d.stats();
    ok(
        &mut cargo(&ws, &w.target("b"), &d.dir, &["build", "-p", "gen"]),
        "build after clean",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 2, "{before} -> {after}");

    d.stop();
    assert!(!d.socket().exists(), "socket left behind after stop");
    let saved: Value =
        serde_json::from_slice(&std::fs::read(d.dir.join("stats.json")).unwrap()).unwrap();
    assert_eq!(saved["local_cached"], after["local_cached"], "{saved}");
    // Without a daemon, `stats` reports the persisted counters; `status` fails.
    let o = ok(&mut rf(&d.dir, &["stats"]), "stats offline");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["local_cached"], after["local_cached"]);
    assert!(!rf(&d.dir, &["status"]).output().unwrap().status.success());
    // The harness's `stats` is the live daemon's: the saved counters would make every
    // "nothing changed" comparison hold with the daemon dead.
    let stale = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.stats()));
    assert!(stale.is_err(), "Daemon::stats answered with no daemon");
}

/// A real build's passthroughs reach `mmrc stats` under their reason. With
/// `CARGO_INCREMENTAL=1` cargo gives the workspace's own units `-C incremental`: each is an
/// `incremental` passthrough and counted under no other reason.
#[test]
fn passthroughs_counted_by_reason() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    ok(
        cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "gen"]).env("CARGO_INCREMENTAL", "1"),
        "incremental build",
    );
    let s = d.stats();
    let passthrough = n(&s, "passthrough");
    assert!(passthrough >= 1, "no passthrough: {s}");
    let reasons = s["passthrough_reasons"]
        .as_object()
        .unwrap_or_else(|| panic!("no passthrough_reasons: {s}"));
    for (reason, count) in reasons {
        let want = if reason == "incremental" {
            passthrough
        } else {
            0
        };
        assert_eq!(count.as_u64(), Some(want), "{reason}: {s}");
    }
    assert!(reasons.contains_key("incremental"), "{s}");
}

/// Every name a real run leaves in its state dir and its default
/// store is one `mmrc uninstall --purge` knows as mmrc's, so a task that adds a state
/// file without listing it (`uninstall::state_owned`) fails here, not at a user's purge.
#[test]
fn purge_knows_every_name_a_run_leaves() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let mut d = start_daemon(&dir);
    let ws = w.checkout("ws");
    ok(
        &mut cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "gen"]),
        "build",
    );
    ok(
        &mut rf_cargo(&ws, &d.dir, &["build", "-p", "gen"]),
        "mmrc cargo build",
    );
    ok(&mut rf(&d.dir, &["status"]), "status");
    ok(&mut rf(&d.dir, &["stats"]), "stats");
    let _ = rf(&d.dir, &["doctor"])
        .current_dir(&ws)
        .env("RUSTC_WRAPPER", BIN)
        .output()
        .unwrap();
    d.stop();
    let names = |p: &Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    // The harness's own: its daemon's program and stderr, and what `HOME` = the state dir puts
    // there.
    let harness = [
        "test-daemon",
        "test-daemon.log",
        ".config",
        ".cargo",
        ".rustup",
    ];
    let all = names(&dir);
    let stray: Vec<&String> = all
        .iter()
        .filter(|n| !harness.contains(&n.as_str()) && !mmrc::uninstall::state_owned(n))
        .collect();
    assert!(
        stray.is_empty(),
        "not known to uninstall --purge: {stray:?} (all: {all:?})"
    );
    let store = dir.join("store");
    let all = names(&store);
    let stray: Vec<&String> = all
        .iter()
        .filter(|n| !mmrc::uninstall::store_owned(n))
        .collect();
    assert!(stray.is_empty(), "store: {stray:?} (all: {all:?})");
    assert!(
        mmrc::fsutil::dir_marker_matches(&store, mmrc::store::STORE_MARKER),
        "the default store is marked: {all:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// The CARGO_HOME overlay

/// A checkout of the fixture whose `app` also depends on `regdep` 0.1.0 from a local registry
/// (a `.crate` file and its index, `cargo package`d here), with an extra member `showdir` that
/// bakes in and prints the package dir of its dependency `regdir` 0.1.0 (`regdir` gives it as
/// `links` metadata, as a -sys crate its include dir; `showdir`'s build script passes it on
/// with `rustc-env`), with a `Cargo.lock`, and a temp `CARGO_HOME` seeded by `cargo fetch`
/// (both extracted in it). Never the real `~/.cargo`.
fn registry_checkout(w: &World, name: &str) -> (PathBuf, PathBuf) {
    let root = &w.root;
    let home = root.join("seeded-cargo-home");
    let lr = root.join("local-registry");
    if !lr.exists() {
        std::fs::create_dir_all(lr.join("index/re/gd")).unwrap();
        for (krate, lib) in [
            (
                "regdep",
                "pub const FILE: &str = file!();\npub fn reg() -> u32 { 5 }\n",
            ),
            (
                "regdir",
                "pub const DIR: &str = env!(\"CARGO_MANIFEST_DIR\");\npub fn f() {}\n",
            ),
        ] {
            let src = root.join(format!("{krate}-src"));
            std::fs::create_dir_all(src.join("src")).unwrap();
            // `regdir` tells its dependents its package dir, as a -sys crate its include dir.
            let links = if krate == "regdir" {
                std::fs::write(
                    src.join("build.rs"),
                    "fn main() { println!(\"cargo:include={}\", \
                     std::env::var(\"CARGO_MANIFEST_DIR\").unwrap()); }\n",
                )
                .unwrap();
                "links = \"regdir\"\n"
            } else {
                ""
            };
            std::fs::write(
                src.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{krate}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                     description = \"test\"\nlicense = \"MIT\"\n{links}"
                ),
            )
            .unwrap();
            std::fs::write(src.join("src/lib.rs"), lib).unwrap();
            let mut pkg = Command::new("cargo");
            scrub(&mut pkg)
                .args(["package", "--no-verify", "--allow-dirty", "--offline", "-q"])
                .current_dir(&src)
                .env("CARGO_HOME", root.join("pkg-home"))
                .env("CARGO_TARGET_DIR", root.join("pkg-target"));
            ok(&mut pkg, "cargo package");
            let file = format!("{krate}-0.1.0.crate");
            let krate_path = root.join("pkg-target/package").join(&file);
            std::fs::copy(&krate_path, lr.join(&file)).unwrap();
            let sum = sha256_hex(&std::fs::read(&krate_path).unwrap());
            std::fs::write(
                lr.join("index/re/gd").join(krate),
                format!(
                    "{{\"name\":\"{krate}\",\"vers\":\"0.1.0\",\"deps\":[],\"cksum\":\"{sum}\",\
                     \"features\":{{}},\"yanked\":false}}\n"
                ),
            )
            .unwrap();
        }
    }
    let ws = w.checkout(name);
    std::fs::create_dir_all(ws.join(".cargo")).unwrap();
    std::fs::write(
        ws.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"lr\"\n[source.lr]\nlocal-registry = {:?}\n",
            lr.display().to_string()
        ),
    )
    .unwrap();
    let manifest = ws.join("app/Cargo.toml");
    let mut m = std::fs::read_to_string(&manifest).unwrap();
    m.push_str("regdep = \"0.1\"\n");
    std::fs::write(&manifest, m).unwrap();
    let top = ws.join("Cargo.toml");
    let m = std::fs::read_to_string(&top).unwrap();
    std::fs::write(
        &top,
        m.replacen("members = [", "members = [\"showdir\", ", 1),
    )
    .unwrap();
    std::fs::create_dir_all(ws.join("showdir/src")).unwrap();
    std::fs::write(
        ws.join("showdir/Cargo.toml"),
        "[package]\nname = \"showdir\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nregdir = \"0.1\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("showdir/build.rs"),
        "fn main() { println!(\"cargo:rustc-env=REGDIR={}\", \
         std::env::var(\"DEP_REGDIR_INCLUDE\").unwrap()); }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("showdir/src/lib.rs"),
        "pub const DIR: &str = env!(\"REGDIR\");\npub fn f() { regdir::f() }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("showdir/src/main.rs"),
        "fn main() { showdir::f(); println!(\"{}\", showdir::DIR); }\n",
    )
    .unwrap();
    for args in [
        &["generate-lockfile", "--offline"][..],
        &["fetch", "--locked"],
    ] {
        let mut c = Command::new("cargo");
        scrub(&mut c)
            .args(args)
            .current_dir(&ws)
            .env("CARGO_HOME", &home);
        ok(&mut c, args[0]);
    }
    (ws, home)
}

/// The `regdep` rlib under target dir `t`.
fn regdep_rlib(t: &Path) -> Vec<u8> {
    let p = find_file(&t.join("debug"), &|n| {
        n.starts_with("libregdep-") && n.ends_with(".rlib")
    })
    .expect("libregdep rlib");
    std::fs::read(p).unwrap()
}

/// A pool build (offline, so in a `CARGO_HOME` overlay, `regdep` linked into it) and a
/// plain build through the wrapper (the real `CARGO_HOME`) compile each unit once in total:
/// the overlay's paths key, and are remapped, as the real `CARGO_HOME`'s. A second pool build
/// in the warm slot runs no rustc at all.
#[test]
fn overlay_builds_share_keys_with_plain_builds() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, home) = registry_checkout(&w, "ws");
    let build = ["build", "-p", "app"];
    ok(
        rf_cargo(&ws, &d.dir, &build).env("CARGO_HOME", &home),
        "pool",
    );
    let pooled = d.stats();
    let units = compiled(&pooled);
    assert_eq!(units, APP_UNITS + 1, "{pooled}");
    let slots = pool_slots(&d.dir);
    assert_eq!(slots.len(), 1, "{slots:?}");
    let link = slots[0].with_extension("cargo-home");
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        home,
        "the run had an overlay; its link now names the real CARGO_HOME"
    );
    assert!(
        std::fs::read_dir(d.dir.join("cargo-home"))
            .unwrap()
            .next()
            .is_none(),
        "no overlay left"
    );
    // The next run (another overlay, through the same link) finds the slot up to date: cargo
    // records each registry package's path, which a per-run path would change every time.
    ok(
        rf_cargo(&ws, &d.dir, &build).env("CARGO_HOME", &home),
        "pool again",
    );
    let warm = d.stats();
    assert_eq!(pool_slots(&d.dir), slots);
    assert_eq!(
        n(&warm, "requests"),
        n(&pooled, "requests"),
        "{pooled} -> {warm}"
    );
    let pooled = warm;

    let plain = w.target("plain");
    ok(
        cargo(&ws, &plain, &d.dir, &build).env("CARGO_HOME", &home),
        "plain",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &pooled), 0, "{pooled} -> {after}");
    assert_eq!(delta(&after, &pooled, "hits"), units, "{pooled} -> {after}");
    let (a, b) = (regdep_rlib(&slots[0]), regdep_rlib(&plain));
    assert!(a == b, "regdep's rlib differs");
    let has = |hay: &[u8], s: &str| hay.windows(s.len()).any(|x| x == s.as_bytes());
    let real_src = home.join("registry").join("src").display().to_string();
    assert!(has(&a, &real_src), "remapped to the real CARGO_HOME");
    assert!(!has(&a, ".cargo-home"), "not the slot's link");
    let overlays = d.dir.join("cargo-home").display().to_string();
    assert!(!has(&a, &overlays), "not the overlay");
    assert_eq!(run_bin(&slots[0], "app"), APP_OUTPUT_V1);
}

/// 4 pool builds at once, each in its own slot and overlay: none waits on another's
/// package-cache lock, nor (the offline pre-check runs in the overlay too) on the
/// real `CARGO_HOME`'s, which the test holds throughout: the runs finish while it is held.
/// With the cargo shim on `PATH`, `mmrc cargo` runs the cargo behind it: the shim itself would
/// give the run the real `CARGO_HOME` back.
#[test]
fn concurrent_overlay_builds_never_wait_on_package_cache() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, home) = registry_checkout(&w, "ws");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join(".package-cache"))
        .unwrap();
    assert_eq!(mmrc::sys::flock_rc(&lock, mmrc::sys::LOCK_EX), 0);
    // As setup leaves it: the cargo shim first on PATH.
    #[cfg(unix)]
    let path = {
        let shim = w.root.join("shim");
        std::fs::create_dir_all(&shim).unwrap();
        std::os::unix::fs::symlink(BIN, shim.join("cargo")).unwrap();
        let old = std::env::var_os("PATH").unwrap();
        std::env::join_paths([shim].into_iter().chain(std::env::split_paths(&old))).unwrap()
    };
    let (done, finished) = std::sync::mpsc::channel::<()>();
    // Released after 120 s at the latest, so runs that wait on it still end.
    let holder = std::thread::spawn(move || {
        let waited_out = finished.recv_timeout(Duration::from_secs(120)).is_err();
        drop(lock);
        waited_out
    });
    let runs: Vec<Running> = (0..4)
        .map(|i| {
            let mut c = rf_cargo(&ws, &d.dir, &["build", "-p", "app"]);
            #[cfg(unix)]
            c.env("PATH", &path);
            spawn(c.env("CARGO_HOME", &home), &format!("pool {i}"))
        })
        .collect();
    for r in runs {
        let what = r.what.clone();
        let o = check(r.wait(), &what);
        let all = format!("{}{}", text(&o.stdout), text(&o.stderr));
        assert!(
            !all.contains("Blocking waiting for file lock on package cache"),
            "{what}: {all}"
        );
    }
    let _ = done.send(());
    assert!(
        !holder.join().unwrap(),
        "a run waited on the real CARGO_HOME's package-cache lock"
    );
    let slots = pool_slots(&d.dir);
    assert_eq!(slots.len(), 4, "{slots:?}");
    for s in &slots {
        assert_eq!(
            std::fs::read_link(s.with_extension("cargo-home")).unwrap(),
            home
        );
        assert_eq!(run_bin(s, "app"), APP_OUTPUT_V1);
    }
}

/// A registry package that has its own dir as a value (`regdir`), one it handed to a dependent
/// (`showdir`), and all built on them are compiled once for the slots of two checkouts: each slot
/// has a `CARGO_HOME` link of its own, but both find the package at its real place, as a plain
/// build does.
#[test]
fn slots_share_crates_that_name_their_package() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let build = ["build", "-p", "showdir"];
    let mut stats = Vec::new();
    for name in ["ws1", "ws2"] {
        let (ws, home) = registry_checkout(&w, name);
        ok(rf_cargo(&ws, &d.dir, &build).env("CARGO_HOME", &home), name);
        stats.push((d.stats(), home));
    }
    let [(first, home), (second, _)] = &stats[..] else {
        unreachable!()
    };
    assert_eq!(compiled_delta(second, first), 0, "{first} -> {second}");
    assert_eq!(delta(second, first, "hits"), compiled(first));
    let slots = pool_slots(&d.dir);
    assert_eq!(slots.len(), 2, "one of each checkout: {slots:?}");
    let real = home.join("registry").join("src").display().to_string();
    for s in &slots {
        let printed = run_bin(s, "showdir");
        assert!(printed.starts_with(&real), "{printed}");
        let rlib = find_file(&s.join("debug"), &|n| {
            n.starts_with("libregdir-") && n.ends_with(".rlib")
        });
        let rlib = std::fs::read(rlib.expect("libregdir rlib")).unwrap();
        assert!(
            !rlib.windows(11).any(|x| x == b".cargo-home"),
            "names a slot's link"
        );
    }
}

/// A workspace member's library that bakes in a path under the run's `CARGO_HOME` (`showdir`,
/// whose build script makes it from that variable), built in an overlay, names the slot's
/// link, though its key reads the link as the real `CARGO_HOME`. That entry is bound to the
/// overlay: a plain build (the real `CARGO_HOME`) is not served it, compiles it again, and its
/// binary prints the real path. An online run in the same slot has no overlay but keeps the
/// slot's link as `CARGO_HOME`, now naming the real home: cargo finds it fresh, and the
/// path its binary prints leads into the real home.
#[test]
fn overlay_output_naming_its_link_not_shared() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, home) = registry_checkout(&w, "ws");
    std::fs::write(
        ws.join("showdir/build.rs"),
        "fn main() {\n\
             let dir = std::env::var(\"DEP_REGDIR_INCLUDE\").unwrap();\n\
             let at = dir.find(&format!(\"registry{}src\", std::path::MAIN_SEPARATOR)).unwrap();\n\
             let home = std::path::PathBuf::from(std::env::var_os(\"CARGO_HOME\").unwrap());\n\
             println!(\"cargo:rustc-env=REGDIR={}\", home.join(&dir[at..]).display());\n\
         }\n",
    )
    .unwrap();
    let build = ["build", "-p", "showdir"];
    ok(
        rf_cargo(&ws, &d.dir, &build).env("CARGO_HOME", &home),
        "pool",
    );
    let slots = pool_slots(&d.dir);
    let link = slots[0].with_extension("cargo-home");
    let in_pool = run_bin(&slots[0], "showdir");
    assert!(
        in_pool.trim().starts_with(&link.display().to_string()),
        "{in_pool}"
    );
    let real = home.join("registry").join("src").display().to_string();
    let before = d.stats();
    let online = ["build", "-p", "showdir", "--config", "net.offline=false"];
    ok(
        rf_cargo(&ws, &d.dir, &online).env("CARGO_HOME", &home),
        "pool, online",
    );
    let after = d.stats();
    assert_eq!(pool_slots(&d.dir), slots, "the same slot");
    // The slot keeps its registry paths whether a run has an overlay or not, so no
    // rustc runs at the switch.
    assert_eq!(
        n(&after, "requests"),
        n(&before, "requests"),
        "{before} -> {after}"
    );
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        home,
        "the link names the real home"
    );
    let printed = run_bin(&slots[0], "showdir");
    assert_eq!(printed, in_pool);
    let resolved = std::fs::canonicalize(printed.trim()).unwrap();
    let real_dir = std::fs::canonicalize(&real).unwrap();
    assert!(resolved.starts_with(&real_dir), "{printed} -> {resolved:?}");
    let plain = w.target("plain");
    ok(
        cargo(&ws, &plain, &d.dir, &build).env("CARGO_HOME", &home),
        "plain",
    );
    let printed = run_bin(&plain, "showdir");
    assert!(printed.trim().starts_with(&real), "{printed}");
}

/// With a user remap of the real `CARGO_HOME` (`RUSTFLAGS`), a pool build (in an
/// overlay) writes `regdep` remapped as the user asked, as a plain build does, and the two
/// share it.
#[test]
fn user_remap_of_cargo_home_applies_in_overlay() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let (ws, home) = registry_checkout(&w, "ws");
    let flags = format!("--remap-path-prefix={}=/cargo", home.display());
    let build = ["build", "-p", "app"];
    ok(
        rf_cargo(&ws, &d.dir, &build)
            .env("CARGO_HOME", &home)
            .env("RUSTFLAGS", &flags),
        "pool",
    );
    let pooled = d.stats();
    let slots = pool_slots(&d.dir);
    let has = |hay: &[u8], s: &str| hay.windows(s.len()).any(|x| x == s.as_bytes());
    let a = regdep_rlib(&slots[0]);
    let sep = std::path::MAIN_SEPARATOR;
    assert!(
        has(&a, &format!("/cargo{sep}registry{sep}src")),
        "the user's remap applied in the overlay"
    );
    assert!(!has(&a, &home.join("registry").display().to_string()));
    let plain = w.target("plain");
    ok(
        cargo(&ws, &plain, &d.dir, &build)
            .env("CARGO_HOME", &home)
            .env("RUSTFLAGS", &flags),
        "plain",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &pooled), 0, "{pooled} -> {after}");
    assert!(regdep_rlib(&plain) == a, "regdep's rlib differs");
}

/// Encryption at rest end to end: with `encrypt_cache = true` every compile is stored sealed,
/// no store file in the plain tree and none holding the plaintext of an output; another target
/// dir hits and its binary runs; the key is a 0600 file in the state dir (test builds never
/// use the Keychain), and `uninstall --purge` knows it and the sealed tree. With the key store
/// locked, builds miss (nothing stored, nothing broken) and `doctor` says why.
#[test]
fn encrypted_store_end_to_end() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    write_config_in(
        &dir,
        "encrypt_cache = true\nlog = \"info,mmrc::daemon::ingest=debug\"\n",
    );
    let ws = w.checkout("ws");
    let mut d = start_daemon(&dir);
    ok(
        &mut cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "app"]),
        "build a",
    );
    let before = d.stats();
    ok(
        &mut cargo(&ws, &w.target("b"), &d.dir, &["build", "-p", "app"]),
        "build b",
    );
    let after = d.stats();
    let mut logs = d.log();
    for f in std::fs::read_dir(d.dir.join("logs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        logs.push_str(&std::fs::read_to_string(f.path()).unwrap_or_default());
    }
    let unstored: Vec<&str> = logs.lines().filter(|l| l.contains("not stored")).collect();
    // A unit build a left unstored because an input changed while it compiled (the racy
    // check, which a loaded machine can trip) compiles again; every other unit hits.
    let racy = before["racy_skips"].as_u64().unwrap();
    assert!(racy <= 1, "{before}\n{unstored:#?}");
    assert_eq!(
        delta(&after, &before, "hits") + racy,
        APP_UNITS,
        "{before} -> {after}\n{unstored:#?}"
    );
    assert_eq!(compiled_delta(&after, &before), racy, "{before} -> {after}");
    assert_eq!(run_bin(&w.target("b"), "app"), APP_OUTPUT_V1);
    let st = ok(&mut rf(&d.dir, &["status"]), "status");
    assert!(
        text(&st.stdout).contains("encryption on"),
        "{}",
        text(&st.stdout)
    );
    d.stop();

    let store = dir.join("store");
    let files = |p: &Path| -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut todo = vec![p.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_type().unwrap().is_dir() {
                    todo.push(e.path());
                } else {
                    out.push(e.path());
                }
            }
        }
        out
    };
    for part in ["blobs", "entries", "manifests"] {
        assert!(files(&store.join(part)).is_empty(), "plain {part}");
    }
    let sealed = files(&store.join(mmrc::store::SEALED));
    assert!(sealed.len() >= 3 * APP_UNITS as usize, "{sealed:?}");
    let app = format!("debug/app{}", std::env::consts::EXE_SUFFIX);
    let app = std::fs::read(w.target("b").join(app)).unwrap();
    let probe = &app[app.len() / 2..app.len() / 2 + 64];
    for f in &sealed {
        let raw = std::fs::read(f).unwrap();
        assert!(raw.starts_with(&mmrc::seal::MAGIC), "{}", f.display());
        assert!(
            !raw.windows(64).any(|x| x == probe),
            "{} holds app's bytes",
            f.display()
        );
    }
    let key = dir.join(mmrc::cachekey::CACHE_KEY_FILE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert!(mmrc::sys::fs::others_can_write(&key).unwrap().is_none());
    assert!(mmrc::uninstall::state_owned(mmrc::cachekey::CACHE_KEY_FILE));
    assert!(mmrc::uninstall::store_owned(mmrc::store::SEALED));

    // The key store locked: misses, and doctor says why.
    let mut d = start_daemon_with(
        Path::new(BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &[("MMRC_TEST_CACHE_KEY_LOCKED", std::ffi::OsStr::new("1"))],
    );
    let before = d.stats();
    ok(
        &mut cargo(&ws, &w.target("c"), &d.dir, &["build", "-p", "app"]),
        "build c",
    );
    let after = d.stats();
    assert_eq!(delta(&after, &before, "hits"), 0, "{before} -> {after}");
    assert_eq!(n(&after, "store_errors"), 0, "{after}");
    assert_eq!(run_bin(&w.target("c"), "app"), APP_OUTPUT_V1);
    let doc = ok(
        rf(&d.dir, &["doctor"])
            .current_dir(&ws)
            .env("RUSTC_WRAPPER", BIN),
        "doctor",
    );
    let doc = text(&doc.stdout);
    let line = doc
        .lines()
        .find(|l| l.contains("encryption:"))
        .unwrap_or_else(|| panic!("no encryption line:\n{doc}"));
    assert!(
        line.starts_with("warn") && line.contains("cannot be read now") && line.contains("miss"),
        "{line}"
    );
    d.stop();
    assert_eq!(files(&store.join(mmrc::store::SEALED)).len(), sealed.len());
}

/// `mmrc priority <folder>`: with one slot and three builds queued already, the build in that
/// folder is done first, though it came last, has as many compiles and was queued before the
/// folder was named; `off` ends it.
#[test]
fn the_folder_put_first_is_built_before_the_others() {
    const CRATES: usize = 10;
    let w = World::new();
    let dir = w.rf_dir("rf");
    write_config_in(&dir, "cores = 1\n");
    let d = start_daemon(&dir);
    let workspace = |name: &str| {
        let ws = w.root.join(name);
        for i in 0..CRATES {
            let c = ws.join(format!("c{i}"));
            std::fs::create_dir_all(c.join("src")).unwrap();
            let toml = format!("[package]\nname = \"{name}-c{i}\"\nedition = \"2021\"\n");
            std::fs::write(c.join("Cargo.toml"), toml).unwrap();
            std::fs::write(c.join("src/lib.rs"), format!("pub fn f{i}() {{}}\n")).unwrap();
        }
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"c*\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        ws
    };
    let build = |ws: &Path| {
        // More jobs than a small machine has cores, so that enough of them queue.
        let args = ["build", "--workspace", "-j8"];
        let mut c = cargo(ws, &ws.join("target"), &d.dir, &args);
        c.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        c.spawn().unwrap()
    };
    let says = |args: &[&str]| {
        let o = rf(&d.dir, args).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        String::from_utf8(o.stdout).unwrap()
    };
    let first = workspace("first");
    let at = first.to_str().unwrap();
    assert!(says(&["priority"]).contains("no folder goes first"));
    let mut others: Vec<_> = ["a", "b", "c"].map(|n| build(&workspace(n))).into();
    let until = Instant::now() + Duration::from_secs(120);
    let waiting = || {
        let v: Value = serde_json::from_str(&says(&["status", "--json"])).unwrap();
        v["waiting"].as_u64().unwrap_or(0)
    };
    while waiting() < 12 {
        assert!(Instant::now() < until, "the others never queued");
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut own = build(&first);
    let had = waiting();
    while waiting() <= had {
        assert!(
            Instant::now() < until,
            "the first folder's build never queued"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(says(&["priority", at]).contains("go first on this machine"));
    assert!(says(&["priority"]).contains("first goes first, until changed"));
    assert!(own.wait().unwrap().success());
    let done = others
        .iter_mut()
        .filter_map(|c| c.try_wait().unwrap())
        .count();
    assert_eq!(done, 0, "it took its turns with the others");
    for mut c in others {
        assert!(c.wait().unwrap().success());
    }
    assert!(says(&["priority", "off"]).contains("no longer go first"));
    assert!(says(&["priority", "--json"]).contains("null"));
}
