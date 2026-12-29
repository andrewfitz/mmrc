//! Cargo commands for another platform, run on the farm's machine of that platform, end to end:
//! `mmrc cargo` and its daemon on a machine that plays another host (`MMRC_TEST_HOST_TRIPLE`),
//! and a peer that is what this machine really is, so all it builds and runs is real.

use crate::common;

#[cfg(unix)]
use common::harness::spawn;
use common::harness::{self, BIN, Daemon, git, rf, run, start_daemon_with, status_json, text};
use common::loopback::{CLIENT_HOST, PEER_HOST, PeerWorld};
use mmrc::spawn::LongChild;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(120);

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !f() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// This machine's platform.
const TARGET: &str = env!("BUILD_TARGET_TRIPLE");

/// A platform this machine is not, which the client says it is: on a Mac the other Mac, as only a
/// Mac builds for one.
fn other() -> &'static str {
    match TARGET {
        "aarch64-apple-darwin" => "x86_64-apple-darwin",
        "x86_64-apple-darwin" => "aarch64-apple-darwin",
        _ => "riscv64gc-unknown-linux-gnu",
    }
}

/// The client (its daemon a process of its own) and, unless it is alone, the peer.
struct Two {
    client: Daemon,
    dir: PathBuf,
    peer: Option<(PathBuf, LongChild)>,
    w: PeerWorld,
    /// The host the client says it is.
    host: &'static str,
}

impl Drop for Two {
    fn drop(&mut self) {
        let _ = run(&mut rf(&self.dir, &["stop"]), "mmrc stop");
        if let Some((_, c)) = &mut self.peer {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(c) = &mut self.client.child {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Two {
    /// The client and a peer with `peer_toml` in its config.
    fn start(peer_toml: &str) -> Two {
        Two::start_with(peer_toml, |_| Vec::new())
    }

    /// [`Two::start`], with what `env` says of the peer's dir in its daemon's environment.
    fn start_with(peer_toml: &str, env: impl Fn(&Path) -> Vec<(&'static str, String)>) -> Two {
        Two::start_on(other(), peer_toml, env)
    }

    /// The client and a peer of the same platform, which the client takes for idle and itself
    /// for full, `mode` its `mmrc offload`.
    fn alike(mode: &str) -> Two {
        let two = Two::start_on(TARGET, "", |_| Vec::new());
        let o = run(&mut rf(&two.dir, &["offload", mode]), "mmrc offload");
        assert!(o.status.success(), "{}", text(&o.stderr));
        two
    }

    /// [`Two::alike`] for tests, with `peer_toml` in the peer's config and what `env` says of the
    /// peer's dir in its daemon's environment; the client has the tools `have`.
    #[cfg(unix)]
    fn alike_with(
        have: &str,
        peer_toml: &str,
        env: impl Fn(&Path) -> Vec<(&'static str, String)>,
    ) -> Two {
        let two = Two::start_on(TARGET, peer_toml, env);
        std::fs::write(tools_of(&two.dir), have).unwrap();
        let o = run(&mut rf(&two.dir, &["offload", "tests"]), "mmrc offload");
        assert!(o.status.success(), "{}", text(&o.stderr));
        two
    }

    /// What `mmrc farm status` says.
    #[cfg(unix)]
    fn farm(&self) -> String {
        let o = run(&mut rf(&self.dir, &["farm", "status"]), "mmrc farm status");
        text(&o.stdout).to_string()
    }

    fn start_on(
        host: &'static str,
        peer_toml: &str,
        env: impl Fn(&Path) -> Vec<(&'static str, String)>,
    ) -> Two {
        let w = PeerWorld::new();
        let p = w.peer(
            PEER_HOST,
            &format!("cores = 4\nmin_free_bytes = 0\n{peer_toml}"),
        );
        let more = env(&p);
        let mut env = vec![("SHELL", "/bin/sh"), ("MMRC_TEST_RUNS", "")];
        env.extend(more.iter().map(|(k, v)| (*k, v.as_str())));
        let child = w.start_daemon(&p, &env);
        let at = PeerWorld::address(&p.join("state"));
        PeerWorld::introduce(&w.client_dir(), &PeerWorld::key_of(&p.join("state")), at);
        let two = Two::client(w, Some((p, child)), host);
        wait_until("the client is connected to its peer", || {
            status_json(&two.dir).is_some_and(|s| {
                let p = &s["peers"][0];
                p["state"] == "connected" && !p["load_age_ms"].is_null()
            })
        });
        two
    }

    /// The client in a farm of its own.
    fn alone() -> Two {
        Two::client(PeerWorld::new(), None, other())
    }

    fn client(w: PeerWorld, peer: Option<(PathBuf, LongChild)>, host: &'static str) -> Two {
        let dir = w.client_dir();
        std::fs::create_dir_all(&dir).unwrap();
        harness::write_config_in(&dir, "cores = 2\nmin_free_bytes = 0\nfarm_port = 0\n");
        Two {
            client: Two::client_daemon(&dir, host),
            dir,
            peer,
            w,
            host,
        }
    }

    fn client_daemon(dir: &Path, host: &str) -> Daemon {
        let hangs = drive_hangs(dir);
        let tools = tools_of(dir);
        let moves = moves_of(dir);
        let env = [
            ("MMRC_TEST_MOVES", moves.as_os_str()),
            ("MMRC_TEST_DRIVE_HANGS", hangs.as_os_str()),
            ("MMRC_TEST_TOOLS", tools.as_os_str()),
            ("MMRC_TEST_HOST", OsStr::new(CLIENT_HOST)),
            ("MMRC_TEST_HOST_TRIPLE", OsStr::new(host)),
            ("MMRC_TEST_RUNS", OsStr::new("")),
            ("MMRC_TEST_ALWAYS_OFFLOAD", OsStr::new("1")),
            ("MMRC_TEST_STALL_MS", OsStr::new("3000")),
        ];
        start_daemon_with(Path::new(BIN), dir, &dir.join("daemon.sock"), dir, &env)
    }

    /// The peer's daemon is gone at once, as with its power, and the client saw it.
    fn peer_goes(&mut self) {
        let (_, c) = self.peer.as_mut().unwrap();
        let _ = c.kill();
        let _ = c.wait();
        wait_until("the client lost its peer", || {
            status_json(&self.dir).is_some_and(|s| s["peers"][0]["state"] != "connected")
        });
    }

    /// `mmrc cargo <args>` in `ws` on the client.
    fn cargo(&self, ws: &Path, args: &[&str]) -> Command {
        let mut c = rf(&self.dir, &["cargo"]);
        c.args(args)
            .current_dir(ws)
            .env("MMRC_TEST_HOST_TRIPLE", self.host)
            .env("MMRC_TEST_RUNS", "")
            .env("MMRC_AUTOSTART", "0")
            // This test's own cargo's.
            .env_remove("CARGO");
        c
    }

    /// `ws` made here: a git checkout of a package `app` with a program, a library and a test
    /// that says where it runs.
    fn checkout(&self, name: &str) -> PathBuf {
        let ws = self.w.root.path().canonicalize().unwrap().join(name);
        for (p, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [workspace]\n",
            ),
            (".gitignore", "/target\n/big\n"),
            ("src/lib.rs", "pub fn seven() -> u32 { 7 }\n"),
            (
                "src/main.rs",
                "use std::io::Read;\nfn main() {\n    let mut s = String::new();\n    \
                 std::io::stdin().read_to_string(&mut s).unwrap();\n    \
                 let args: Vec<String> = std::env::args().skip(1).collect();\n    \
                 println!(\"app {} {args:?} {s:?}\", app::seven());\n    \
                 std::process::exit(app::seven() as i32 - 7);\n}\n",
            ),
            (
                "tests/it.rs",
                "#[test]\nfn it() {\n    println!(\"away={:?}\", std::env::var(\"MMRC_AWAY\"));\n    \
                 println!(\"in={}\", std::env::current_dir().unwrap().display());\n    \
                 println!(\"data={}\", std::fs::read_to_string(\"data dir/a b.txt\").unwrap());\n    \
                 assert_eq!(app::seven(), 7);\n}\n",
            ),
            ("data dir/a b.txt", "one"),
            ("big/left.bin", "not for others"),
        ] {
            let at = ws.join(p);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
        git(&ws, &["init", "-q"]);
        ws
    }

    /// What `mmrc offload` says: why a command stayed.
    fn why(&self) -> String {
        let o = run(&mut rf(&self.dir, &["offload"]), "mmrc offload");
        text(&o.stdout).to_string()
    }

    /// The files in the copies of checkouts on the peer.
    fn files_there(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut dirs = self.copies();
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                match e.path().is_dir() {
                    true => dirs.push(e.path()),
                    false => out.push(e.path()),
                }
            }
        }
        out
    }

    /// The copies of checkouts on the peer.
    fn copies(&self) -> Vec<PathBuf> {
        let (p, _) = self.peer.as_ref().unwrap();
        let mut out = Vec::new();
        let mut dirs = vec![p.clone()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                let at = e.path();
                if at.file_name().is_some_and(|n| n == "t") && at.with_file_name("used").exists() {
                    out.push(at);
                } else if at.is_dir() && !at.is_symlink() {
                    dirs.push(at);
                }
            }
        }
        out
    }
}

/// Its output, and its exit code.
fn said(c: &mut Command) -> (Option<i32>, String, String) {
    let o = run(c, "mmrc cargo");
    (o.status.code(), text(&o.stdout), text(&o.stderr))
}

fn target() -> String {
    format!("--target={TARGET}")
}

/// `cargo test` for the peer's platform runs there on a copy, prints here with the paths of
/// here, and exits as the tests did; a changed file is all that goes again.
#[test]
fn tests_run_on_the_machine_of_their_platform() {
    let two = Two::start("");
    let ws = two.checkout("my app");
    let args = ["test", &target(), "--test", "it", "--", "--nocapture"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("away=Ok(\"1\")"), "{out}\n{err}");
    assert!(out.contains(&format!("in={}\n", ws.display())), "{out}");
    assert!(out.contains("data=one"), "{out}");
    assert!(
        err.contains(&format!("mmrc: on {PEER_HOST} ({TARGET})")),
        "{err}"
    );
    assert!(
        err.contains(&format!("Compiling app v0.1.0 ({})", ws.display())),
        "{err}"
    );
    assert!(!ws.join("target").exists(), "nothing was built here");
    let copies = two.copies();
    assert_eq!(copies.len(), 1, "{copies:?}");
    let there = copies[0].join(ws.strip_prefix("/").unwrap_or(&ws));
    if cfg!(unix) {
        assert!(there.join("src/lib.rs").is_file(), "{}", there.display());
        assert!(!there.join("big").exists(), "git ignores it");
    }

    // Nothing changed: nothing is built.
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("Compiling"), "{err}");

    // What it is told goes along, and a failure is a failure.
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { 8 }\n").unwrap();
    std::fs::write(ws.join("data dir/a b.txt"), "two").unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(101), "{out}\n{err}");
    assert!(out.contains("data=two"), "{out}");
    assert_eq!(two.copies().len(), 1);

    // A file that is gone here is gone there.
    std::fs::remove_file(ws.join("tests/it.rs")).unwrap();
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(101), "{err}");
    assert!(err.contains("no test target named `it`"), "{err}");
}

/// A link in the project to a folder outside it does not keep the command here: what it leads to
/// goes along. One to a folder too big to go is named and left out.
#[cfg(unix)]
#[test]
fn a_link_out_of_the_project_goes_with_what_it_leads_to() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let docs = ws.with_file_name("docs");
    std::fs::create_dir_all(docs.join("in")).unwrap();
    std::fs::write(docs.join("in/a.txt"), "seven").unwrap();
    std::os::unix::fs::symlink(&docs, ws.join("docs")).unwrap();
    let big = ws.with_file_name("big one");
    std::fs::create_dir_all(&big).unwrap();
    let f = std::fs::File::create(big.join("f")).unwrap();
    f.set_len(65 << 20).unwrap();
    std::os::unix::fs::symlink(&big, ws.join("data")).unwrap();
    std::fs::write(
        ws.join("tests/link.rs"),
        "#[test]\nfn it() {\n    let t = std::fs::read_to_string(\"docs/in/a.txt\");\n    \
         assert_eq!(t.unwrap(), \"seven\");\n}\n",
    )
    .unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &["test", &target(), "--test", "link"]));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&format!("mmrc: on {PEER_HOST} (")), "{err}");
    let named = format!("{} stays here", ws.join("data").display());
    assert!(err.contains(&named), "{err}");
}

/// Tests the machine of their platform refuses end with its reason: nothing is built here,
/// where they would not run, and no line says they are there.
#[cfg(unix)]
#[test]
fn tests_a_machine_refuses_end_with_its_reason() {
    let two = Two::start("");
    let ws = two.checkout("app");
    // A name no copy takes, as Windows could not.
    std::fs::write(ws.join("a:b"), "").unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &["test", &target()]));
    assert_eq!(code, Some(101), "{out}\n{err}");
    assert!(err.contains(&format!("not on {PEER_HOST}: ")), "{err}");
    assert!(err.contains("NOT RUN"), "{err}");
    assert!(!err.contains(&format!("mmrc: on {PEER_HOST}")), "{err}");
    assert!(!err.contains("is one but is away"), "{err}");
    assert!(!err.contains("Compiling"), "{err}");
    // A build is as good from here.
    let (code, _, err) = said(&mut two.cargo(&ws, &["build", &target()]));
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("cross-compiled here"), "{err}");
}

/// `cargo check` for the peer's platform runs there too: its build scripts find that machine's C
/// compiler. What it says comes back, and one whose result is for here stays.
#[test]
fn a_check_runs_on_the_machine_of_its_platform() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let there = format!("mmrc: on {PEER_HOST} ({TARGET})");
    let (code, out, err) = said(&mut two.cargo(&ws, &["check", &target()]));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&there), "{err}");
    assert!(!ws.join("target").exists(), "nothing was built here");
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { true }\n").unwrap();
    let (code, _, err) = said(&mut two.cargo(&ws, &["check", &target()]));
    assert_eq!(code, Some(101), "{err}");
    assert!(err.contains("mismatched types"), "{err}");
    let json = ["check", &target(), "--message-format=json"];
    let (_, _, err) = said(&mut two.cargo(&ws, &json));
    assert!(!err.contains(&there), "{err}");
}

/// `cargo run` gets its arguments and stdin there, and its exit code comes back.
#[test]
fn a_program_runs_there_with_its_input() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let input = two.w.root.path().join("input");
    std::fs::write(&input, "typed").unwrap();
    let mut c = two.cargo(&ws, &["run", &target(), "--", "a", "b c"]);
    c.stdin(std::fs::File::open(&input).unwrap());
    let o = c.output().unwrap();
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(0), "{out}\n{err}");
    assert_eq!(out, "app 7 [\"a\", \"b c\"] \"typed\"\n", "{err}");
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { 10 }\n").unwrap();
    let (code, _, err) = said(&mut two.cargo(&ws, &["run", "-q", &target()]));
    assert_eq!(code, Some(3), "{err}");
}

/// A command that says nothing for longer than the watchdog's patience runs to its end.
#[test]
fn a_quiet_command_is_waited_for() {
    let two = Two::start("");
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("src/main.rs"),
        "fn main() {\n    std::thread::sleep(std::time::Duration::from_secs(8));\n    \
         println!(\"slept\");\n}\n",
    )
    .unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &["run", "-q", &target()]));
    assert_eq!((code, out.as_str()), (Some(0), "slept\n"), "{err}");
}

/// `cargo build` there leaves its files here where a build here would have: the program runs.
#[test]
fn a_build_comes_back_into_the_target_dir() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let (code, out, err) = said(&mut two.cargo(&ws, &["build", "--release", &target()]));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(out, "", "cargo's messages are not the user's");
    let exe = format!("app{}", std::env::consts::EXE_SUFFIX);
    let app = ws.join("target").join(TARGET).join("release").join(exe);
    let o = Command::new(&app).arg("x").output().unwrap();
    assert_eq!(text(&o.stdout), "app 7 [\"x\"] \"\"\n");
    let lib = app.with_file_name("libapp.rlib");
    assert!(lib.is_file(), "{}", lib.display());

    // The user's own JSON messages name the files here.
    let args = ["build", "--release", &target(), "--message-format=json"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains("\"compiler-artifact\""), "{out}");
    if cfg!(unix) {
        assert!(out.contains(app.to_str().unwrap()), "{out}");
    }

    // An error shows with the paths of here.
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { \"7\" }\n").unwrap();
    let (code, _, err) = said(&mut two.cargo(&ws, &["build", &target()]));
    assert_eq!(code, Some(101), "{err}");
    assert!(err.contains("mismatched types"), "{err}");
}

/// A build whose files are more than the cache here may hold comes back all the same.
#[test]
fn a_build_larger_than_the_cache_comes_back() {
    let two = Two::start("");
    let toml = "cores = 2\nmin_free_bytes = 0\nfarm_port = 0\ncache_size_gb = 0\n";
    harness::write_config_in(&two.dir, toml);
    wait_until("the cache holds nothing", || {
        status_json(&two.dir).is_some_and(|s| s["storage"]["cache_budget"] == 0)
    });
    let ws = two.checkout("app");
    let args = ["test", "--no-run", &target()];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(!err.contains("lost"), "{err}");
    let debug = ws.join("target").join(TARGET).join("debug");
    let exe = format!("app{}", std::env::consts::EXE_SUFFIX);
    assert!(debug.join(exe).is_file(), "{err}");
    let deps = std::fs::read_dir(debug.join("deps")).unwrap().count();
    assert!(deps >= 3, "the test programs too: {deps}");
}

/// `--target-dir` says where the files a build there leaves go here.
#[test]
fn a_build_comes_back_into_the_target_dir_it_names() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let args = ["build", "--target-dir", "out/here", &target()];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(two.copies().len(), 1, "built there: {err}");
    let exe = format!("app{}", std::env::consts::EXE_SUFFIX);
    let app = ws.join("out/here").join(TARGET).join("debug").join(exe);
    let o = Command::new(&app).arg("x").output().unwrap();
    assert_eq!(text(&o.stdout), "app 7 [\"x\"] \"\"\n");
    assert!(!ws.join("target").exists(), "{err}");
}

/// A build there reads nothing of what is piped into it: in a shell's `while read` loop that is
/// the loop's.
#[test]
fn a_build_leaves_its_input_unread() {
    use std::io::Seek;
    let two = Two::start("");
    let ws = two.checkout("app");
    let input = two.w.root.path().join("input");
    std::fs::write(&input, "next\n").unwrap();
    let mut f = std::fs::File::open(&input).unwrap();
    let mut c = two.cargo(&ws, &["build", &target()]);
    // The same open file: what the command reads moves this one too.
    c.stdin(f.try_clone().unwrap());
    let o = c.output().unwrap();
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert_eq!(two.copies().len(), 1, "built there: {err}");
    assert_eq!(f.stream_position().unwrap(), 0, "{err}");
}

/// A checkout goes though a submodule of it isn't checked out (an empty directory, of which git
/// lists `./`).
#[test]
fn a_checkout_goes_without_a_submodule_that_is_not_there() {
    let two = Two::start("");
    let ws = two.checkout("app");
    std::fs::create_dir_all(ws.join("deps/sub")).unwrap();
    let link = "160000,0123456789012345678901234567890123456789,deps/sub";
    git(&ws, &["update-index", "--add", "--cacheinfo", link]);
    let (code, out, err) = said(&mut two.cargo(&ws, &["build", &target()]));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert_eq!(two.copies().len(), 1, "built there: {err}");
}

/// A package outside the checkout goes along with it.
#[test]
fn a_path_dependency_outside_the_checkout_goes_along() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let dep = ws.with_file_name("dep");
    std::fs::create_dir_all(dep.join("src")).unwrap();
    std::fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(dep.join("src/lib.rs"), "pub const N: u32 = 7;\n").unwrap();
    let manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\ndep = {{ path = \"../dep\" }}\n"),
    )
    .unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { dep::N }\n").unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &["test", &target(), "--test", "it"]));
    assert_eq!(code, Some(0), "{out}\n{err}");
}

/// `cargo nextest` for a machine without it: installed there first, or, where nothing may be
/// installed, not run there and said why.
#[cfg(unix)]
#[test]
fn a_missing_nextest_is_installed_where_the_command_goes() {
    const INSTALLER: &str = "#!/bin/sh
mkdir -p \"$4/bin\"
printf '#!/bin/sh\\necho \"nextest there: $*\"\\n' > \"$4/bin/$5\"
chmod +x \"$4/bin/$5\"
";
    for (toml, runs) in [("auto_install = true\n", true), ("", false)] {
        let two = Two::start_with(toml, |p| {
            let cargo = p.join("installer");
            common::program::script(&cargo, INSTALLER);
            vec![
                ("MMRC_TEST_CARGO", cargo.display().to_string()),
                ("MMRC_TEST_EXTRAS", "cargo-nextest".into()),
            ]
        });
        let ws = two.checkout("app");
        let (code, out, err) = said(&mut two.cargo(&ws, &["nextest", "run", &target()]));
        if runs {
            assert_eq!(code, Some(0), "{out}\n{err}");
            assert!(out.contains("nextest there: nextest run"), "{out}\n{err}");
        } else {
            assert!(!out.contains("nextest there"), "{out}\n{err}");
            let how = format!("`mmrc farm install {PEER_HOST}` adds it");
            assert!(err.contains(&how), "{err}");
        }
    }
}

/// Without a machine of that platform the tests are built here, and that they did not run is
/// said and is a failure; so it is when that machine takes no commands.
#[test]
fn tests_nobody_can_run_are_built_and_fail() {
    for two in [Two::alone(), Two::start("accept_commands = false\n")] {
        let ws = two.checkout("app");
        let (code, out, err) = said(&mut two.cargo(&ws, &["test", &target()]));
        assert_eq!(code, Some(101), "{out}\n{err}");
        assert!(err.contains("NOT RUN"), "{err}");
        assert!(!out.contains("test result"), "{out}");
        if two.peer.is_some() {
            assert!(err.contains(&format!("{PEER_HOST} is one but")), "{err}");
            assert!(two.copies().is_empty());
        }
        // A build is a build.
        let (code, _, err) = said(&mut two.cargo(&ws, &["build", &target()]));
        assert_eq!(code, Some(0), "{err}");
        assert!(err.contains("cross-compiled here"), "{err}");
    }
}

/// Tests wait for the machine of their platform while it is away for a moment only, and run
/// there once it is back. One that stays away is still known, also by a daemon that never
/// reached it.
#[test]
fn tests_wait_for_a_machine_that_comes_back() {
    let mut two = Two::start("");
    let ws = two.checkout("app");
    let p = two.peer.as_ref().unwrap().0.clone();
    // Back at the address the client knows.
    let port = PeerWorld::address(&p.join("state")).port();
    harness::write_config_in(
        &p.join("home"),
        &format!(
            "accept_toolchain_installs = false\ncores = 4\nmin_free_bytes = 0\nfarm_port = {port}\n"
        ),
    );
    two.peer_goes();
    let mut c = two.cargo(&ws, &["test", &target()]);
    c.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let waiting = std::thread::spawn(move || said(&mut c));
    std::thread::sleep(Duration::from_secs(2));
    assert!(!waiting.is_finished(), "it waits");
    let env = [("SHELL", "/bin/sh"), ("MMRC_TEST_RUNS", "")];
    let child = two.w.start_daemon(&p, &env);
    two.peer = Some((p, child));
    let (code, out, err) = waiting.join().unwrap();
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("test result: ok"), "{out}");
    let line = format!("waiting for {PEER_HOST} (");
    assert_eq!(err.matches(&line).count(), 1, "{err}");
    assert!(!err.contains("NOT RUN"), "{err}");

    two.peer_goes();
    let o = run(&mut rf(&two.dir, &["stop"]), "mmrc stop");
    assert!(o.status.success(), "{}", text(&o.stderr));
    if let Some(c) = &mut two.client.child {
        let _ = c.wait();
    }
    two.client = Two::client_daemon(&two.dir, two.host);
    let (code, out, err) = said(&mut two.cargo(&ws, &["test", &target()]));
    assert_eq!(code, Some(101), "{out}\n{err}");
    assert!(
        err.contains(&format!("{PEER_HOST} is one but is away")),
        "{err}"
    );
}

/// The end of the `mmrc cargo` that asked ends the command there, and all it started.
#[cfg(unix)]
#[test]
fn an_interrupted_command_ends_there() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let pid_file = two.w.root.path().join("pid");
    std::fs::write(
        ws.join("src/main.rs"),
        format!(
            "fn main() {{\n    std::fs::write({:?}, std::process::id().to_string()).unwrap();\n    \
             std::thread::sleep(std::time::Duration::from_secs(600));\n}}\n",
            pid_file.display().to_string()
        ),
    )
    .unwrap();
    let mut c = spawn(&mut two.cargo(&ws, &["run", &target()]), "mmrc cargo run");
    let mut pid = 0;
    wait_until("the program runs", || {
        pid = (std::fs::read_to_string(&pid_file).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        pid != 0
    });
    c.child.kill().unwrap();
    // SAFETY: signal 0 only asks whether it exists.
    wait_until("it ended", || unsafe { libc::kill(pid, 0) } != 0);
}

/// The names of the build tools the machine of state dir `dir` has, a line each.
fn tools_of(dir: &Path) -> PathBuf {
    dir.join("tools-here")
}

/// What a command says that runs on the idle machine.
fn sent() -> String {
    format!("mmrc: on {PEER_HOST}: no slot is free here")
}

/// With no slot free here, tests run on an idle machine of the same platform where the user
/// lets them, and `cargo check` without being told: what they print names the paths of here.
#[test]
fn a_full_machine_leaves_its_commands_to_an_idle_one() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    let args = ["test", "--test", "it", "--", "--nocapture"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(out.contains("away=Ok(\"1\")"), "{out}\n{err}");
    assert!(out.contains(&format!("in={}\n", ws.display())), "{out}");
    assert!(!ws.join("target").exists(), "nothing was built here");

    // Without that choice only what compiles goes.
    let o = run(&mut rf(&two.dir, &["offload", "default"]), "mmrc offload");
    assert!(o.status.success());
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("away=Err"), "{out}\n{err}");
    let (code, _, err) = said(&mut two.cargo(&ws, &["check"]));
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    let mut off = two.cargo(&ws, &["check"]);
    let (_, _, err) = said(off.env("MMRC_OFFLOAD", "off"));
    assert!(!err.contains(&sent()), "{err}");
}

/// While this file is there, the drive with the storage of the client in `dir` hangs.
fn drive_hangs(dir: &Path) -> PathBuf {
    dir.join("drive-hangs")
}

/// Names a file to remove or save as the files of a command of the client in `dir` are sent.
fn moves_of(dir: &Path) -> PathBuf {
    dir.join("moves")
}

/// A file of the project that goes or is saved between the look at it and its sending (what an
/// editor or a test writes for a moment) does not keep the command here: it runs there with the
/// files as they are by then.
#[test]
fn a_file_that_goes_as_it_is_sent_keeps_no_command_here() {
    let two = Two::start("");
    let ws = two.checkout("app");
    let args = ["test", &target(), "--test", "it", "--", "--nocapture"];
    let runs_there = |moves: String, data: &str| {
        std::fs::write(moves_of(&two.dir), moves).unwrap();
        let (code, out, err) = said(&mut two.cargo(&ws, &args));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(out.contains("away=Ok(\"1\")"), "{out}\n{err}");
        assert!(out.contains(data), "{out}\n{err}");
        assert!(!moves_of(&two.dir).exists(), "nothing moved");
    };
    let brief = ws.join("src/lib.rs.tmp.1");
    std::fs::write(&brief, "for a moment").unwrap();
    runs_there(brief.display().to_string(), "data=one");
    let there = two.files_there();
    assert!(!there.iter().any(|p| p.ends_with("lib.rs.tmp.1")));

    let data = ws.join("data dir/a b.txt");
    std::fs::write(&data, "two").unwrap();
    runs_there(format!("{}\nthree", data.display()), "data=three");
}

/// The drive here hangs as a command is about to be read and sent (macOS holds what opens a file
/// there until a dialog is answered): it runs here instead of waiting for the drive, the next
/// ones don't try, and none is held against the project once the drive answers.
#[test]
fn a_drive_that_hangs_keeps_commands_here() {
    let two = Two::alike("checks");
    let ws = two.checkout("app");
    let hung = || {
        let s = status_json(&two.dir);
        s.is_some_and(|s| !s["storage"]["drive_hung_secs"].is_null())
    };
    let hangs = drive_hangs(&two.dir);
    std::fs::write(&hangs, "").unwrap();
    let (code, _, err) = said(&mut two.cargo(&ws, &["check"]));
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(err.contains("has not answered for"), "{err}");
    assert!(err.contains("running it here"), "{err}");
    assert!(hung());
    let (code, _, err) = said(&mut two.cargo(&ws, &["check"]));
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains(&sent()), "{err}");
    std::fs::remove_file(&hangs).unwrap();
    wait_until("the drive answers", || !hung());
    let (code, _, err) = said(&mut two.cargo(&ws, &["check"]));
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(!err.contains("running it here"), "{err}");
}

/// What fails there runs here too, and counts as it ends here; the compiler's errors are taken
/// from there once they were the same on both.
#[test]
fn what_fails_there_runs_here_too() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    let again = "running it here to be sure";
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { 8 }\n").unwrap();
    let args = ["test", "--test", "it"];
    for _ in 0..2 {
        let (code, out, err) = said(&mut two.cargo(&ws, &args));
        assert_eq!(code, Some(101), "{out}\n{err}");
        assert!(err.contains(&sent()) && err.contains(again), "{err}");
    }
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { \"7\" }\n").unwrap();
    for sure in [false, true] {
        let (code, _, err) = said(&mut two.cargo(&ws, &args));
        assert_eq!(code, Some(101), "{err}");
        assert!(err.contains("mismatched types"), "{err}");
        assert_eq!(err.contains(again), !sure, "{err}");
    }

    // One that works only here is right, and stays here.
    std::fs::write(ws.join("src/lib.rs"), "pub fn seven() -> u32 { 7 }\n").unwrap();
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    assert!(std::env::var(\"MMRC_AWAY\").is_err());\n}\n",
    )
    .unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains("works here and not on"), "{err}");
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains(&sent()), "{err}");
}

/// A test that writes into the checkout does so here.
#[test]
fn a_test_that_writes_into_the_checkout_runs_here() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    std::fs::write(\"made.txt\", \"new\").unwrap();\n}\n",
    )
    .unwrap();
    let args = ["test", "--test", "it"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(
        err.contains("changes files of the checkout (made.txt)"),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(ws.join("made.txt")).unwrap(), "new");
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains(&sent()), "{err}");
}

/// What tests write where git ignores it is no change of the checkout, in a plain folder too:
/// they are not run again, and go there again.
#[test]
fn a_test_that_writes_where_git_ignores_it_stays_there() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::write(ws.join(".gitignore"), "/target\n/big\n*.made\n").unwrap();
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    std::fs::write(\"a.made\", \"new\").unwrap();\n}\n",
    )
    .unwrap();
    for plain in [false, true] {
        if plain {
            std::fs::rename(ws.join(".git"), ws.with_file_name("app.git")).unwrap();
        }
        let (code, out, err) = said(&mut two.cargo(&ws, &["test", "--test", "it"]));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(err.contains(&sent()), "{err}\n{}", two.why());
        assert!(!err.contains("running it here"), "{err}");
        assert!(!ws.join("a.made").exists(), "it ran here too: {err}");
    }
}

/// A command that changes `Cargo.lock` runs here too, and the next one goes there again.
#[test]
fn a_command_that_updates_the_lock_file_keeps_no_other_here() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    let l = std::fs::read_to_string(\"Cargo.lock\").unwrap();\n    \
         std::fs::write(\"Cargo.lock\", l + \"\\n\").unwrap();\n}\n",
    )
    .unwrap();
    for _ in 0..2 {
        let (code, out, err) = said(&mut two.cargo(&ws, &["test", "--test", "it"]));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(err.contains(&sent()), "{err}\n{}", two.why());
        assert!(err.contains("it updates Cargo.lock"), "{err}");
    }
}

/// A workspace below the checkout's top goes with its lock file and its cargo config, which git
/// ignores: cargo there would else make another lock file.
#[test]
fn a_workspace_in_the_checkout_goes_with_its_ignored_lock_file() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    let fuzz = ws.join("fuzz");
    std::fs::create_dir_all(fuzz.join("src")).unwrap();
    std::fs::create_dir_all(fuzz.join(".cargo")).unwrap();
    for (p, text) in [
        (
            "Cargo.toml",
            "[package]\nname = \"fuzz\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [workspace]\n\n[dependencies]\napp = { path = \"..\" }\n",
        ),
        (".gitignore", "/target\n/Cargo.lock\n/.cargo\n"),
        (".cargo/config.toml", "[env]\nOF = \"the config\"\n"),
        (
            "src/lib.rs",
            "#[test]\nfn it() {\n    println!(\"{} of={}\", app::seven(), env!(\"OF\"));\n}\n",
        ),
    ] {
        std::fs::write(fuzz.join(p), text).unwrap();
    }
    let args = ["test", "--lib", "--", "--nocapture"];
    let (code, out, err) = said(&mut two.cargo(&fuzz, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("7 of=the config"), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(!err.contains("running it here"), "{err}");
    let there = two.files_there();
    assert!(
        there.iter().any(|f| f.ends_with("fuzz/Cargo.lock")),
        "{there:#?}"
    );
    assert!(!err.contains("git ignores"), "it was made there: {err}");
}

/// Tests that read a variable of here go where the checkout's cargo config sets the same.
#[test]
fn a_variable_the_config_sets_too_keeps_no_test_here() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::create_dir_all(ws.join(".cargo")).unwrap();
    std::fs::write(ws.join(".cargo/config.toml"), "[env]\nAPP_DB = \"file\"\n").unwrap();
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    println!(\"db={:?}\", std::env::var(\"APP_DB\"));\n}\n",
    )
    .unwrap();
    let args = ["test", "--test", "it", "--", "--nocapture"];
    for (value, goes) in [("file", true), ("other", false)] {
        let mut c = two.cargo(&ws, &args);
        let (code, out, err) = said(c.env("APP_DB", value));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(out.contains(&format!("db=Ok({value:?})")), "{out}\n{err}");
        assert_eq!(err.contains(&sent()), goes, "{err}\n{}", two.why());
    }
}

/// Tests that read a variable set only here stay here.
#[test]
fn a_test_that_reads_a_variable_of_here_stays() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    println!(\"db={:?}\", std::env::var(\"APP_DB\"));\n}\n",
    )
    .unwrap();
    let args = ["test", "--test", "it", "--", "--nocapture"];
    let mut c = two.cargo(&ws, &args);
    let (code, out, err) = said(c.env("APP_DB", "here"));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(out.contains("db=Ok(\"here\")"), "{out}\n{err}");
    assert!(!err.contains(&sent()), "{err}");
    let (_, out, err) = said(&mut two.cargo(&ws, &args));
    assert!(out.contains("db=Err"), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
}

/// A project that takes a package of the checkout beside it goes with it, also where its copies
/// go by a name of their own.
#[test]
fn a_checkout_beside_it_goes_along() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    let core = ws.with_file_name("core");
    std::fs::create_dir_all(core.join("src")).unwrap();
    std::fs::write(
        core.join("Cargo.toml"),
        "[package]\nname = \"beside\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(core.join("src/lib.rs"), "pub const N: u32 = 7;\n").unwrap();
    git(&core, &["init", "-q"]);
    let manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!("{manifest}\n[dependencies]\nbeside = {{ path = \"../core\" }}\n"),
    )
    .unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn seven() -> u32 { beside::N }\n",
    )
    .unwrap();
    let args = ["test", "--test", "it", "--", "--nocapture"];
    for plain in [false, true] {
        if plain {
            std::fs::rename(ws.join(".git"), ws.with_file_name("app.git")).unwrap();
        }
        let (code, out, err) = said(&mut two.cargo(&ws, &args));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(err.contains(&sent()), "{err}\n{}", two.why());
        assert!(out.contains("away=Ok(\"1\")"), "{out}\n{err}");
        let cwd = format!("in={}\n", ws.display());
        assert!(out.contains(&cwd), "{out}\n{err}");
    }
}

/// Files git ignores go along where the sources name them; with an `.env` file it stays.
#[test]
fn ignored_files_that_tests_read_go_along() {
    let two = Two::alike("tests");
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    let big = std::path::Path::new(\"big/left.bin\").exists();\n    \
         println!(\"big={big} other={}\", std::fs::exists(concat!(\"oth\", \"er.bin\")).unwrap());\n}\n",
    )
    .unwrap();
    std::fs::write(ws.join(".gitignore"), "/target\n/big\n/other.bin\n.env\n").unwrap();
    std::fs::write(ws.join("other.bin"), "").unwrap();
    let args = ["test", "--test", "it", "--", "--nocapture"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    let there = two.files_there();
    assert!(
        out.contains("big=true other=false"),
        "{out}\n{err}\n{there:#?}"
    );

    std::fs::write(ws.join(".env"), "KEY=1\n").unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub const E: &str = \".env\";\npub fn seven() -> u32 { 7 }\n",
    )
    .unwrap();
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(!err.contains(&sent()), "{err}");
    assert!(out.contains("other=true"), "{out}");
}

/// Copies of a project in plain folders share one copy there too, from a folder in them as well.
#[test]
fn snapshots_share_a_copy_there() {
    let two = Two::alike("tests");
    let root = two.w.root.path().canonicalize().unwrap().join("snaps");
    let args = ["test", "--", "--nocapture"];
    for (i, name) in ["one", "two"].into_iter().enumerate() {
        let ws = root.join(name);
        for (p, text) in [
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n",
            ),
            (
                "a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("a/src/lib.rs", ""),
            (
                "a/tests/it.rs",
                "#[test]\nfn it() {\n    \
                 println!(\"in={}\", std::env::current_dir().unwrap().display());\n    \
                 println!(\"clip={}\", std::fs::read_to_string(\"../media/clip\").unwrap());\n}\n",
            ),
            ("../media/clip", "seven"),
            // Read by nobody here.
            (
                ".agents/x/.cargo/config.toml",
                &format!("# {}\n", ws.display()),
            ),
        ] {
            let at = ws.join(p);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
        // The large files, once for all of them.
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("media"), ws.join("media")).unwrap();
        #[cfg(not(unix))]
        {
            std::fs::create_dir(ws.join("media")).unwrap();
            std::fs::write(ws.join("media/clip"), "seven").unwrap();
        }
        let (code, out, err) = said(&mut two.cargo(&ws.join("a"), &args));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(err.contains(&sent()), "{err}\n{}", two.why());
        assert!(
            out.contains(&format!("in={}\n", ws.join("a").display())),
            "{out}"
        );
        assert!(out.contains("clip=seven"), "{out}");
        assert_eq!(two.copies().len(), 1);
        assert_eq!(err.contains("Compiling a v"), i == 0, "built once: {err}");
    }
}

/// The worktrees of a checkout share one copy there, each shown its own paths.
#[test]
fn worktrees_share_a_copy_there() {
    let two = Two::alike("tests");
    let main = two.checkout("app");
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "one"]);
    let args = ["test", "--test", "it", "--", "--nocapture"];
    for (i, name) in ["wt-a", "wt-b"].into_iter().enumerate() {
        let ws = main.with_file_name(name);
        git(
            &main,
            &["worktree", "add", "-q", "--detach", &format!("../{name}")],
        );
        let (code, out, err) = said(&mut two.cargo(&ws, &args));
        assert_eq!(code, Some(0), "{out}\n{err}");
        assert!(err.contains(&sent()), "{err}\n{}", two.why());
        assert!(out.contains(&format!("in={}\n", ws.display())), "{out}");
        assert_eq!(two.copies().len(), 1);
        assert_eq!(err.contains("Compiling app"), i == 0, "built once: {err}");
    }
}

/// A test that fails for want of a library there is told apart: the library is named, one notice
/// offers to install it, a yes does so with that machine's package manager, and the command goes
/// there again at once.
#[cfg(unix)]
#[test]
fn a_library_that_is_missing_there_is_named_and_installed() {
    let two = Two::alike_with("cmake\nffmpeg\n", "", |p| {
        let here = tools_of(p);
        std::fs::write(&here, "cmake\n").unwrap();
        let brew = p.join("brew");
        let does = format!(
            "#!/bin/sh\necho \"$*\" >> '{0}.log'\n[ \"$*\" = 'install ffmpeg' ] && echo ffmpeg >> \
             '{0}'\n",
            here.display()
        );
        common::program::script(&brew, &does);
        vec![
            ("MMRC_TEST_TOOLS", here.display().to_string()),
            ("MMRC_TEST_MANAGER", brew.display().to_string()),
        ]
    });
    let there = tools_of(&two.peer.as_ref().unwrap().0);
    wait_until("they are compared", || {
        two.farm().contains("missing ffmpeg: commands that need it")
    });
    let ws = two.checkout("app");
    let test = format!(
        "#[test]\nfn it() {{\n    let away = std::env::var(\"MMRC_AWAY\").is_ok();\n    let have = \
         std::fs::read_to_string({there:?}).unwrap();\n    assert!(!away || \
         have.contains(\"ffmpeg\"), \"The system library `libavcodec` was not found\");\n}}\n"
    );
    std::fs::write(ws.join("tests/it.rs"), test).unwrap();
    let args = ["test", "--test", "it"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(
        err.contains(&format!("{PEER_HOST} is missing ffmpeg")),
        "{err}"
    );
    // It stays here meanwhile.
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains(&sent()), "{err}");
    let why = two.why();
    assert!(why.contains("until ffmpeg is there"), "{why}");
    let farm = two.farm();
    assert!(
        farm.contains("missing ffmpeg: 1 command stays here"),
        "{farm}"
    );
    let how = format!("mmrc farm install {PEER_HOST} ffmpeg");
    assert!(farm.contains(&how), "{farm}");

    let args_of = |more: &[&str]| -> Vec<String> {
        let words = ["farm", "install", PEER_HOST, "ffmpeg"];
        words.iter().chain(more).map(|w| w.to_string()).collect()
    };
    let yes = args_of(&["--yes"]);
    let yes: Vec<&str> = yes.iter().map(String::as_str).collect();
    let (code, out, err) = said(&mut rf(&two.dir, &yes));
    assert_eq!(code, Some(0), "{out}\n{err}");
    wait_until("the notice goes", || !two.farm().contains("ffmpeg"));
    let log = std::fs::read_to_string(format!("{}.log", there.display())).unwrap();
    assert_eq!(log, "install ffmpeg\n");
    let (code, _, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains(&sent()), "at once: {err}\n{}", two.why());
    assert!(!err.contains("not on"), "{err}");
}

/// A machine that takes no actions from others installs nothing for them.
#[cfg(unix)]
#[test]
fn a_view_only_machine_installs_nothing_for_others() {
    let two = Two::alike_with("ffmpeg\n", "remote_admin = false\n", |p| {
        let here = tools_of(p);
        std::fs::write(&here, "").unwrap();
        let brew = p.join("brew");
        common::program::script(&brew, "#!/bin/sh\ntouch \"$0.ran\"\n");
        vec![
            ("MMRC_TEST_TOOLS", here.display().to_string()),
            ("MMRC_TEST_MANAGER", brew.display().to_string()),
        ]
    });
    wait_until("they are compared", || {
        two.farm().contains("missing ffmpeg")
    });
    let how = format!("Run `mmrc install ffmpeg` on {PEER_HOST}");
    assert!(two.farm().contains(&how), "{}", two.farm());
    let (code, _, err) = said(&mut rf(
        &two.dir,
        &["farm", "install", PEER_HOST, "ffmpeg", "--yes"],
    ));
    assert_ne!(code, Some(0), "{err}");
    assert!(err.contains("remote_admin = false"), "{err}");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!two.peer.as_ref().unwrap().0.join("brew.ran").exists());
}

/// With `auto_install` on, a machine that lacks a tool another has downloads it, checked, and the
/// commands it runs for others find it.
#[cfg(unix)]
#[test]
fn a_tool_that_is_missing_there_comes_by_itself() {
    let two = Two::alike_with("cmake\n", "auto_install = true\n", |p| {
        let here = tools_of(p);
        std::fs::write(&here, "").unwrap();
        let from = p.join("made/cmake-0/bin");
        std::fs::create_dir_all(&from).unwrap();
        let does = "#!/bin/sh\necho the cmake mmrc brought\n";
        common::program::script(&from.join("cmake"), does);
        let archive = p.join("cmake-0.tar.gz");
        harness::ok(
            Command::new("tar")
                .arg("-C")
                .arg(p.join("made"))
                .arg("-czf")
                .arg(&archive)
                .arg("cmake-0"),
            "tar",
        );
        let sha = harness::sha256_hex(&std::fs::read(&archive).unwrap());
        let tool = format!("cmake file://{} {sha} cmake-0/bin/cmake", archive.display());
        vec![
            ("MMRC_TEST_TOOLS", here.display().to_string()),
            ("MMRC_TEST_TOOL", tool),
        ]
    });
    let (peer, _) = two.peer.as_ref().unwrap();
    let at = peer.join("state/tools/cmake-0/cmake-0/bin/cmake");
    wait_until("it came", || at.is_file());
    wait_until("nothing is missing", || !two.farm().contains("missing"));
    let ws = two.checkout("app");
    std::fs::write(
        ws.join("tests/it.rs"),
        "#[test]\nfn it() {\n    let path = std::env::var_os(\"PATH\").unwrap();\n    let last = \
         std::env::split_paths(&path).last().unwrap();\n    \
         println!(\"last={}\", last.join(\"cmake\").is_file());\n    \
         let o = std::process::Command::new(last.join(\"cmake\")).output().unwrap();\n    \
         println!(\"{}\", String::from_utf8_lossy(&o.stdout));\n}\n",
    )
    .unwrap();
    let args = ["test", "--test", "it", "--", "--nocapture"];
    let (code, out, err) = said(&mut two.cargo(&ws, &args));
    assert_eq!(code, Some(0), "{out}\n{err}");
    assert!(err.contains(&sent()), "{err}\n{}", two.why());
    assert!(out.contains("the cmake mmrc brought"), "{out}\n{err}");
}
