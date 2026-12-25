//! mmrc's rustc link (`~/.mmrc/libexec/rustc`, cargo's `build.rustc`): real `cargo` with an
//! empty `RUSTC_WRAPPER` still compiles through mmrc; `MMRC_DISABLE=1` runs the real rustc;
//! the link never runs itself; and the daemon finds compiles that ran outside mmrc.
//!
//! The "real" rustc is a logging fake on `PATH` that runs the toolchain's rustc: each call is
//! a line `<MMRC_WRAPPED>|<args>`, written in one append, so concurrent compiles' lines stay whole.

use crate::common;

use common::harness::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The toolchain's own rustc, beside the cargo that built these tests.
fn toolchain_rustc() -> PathBuf {
    Path::new(env!("CARGO")).with_file_name(mmrc::sys::fs::exe_name("rustc"))
}

/// A link to the program `target` at `link`: a symlink on Unix; on Windows, which takes a
/// program's name from the path it was run as, a hard link.
fn link_to(target: &Path, link: &Path) {
    #[cfg(unix)]
    mmrc::sys::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    common::program::link_program(target, link);
}

/// `dirs`, then the system's, as a `PATH`.
fn path_of(dirs: &[&Path]) -> String {
    let system: Vec<PathBuf> = if cfg!(windows) {
        let root =
            PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()));
        vec![root.join("System32"), root]
    } else {
        vec!["/usr/bin".into(), "/bin".into()]
    };
    let all = dirs.iter().map(|d| d.to_path_buf()).chain(system);
    std::env::join_paths(all).unwrap().into_string().unwrap()
}

/// The logging rustc: its log and the real rustc are constants put in front. On Unix it becomes
/// the real rustc; on Windows it runs it and exits with its code.
const LOGGING_RUSTC: &str = r#"
use std::io::Write;
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let line = format!("{}|{}\n", std::env::var("MMRC_WRAPPED").unwrap_or_default(), args.join(" "));
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(LOG).unwrap();
    f.write_all(line.as_bytes()).unwrap();
    drop(f);
    let mut c = std::process::Command::new(REAL);
    c.args(&args);
    #[cfg(unix)]
    panic!("{}", std::os::unix::process::CommandExt::exec(&mut c));
    #[cfg(windows)]
    std::process::exit(c.status().unwrap().code().unwrap_or(1));
}
"#;

struct Link {
    /// The fake rustc's dir (first on `PATH`) and its log.
    fakebin: PathBuf,
    log: PathBuf,
    /// `<home>/.mmrc/libexec/rustc` → the built mmrc.
    link: PathBuf,
    /// A cargo home whose config names the link as `build.rustc`.
    cargo_home: PathBuf,
}

impl Link {
    fn new(root: &Path, home: &Path) -> Link {
        let fakebin = root.join("fakebin");
        std::fs::create_dir_all(&fakebin).unwrap();
        let log = root.join("rustc.log");
        let fake = fakebin.join(mmrc::sys::fs::exe_name("rustc"));
        common::program::build(
            &[("LOG", &log), ("REAL", &toolchain_rustc())],
            LOGGING_RUSTC,
            &fake,
        );
        let link = home
            .join(".mmrc/libexec")
            .join(mmrc::sys::fs::exe_name("rustc"));
        std::fs::create_dir_all(link.parent().unwrap()).unwrap();
        link_to(Path::new(BIN), &link);
        // On Windows setup also puts mmrc in its bin dir, by which the link names mmrc.
        #[cfg(windows)]
        link_to(Path::new(BIN), &home.join(".mmrc/bin/mmrc.exe"));
        let cargo_home = root.join("cargo-home");
        std::fs::create_dir_all(&cargo_home).unwrap();
        std::fs::write(
            cargo_home.join("config.toml"),
            format!(
                "[build]\nrustc = {}\n",
                toml_edit::Value::from(link.display().to_string())
            ),
        )
        .unwrap();
        Link {
            fakebin,
            log,
            link,
            cargo_home,
        }
    }

    fn path(&self) -> String {
        path_of(&[&self.fakebin])
    }

    /// The fake rustc.
    fn fake(&self) -> PathBuf {
        self.fakebin.join(mmrc::sys::fs::exe_name("rustc"))
    }

    /// The real cargo (no rustup proxy, so no `RUSTUP_TOOLCHAIN`), with `RUSTC_WRAPPER` empty,
    /// against the daemon of state dir `dir`.
    fn cargo(&self, ws: &Path, target: &Path, dir: &Path, args: &[&str]) -> Command {
        let mut c = plain_cargo_at(Path::new(env!("CARGO")), ws, target, args);
        test_home(&mut c, dir);
        c.env("CARGO_HOME", &self.cargo_home)
            .env("MMRC_DIR", dir)
            .env("MMRC_AUTOSTART", "0")
            .env("PATH", self.path())
            .env("RUSTC_WRAPPER", "")
            .env_remove("RUSTUP_TOOLCHAIN");
        c
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// An agent's `RUSTC_WRAPPER= cargo build`: cargo runs `build.rustc`, the link, which
/// compiles through the daemon; every rustc that ran was run by mmrc.
#[test]
fn empty_rustc_wrapper_still_compiles_through_mmrc() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let l = Link::new(&w.root, &d.dir);
    let ws = w.checkout("ws");
    ok(
        &mut l.cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "app"]),
        "build",
    );
    let s = d.stats();
    assert_eq!(compiled(&s), APP_UNITS, "{s}");
    assert_eq!(n(&s, "local_cached"), APP_UNITS, "{s}");
    let calls = l.calls();
    let compiles: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("--crate-name") && !c.contains("___"))
        .collect();
    assert!(compiles.len() >= APP_UNITS as usize, "{calls:#?}");
    for c in &compiles {
        assert!(
            c.starts_with("1|"),
            "a compile no mmrc ran: {c}\n{calls:#?}"
        );
    }
    assert_eq!(run_bin(&w.target("a"), "app"), APP_OUTPUT_V1);

    // Another target dir: every unit from the store, rustc not run for any.
    let before = d.stats();
    ok(
        &mut l.cargo(&ws, &w.target("b"), &d.dir, &["build", "-p", "app"]),
        "build b",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{after}");
    assert_eq!(delta(&after, &before, "hits"), APP_UNITS, "{after}");
}

/// `MMRC_DISABLE=1`, the one way around mmrc: the link runs the real rustc, the daemon
/// hears of nothing. `RUSTC` set for cargo goes around the link (and is what the daemon
/// looks for).
#[test]
fn opt_out_runs_the_real_rustc() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let l = Link::new(&w.root, &d.dir);
    let ws = w.checkout("ws");
    let before = d.stats();
    ok(
        l.cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "app"])
            .env("MMRC_DISABLE", "1"),
        "build",
    );
    let after = d.stats();
    assert_eq!(compiled_delta(&after, &before), 0, "{after}");
    assert_eq!(delta(&after, &before, "hits"), 0, "{after}");
    assert!(
        l.calls().iter().any(|c| c.contains("--crate-name app")),
        "{:#?}",
        l.calls()
    );
    assert_eq!(run_bin(&w.target("a"), "app"), APP_OUTPUT_V1);

    std::fs::remove_file(&l.log).unwrap();
    ok(
        l.cargo(&ws, &w.target("b"), &d.dir, &["build", "-p", "app"])
            .env("RUSTC", l.fake()),
        "build with RUSTC",
    );
    let calls = l.calls();
    assert!(
        calls.iter().all(|c| c.starts_with('|')),
        "RUSTC ran through mmrc: {calls:#?}"
    );
    assert_eq!(compiled_delta(&d.stats(), &after), 0);
}

/// The link handed to the wrapper as its rustc, or run as the rustc mmrc ran, runs the real
/// one; with no rustc but mmrc's own links to find, it says so at once instead of looping.
#[test]
fn link_runs_the_real_rustc_and_never_itself() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let l = Link::new(&w.root, &dir);
    let mmrc = |args: &[&str], path: &str| {
        let mut c = Command::new(args[0]);
        scrub(&mut c);
        test_home(&mut c, &dir);
        c.args(&args[1..])
            .env("MMRC_DIR", &dir)
            .env("MMRC_AUTOSTART", "0")
            .env("PATH", path)
            .env_remove("RUSTUP_TOOLCHAIN");
        c
    };
    let link = l.link.to_str().unwrap();
    // `mmrc <link> -vV`: the wrapper puts the real rustc in the link's place.
    let o = ok(&mut mmrc(&[BIN, link, "-vV"], &l.path()), "mmrc <link> -vV");
    assert!(text(&o.stdout).starts_with("rustc "), "{}", text(&o.stdout));
    assert_eq!(l.calls(), ["1|-vV"]);
    // Run as the rustc mmrc ran: the real one directly.
    let o = ok(
        mmrc(&[link, "-V"], &l.path()).env("MMRC_WRAPPED", "1"),
        "<link> -V",
    );
    assert!(text(&o.stdout).starts_with("rustc "), "{}", text(&o.stdout));
    assert_eq!(l.calls().last().unwrap(), "1|-V");
    // `+toolchain` taken as rustup's proxy takes it: a toolchain path.
    let tc = w.root.join("tc");
    std::fs::create_dir_all(tc.join("bin")).unwrap();
    link_to(
        &l.fake(),
        &tc.join("bin").join(mmrc::sys::fs::exe_name("rustc")),
    );
    let plus = format!("+{}", tc.display());
    ok(
        &mut mmrc(&[link, &plus, "-vV"], &path_of(&[])),
        "+toolchain",
    );
    assert_eq!(l.calls().last().unwrap(), "1|-vV");

    // Only mmrc's links to find: exit 127 with the reason, at once.
    let other = w.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    link_to(&l.link, &other.join(mmrc::sys::fs::exe_name("rustc")));
    let path = path_of(&[l.link.parent().unwrap(), &other]);
    let started = Instant::now();
    let o = run(
        mmrc(&[link, "-vV"], &path).env("CARGO_HOME", w.root.join("none")),
        "<link> without a rustc",
    );
    assert_eq!(o.status.code(), Some(127), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("no rustc found"),
        "{}",
        text(&o.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(30));
}

/// One machine's summary, from `mmrc farm status --json`.
fn my_summary(dir: &Path) -> (String, Value) {
    let o = ok(&mut rf(dir, &["farm", "status", "--json"]), "farm status");
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let me = v["me"].as_str().unwrap_or_default().to_string();
    let s = v["machines"]
        .as_array()
        .and_then(|m| m.iter().find(|r| r["relation"] == "me"))
        .map(|r| r["summary"].clone())
        .unwrap_or(Value::Null);
    (me, s)
}

/// A rustc no mmrc ran, under a cargo: one farm problem naming the cargo's dir and how many,
/// and a job row `outside mmrc`. One mmrc ran (its marker) is not counted.
#[test]
fn compiles_outside_mmrc_are_found() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let d = start_daemon_with(
        Path::new(BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &[("MMRC_TEST_UNMANAGED_UNDER", w.root.as_os_str())],
    );
    // A "cargo" running two long "rustc", one as mmrc's: on Unix through `sh -c`, small C
    // programs of those names (a copy of a system binary is killed on macOS); on Windows
    // programs of those names.
    let bin = w.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let proj = w.root.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let rustc = bin.join(mmrc::sys::fs::exe_name("rustc"));
    let mut c = Command::new(bin.join(mmrc::sys::fs::exe_name("cargo")));
    #[cfg(unix)]
    {
        for (name, src) in [
            (
                "cargo",
                "#include <stdlib.h>\nint main(int c, char **v) { return c > 1 ? system(v[1]) : 0; }\n",
            ),
            (
                "rustc",
                "#include <stdlib.h>\n#include <unistd.h>\n\
                 int main(int c, char **v) { sleep(c > 1 ? atoi(v[1]) : 60); return 0; }\n",
            ),
        ] {
            let c = w.root.join(format!("{name}.c"));
            std::fs::write(&c, src).unwrap();
            ok(
                Command::new("cc").arg("-o").arg(bin.join(name)).arg(&c),
                "cc",
            );
        }
        c.arg(format!(
            "'{r}' 120 & MMRC_WRAPPED=1 '{r}' 120 & wait",
            r = rustc.display()
        ));
    }
    #[cfg(windows)]
    {
        common::program::place(
            "fn main() {\n    let rustc = std::env::args_os().nth(1).unwrap();\n    \
             let run = |wrapped: bool| {\n        let mut c = std::process::Command::new(&rustc);\n        \
             c.arg(\"120\");\n        if wrapped {\n            c.env(\"MMRC_WRAPPED\", \"1\");\n        }\n        \
             c.spawn().unwrap()\n    };\n    let (mut a, mut b) = (run(false), run(true));\n    \
             let _ = (a.wait(), b.wait());\n}\n",
            &bin.join("cargo.exe"),
        );
        common::program::place(
            "fn main() {\n    let secs = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(60);\n    \
             std::thread::sleep(std::time::Duration::from_secs(secs));\n}\n",
            &rustc,
        );
        c.arg(&rustc);
    }
    // Named as the test daemon's: the machine's own daemon leaves them to it.
    scrub(&mut c)
        .env("MMRC_DIR", &d.dir)
        .env("RUSTC_WRAPPER", "");
    c.current_dir(&proj);
    let _cargo = spawn(&mut c, "fake cargo");

    let deadline = Instant::now() + DAEMON_PATIENCE;
    let (me, summary) = loop {
        let (me, s) = my_summary(&d.dir);
        let found = s["problems"]
            .as_array()
            .is_some_and(|p| p.iter().any(|p| p["code"] == "outside_mmrc"));
        if found && s["outside_jobs"] == 1 {
            break (me, s);
        }
        assert!(Instant::now() < deadline, "never found: {s}\n{}", d.log());
        std::thread::sleep(Duration::from_millis(500));
    };
    let p = summary["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "outside_mmrc")
        .unwrap();
    // What made it one: the variables it had, and the command that ran it.
    let t = p["text"].as_str().unwrap();
    assert!(
        t.starts_with(
            "1 rustc process ran outside mmrc in …/proj (RUSTC_WRAPPER=\"\" CARGO_HOME=\""
        ) && t.ends_with("; run by `cargo`)"),
        "{p}"
    );
    assert!(p["fix"].as_str().unwrap().contains("MMRC_DISABLE=1"), "{p}");
    let o = ok(
        &mut rf(&d.dir, &["farm", "details", &me, "--json"]),
        "farm details",
    );
    let det: Value = serde_json::from_slice(&o.stdout).unwrap();
    let outside: Vec<&Value> = det["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|j| j["state"] == "outside mmrc")
        .collect();
    assert_eq!(outside.len(), 1, "{det}");
    assert!(
        outside[0]["origin"].as_str().unwrap().ends_with(":proj"),
        "{det}"
    );
    // Logged with the whole path, once.
    let logs: String = std::fs::read_dir(d.dir.join("logs"))
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    assert_eq!(logs.matches("rustc outside mmrc in").count(), 1, "{logs}");
}
