//! Work that is not a compile goes through admission too:
//! build scripts (and their cc and make), test binaries and rustdoc (`ClientMsg::Admit`);
//! uncached compiles exec rustc; plain `cargo` reaches mmrc through the cargo shim.

use crate::common;

use common::harness::*;
use common::inproc::{self, Harness, cfg, dial};
use mmrc::daemon::slots::Kind;
use mmrc::protocol::{AdmitKind, AdmitRequest, ClientMsg, ServerMsg, read_frame, write_frame};
use mmrc::sys::fs::exe_name;
use mmrc::sys::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// An `Admit` of `kind` for process `pid`, sent on a fresh connection to `h`.
fn admit(h: &Harness, kind: AdmitKind, pid: u32) -> UnixStream {
    let mut s = dial(&h.state.paths.socket);
    let req = AdmitRequest {
        kind,
        cargo_pid: 0,
        target_dir: Some(h.tmp.path().join("t")),
        krate: "core_lib".into(),
        pid,
        grant: None,
        via: None,
    };
    write_frame(&mut s, &ClientMsg::Admit(req)).unwrap();
    s
}

/// The next frame other than a heartbeat.
fn next(s: &mut UnixStream) -> ServerMsg {
    loop {
        match read_frame::<_, ServerMsg>(s).unwrap() {
            ServerMsg::Heartbeat | ServerMsg::Notice(_) => continue,
            m => return m,
        }
    }
}

/// Wait until `cond` holds (the daemon acts on its own threads).
fn until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + inproc::PATIENCE;
    while !cond() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A child of this process (the in-process daemon's client) that sleeps `secs`.
fn sleeper(secs: u32) -> std::process::Child {
    common::program::sleep_command()
        .arg(secs.to_string())
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

fn in_use(h: &Harness) -> u32 {
    h.state.admission.summary().local_in_use
}

/// Cores 4, every slot held: an `Admit` is queued; a release admits it with one token (none
/// other is free). With all 4 free, it gets 1 + min(cores / 4, free − 1) = 2, both held;
/// rustdoc gets 1 whatever is free.
#[test]
fn admit_queues_and_grants() {
    let h = Harness::start(cfg(4), |_| {});
    let mut held: Vec<_> = (0..4)
        .map(|_| h.state.admission.acquire(Kind::Local))
        .collect();
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    assert_eq!(next(&mut c), ServerMsg::Queued);
    let kept = |h: &Harness| -> Vec<(String, String)> {
        (h.status().builds.into_iter())
            .flat_map(|b| b.kept)
            .collect()
    };
    let why = [(
        "core_lib".to_string(),
        "its tests run here: no compile".to_string(),
    )];
    assert_eq!(kept(&h), why, "status says why it goes to no peer");
    held.pop();
    match next(&mut c) {
        ServerMsg::Admitted { tokens, .. } => assert_eq!(tokens, 1, "no extra token free"),
        m => panic!("expected Admitted, got {m:?}"),
    }
    assert_eq!(in_use(&h), 4);
    drop((c, held));
    let _ = work.kill();
    let _ = work.wait();
    until("the slots back", || in_use(&h) == 0);

    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::BuildScript, work.id());
    match next(&mut c) {
        ServerMsg::Admitted { tokens, .. } => assert_eq!(tokens, 2),
        m => panic!("expected Admitted, got {m:?}"),
    }
    assert_eq!(in_use(&h), 2, "the extra token is a slot too");
    drop(c);
    let _ = work.kill();
    let _ = work.wait();
    until("the slots back", || in_use(&h) == 0);

    // rustdoc never uses extra tokens: one, like an uncached compile.
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Rustdoc, work.id());
    match next(&mut c) {
        ServerMsg::Admitted { tokens, .. } => assert_eq!(tokens, 1, "rustdoc: no extras"),
        m => panic!("expected Admitted, got {m:?}"),
    }
    assert_eq!(in_use(&h), 1);
    drop(c);
    let _ = work.kill();
    let _ = work.wait();
    until("the slots back", || in_use(&h) == 0);
    let s = h.stats();
    assert_eq!(
        (
            s.admitted_tests,
            s.admitted_build_scripts,
            s.admitted_rustdoc
        ),
        (1, 1, 1)
    );
}

/// A build script's extra tokens are a loan of its own: admitted on a busy machine with none,
/// it is lent tokens as slots free up while it uses every one it has (here the test takes them,
/// as its children would), up to the whole pool; a compile queued then gets one of them back
/// as soon as a child returns it, and its slots end with it.
#[test]
fn build_script_loan_grows_and_shrinks() {
    let h = Harness::start(cfg(4), |_| {});
    let mut held: Vec<_> = (0..3)
        .map(|_| h.state.admission.acquire(Kind::Local))
        .collect();
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::BuildScript, work.id());
    let auth = match next(&mut c) {
        ServerMsg::Admitted {
            tokens,
            jobserver,
            lent,
            ..
        } => {
            assert_eq!(tokens, 1, "no extra token free");
            assert!(lent, "its jobserver is a loan");
            jobserver.expect("the loan")
        }
        m => panic!("expected Admitted, got {m:?}"),
    };
    drop(c);
    let mut loan = common::tokens::Tokens::open(&auth);
    held.clear();
    // Take every token lent, as the script's children would.
    let mut taken = 0;
    let deadline = Instant::now() + inproc::PATIENCE;
    while taken < 3 {
        assert!(Instant::now() < deadline, "lent only {taken} of 3");
        if loan.take() {
            taken += 1;
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert_eq!(taken, 3, "the whole pool, no more");
    assert_eq!(in_use(&h), 4);
    // A compile queues: a token given back goes to it.
    let t = h.state.admission.ticket(Kind::Local);
    loan.give();
    let g = t.wait(&|| false).expect("admitted on a token taken back");
    until("the loan gave one back", || in_use(&h) == 4);
    drop(g);
    let _ = work.kill();
    let _ = work.wait();
    until("the slots back after the exit", || in_use(&h) == 0);
    drop(loan);
    assert!(
        !mmrc::daemon::jobserver::exists(&auth),
        "the loan is gone with its script"
    );
}

/// The client hangs up right after `Admitted` (it `exec`s the work): its slots stay until
/// the work's pid exits, then come back.
#[test]
fn admit_slot_held_until_pid_exits() {
    let h = Harness::start(cfg(4), |_| {});
    let mut work = sleeper(2);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let tokens = match next(&mut c) {
        ServerMsg::Admitted { tokens, .. } => tokens,
        m => panic!("expected Admitted, got {m:?}"),
    };
    drop(c);
    std::thread::sleep(Duration::from_millis(500));
    assert!(work.try_wait().unwrap().is_none(), "sleep 2 still runs");
    assert_eq!(in_use(&h), tokens, "held while the work runs");
    work.wait().unwrap();
    until("the slots back after the exit", || in_use(&h) == 0);
}

/// No daemon, and the service manager fails to start one: the work runs anyway, through the
/// fallback cap, counted `start_failed`.
#[test]
fn admit_without_daemon_runs_through_cap() {
    let tmp = common::scratch::Scratch::new("rfu");
    let root = tmp.path();
    let home = root.join("home");
    let state = root.join("state");
    std::fs::create_dir_all(&home).unwrap();
    // A test binary as cargo lays them out: <target>/debug/deps/<name>-<hash>.
    let deps = root.join("t/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let bin = program(
        &deps.join("core_lib-0123456789abcdef"),
        r#"fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::fs::write(std::env::var_os("RAN").unwrap(), format!("ran {}\n", args.join(" "))).unwrap();
}"#,
    );
    std::fs::write(root.join("launchctl.fail"), b"").unwrap();
    let mut c = Command::new(BIN);
    scrub(&mut c);
    let o = c
        .args(["run", bin.to_str().unwrap(), "--quiet"])
        .current_dir(root)
        .env("RAN", root.join("ran"))
        .env("HOME", &home)
        .env("MMRC_DIR", &state)
        .env("MMRC_SOCKET", root.join("d.sock"))
        .env("MMRC_TEST_LAUNCHCTL", fake_launchctl(root))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(
        std::fs::read_to_string(root.join("ran")).unwrap(),
        "ran --quiet\n"
    );
    let t = mmrc::wrapper::events::tally(&state, std::time::UNIX_EPOCH);
    assert_eq!(t.reasons.get("start_failed"), Some(&1), "{t:?}");
}

/// A build script run through the fallback cap (no daemon) gets the cap's grant, one token,
/// as an admitted one gets its grant: `NUM_JOBS` = 1 and a jobserver holding no further token.
#[test]
fn capped_build_script_jobs_bounded_by_its_slot() {
    let tmp = common::scratch::Scratch::new("rfu");
    let root = tmp.path();
    let home = root.join("home");
    let state = root.join("state");
    std::fs::create_dir_all(&home).unwrap();
    let out = root.join("t/debug/build/foo-0123456789abcdef/out");
    std::fs::create_dir_all(&out).unwrap();
    let real = program(
        &root.join("t/debug/build/foo-0123456789abcdef/build_script_build-0123456789abcdef"),
        r#"fn main() {
    let var = |k| std::env::var(k).unwrap_or_default();
    let seen = format!("{}\n{}\n", var("NUM_JOBS"), var("CARGO_MAKEFLAGS"));
    std::fs::write(std::env::var_os("SEEN").unwrap(), seen).unwrap();
}"#,
    );
    std::fs::write(root.join("launchctl.fail"), b"").unwrap();
    let mut c = Command::new(BIN);
    scrub(&mut c);
    let o = c
        .args(["build-script", real.to_str().unwrap()])
        .current_dir(root)
        .env("HOME", &home)
        .env("MMRC_DIR", &state)
        .env("MMRC_SOCKET", root.join("d.sock"))
        .env("MMRC_TEST_LAUNCHCTL", fake_launchctl(root))
        .env("OUT_DIR", &out)
        .env("SEEN", root.join("env"))
        .env("CARGO_PKG_NAME", "foo")
        // What cargo hands a build script under `-j 18`.
        .env("NUM_JOBS", "18")
        .env(
            "CARGO_MAKEFLAGS",
            "-j --jobserver-auth=fifo:/cargo/jobserver",
        )
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let env = std::fs::read_to_string(root.join("env")).unwrap();
    let mut lines = env.lines();
    assert_eq!(lines.next(), Some("1"), "NUM_JOBS: {env}");
    let flags = lines.next().unwrap_or_default();
    assert!(
        flags.contains("--jobserver-auth=") && !flags.contains("fifo:/cargo"),
        "CARGO_MAKEFLAGS names the slot's own jobserver, not cargo's: {flags}"
    );
    let t = mmrc::wrapper::events::tally(&state, std::time::UNIX_EPOCH);
    assert_eq!(t.reasons.get("start_failed"), Some(&1), "{t:?}");
}

/// The restart notice and the
/// unmanaged notice are said once per cargo, by whichever of its processes says them first. A
/// build script's stderr is cargo's to keep (shown only if it fails), so a build script that
/// said them first left the cargo's compiles silent: one waiting on the same restart said it
/// only in the next 30 s window. A build script waiting on a restart, then capped, leaves both
/// to the compiles.
#[test]
fn build_script_leaves_the_cargos_notices_to_its_compiles() {
    let tmp = common::scratch::Scratch::new("rfu");
    let root = tmp.path();
    let home = root.join("home");
    let state = root.join("state");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    // A daemon is expected (its lock is held) but never answers: a restart.
    let lock = std::fs::File::create(state.join("daemon.lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX | mmrc::sys::LOCK_NB).unwrap();
    let out = root.join("t/debug/build/foo-0123456789abcdef/out");
    std::fs::create_dir_all(&out).unwrap();
    let real = program(
        &root.join("t/debug/build/foo-0123456789abcdef/build_script_build-0123456789abcdef"),
        "fn main() {}",
    );
    std::fs::write(root.join("launchctl.fail"), b"").unwrap();
    let window = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            / 30
    };
    let first = window();
    let mut c = Command::new(BIN);
    scrub(&mut c);
    let o = c
        .args(["build-script", real.to_str().unwrap()])
        .current_dir(root)
        .env("HOME", &home)
        .env("MMRC_DIR", &state)
        .env("MMRC_SOCKET", root.join("d.sock"))
        .env("MMRC_TEST_LAUNCHCTL", fake_launchctl(root))
        .env("MMRC_TEST_RECONNECT_BUDGET_MS", "6000")
        .env("OUT_DIR", &out)
        .env("CARGO_PKG_NAME", "foo")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let last = window();
    // The cargo is this test process: its notices are still to be said.
    let me = std::process::id();
    for w in first..=last {
        assert!(
            mmrc::wrapper::events::notice_once_keyed(
                &state,
                me,
                &format!("restarting-{w}"),
                "mmrc: probe: restart"
            ),
            "the build script took the cargo's restart notice: {}",
            text(&o.stderr)
        );
    }
    assert!(
        mmrc::wrapper::events::notice_once_keyed(&state, me, "unmanaged", "mmrc: probe: unmanaged"),
        "the build script took the cargo's unmanaged notice: {}",
        text(&o.stderr)
    );
    let t = mmrc::wrapper::events::tally(&state, std::time::UNIX_EPOCH);
    assert_eq!(t.reasons.get("reconnect_budget"), Some(&1), "{t:?}");
}

/// The Rust program `src`, compiled, at `p` (with the system's suffix for a program).
fn program(p: &Path, src: &str) -> PathBuf {
    let mut to = p.as_os_str().to_owned();
    to.push(std::env::consts::EXE_SUFFIX);
    let to = PathBuf::from(to);
    common::program::place(src, &to);
    to
}

/// A program that prints `word` and its arguments.
fn saying(p: &Path, word: &str) -> PathBuf {
    program(
        p,
        &format!(
            "fn main() {{\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    \
             println!(\"{word} {{}}\", args.join(\" \"));\n}}\n"
        ),
    )
}

/// A `PATH` of `dirs`, then the system's own.
fn search_path(dirs: &[&Path]) -> std::ffi::OsString {
    let system: Vec<PathBuf> = if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap();
        vec![Path::new(&root).join("System32")]
    } else {
        vec!["/usr/bin".into(), "/bin".into()]
    };
    std::env::join_paths(dirs.iter().copied().chain(system.iter().map(|d| &**d))).unwrap()
}

// ---- Step 3: the test runner and the rustdoc shim ----

/// A world with a daemon of `cores` slots, a checkout of the fixture workspace and a private
/// `CARGO_HOME` whose config names mmrc as the runner (and, with `rustdoc`, as
/// `build.rustdoc` through a `mmrc-rustdoc` link), as setup writes them.
struct Unadmitted {
    d: Daemon,
    ws: PathBuf,
    cargo_home: PathBuf,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

impl Unadmitted {
    fn new(cores: u32, rustdoc: bool) -> Unadmitted {
        let w = World::new();
        let dir = w.rf_dir("rf");
        write_config_in(&dir, &format!("cores = {cores}\n"));
        let d = start_daemon(&dir);
        let ws = w.checkout("ws");
        let cargo_home = w.root.join("cargo-home");
        std::fs::create_dir_all(&cargo_home).unwrap();
        let host = mmrc::remote::server::host_triple();
        let runner: toml_edit::Array = [BIN, "run"].into_iter().collect();
        let mut config = format!("[target.{host}]\nrunner = {runner}\n");
        if rustdoc {
            let bin = w.root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let link = bin.join(exe_name("mmrc-rustdoc"));
            mmrc::sys::fs::symlink(BIN, &link).unwrap();
            config.push_str(&format!(
                "[build]\nrustdoc = {}\n",
                toml_edit::Value::from(link.display().to_string())
            ));
        }
        std::fs::write(cargo_home.join("config.toml"), config).unwrap();
        Unadmitted {
            w,
            d,
            ws,
            cargo_home,
        }
    }

    /// `cargo <args>` through mmrc with the private `CARGO_HOME`, in target dir `t`.
    fn cargo(&self, t: &str, args: &[&str]) -> Command {
        let mut c = cargo(&self.ws, &self.w.target(t), &self.d.dir, args);
        c.env("CARGO_HOME", &self.cargo_home);
        c
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.d.stats(), name)
    }
}

/// `cargo test` with mmrc as the runner: each test binary is admitted, and its tests run
/// on its build's fair share of the pool: all of it with no other build active (cores 4),
/// more threads than its tokens (1 + 4 / 4 = 2).
#[test]
fn test_binaries_admitted_with_thread_share() {
    let u = Unadmitted::new(4, false);
    let file = u.w.root.join("threads");
    ok(
        u.cargo("a", &["test", "-p", "core_lib"])
            .env("FIXTURE_TEST_THREADS_FILE", &file),
        "cargo test",
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "4");
    assert_eq!(u.stat("admitted_tests"), 1, "core_lib's one test binary");
    assert_eq!(u.stat("unadmitted_runs"), 0);
}

/// A `RUST_TEST_THREADS` of the user's own wins.
#[test]
fn user_test_threads_respected() {
    let u = Unadmitted::new(4, false);
    let file = u.w.root.join("threads");
    ok(
        u.cargo("a", &["test", "-p", "core_lib"])
            .env("FIXTURE_TEST_THREADS_FILE", &file)
            .env("RUST_TEST_THREADS", "1"),
        "cargo test",
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "1");
    assert_eq!(u.stat("admitted_tests"), 1);
}

/// `cargo run` binaries (often servers) are counted, never admitted.
#[test]
fn cargo_run_not_admitted() {
    let u = Unadmitted::new(4, false);
    let o = ok(&mut u.cargo("a", &["run", "-q", "-p", "app"]), "cargo run");
    assert!(
        text(&o.stdout).starts_with("Widget #7"),
        "{}",
        text(&o.stdout)
    );
    let s = u.d.stats();
    assert_eq!(n(&s, "unadmitted_runs"), 1);
    for k in ["admitted_tests", "admitted_rustdoc"] {
        assert_eq!(n(&s, k), 0, "{k}");
    }
}

/// `cargo doc` with `build.rustdoc` = the `mmrc-rustdoc` link: rustdoc is admitted, and
/// the docs are byte for byte those of a plain `cargo doc` (in the same target dir: gen's docs
/// show its `OUT_DIR`).
#[test]
fn rustdoc_admitted_and_doc_matches() {
    let u = Unadmitted::new(4, true);
    let t = u.w.target("a");
    ok(
        &mut plain_cargo(&u.ws, &t, &["doc", "-p", "core_lib"]),
        "plain cargo doc",
    );
    let plain = u.w.root.join("plain-doc");
    std::fs::rename(t.join("doc"), &plain).unwrap();
    std::fs::remove_dir_all(&t).unwrap();
    ok(&mut u.cargo("a", &["doc", "-p", "core_lib"]), "cargo doc");
    assert!(u.stat("admitted_rustdoc") >= 1);
    let ours = t.join("doc");
    let tree = |root: &Path| {
        let mut v = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    v.push((
                        p.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&p).unwrap(),
                    ));
                }
            }
        }
        v.sort();
        v
    };
    let (a, b) = (tree(&ours), tree(&plain));
    let names = |v: &[(PathBuf, Vec<u8>)]| v.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b));
    for ((p, x), (_, y)) in a.iter().zip(&b) {
        assert!(x == y, "{} differs", p.display());
    }
}

/// The real rustdoc is the first `rustdoc` on PATH that is not mmrc itself.
#[test]
fn real_rustdoc_skips_self() {
    let tmp = common::scratch::Scratch::new("rfu");
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    mmrc::sys::fs::symlink(BIN, a.join(exe_name("rustdoc"))).unwrap();
    saying(&b.join("rustdoc"), "the-real-rustdoc");
    let link = tmp.path().join(exe_name("mmrc-rustdoc"));
    mmrc::sys::fs::symlink(BIN, &link).unwrap();
    let path = search_path(&[&a, &b]);
    let mut c = Command::new(&link);
    scrub(&mut c);
    let o = c
        .arg("-vV")
        .env("PATH", path)
        .env("HOME", tmp.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "the-real-rustdoc -vV\n");
}

// ---- Step 4: build scripts under admission ----

/// Every file under `root` named `name`.
fn find_all(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == name) {
                v.push(p);
            }
        }
    }
    v.sort();
    v
}

/// The one file under `root` named `name`.
fn find_one(root: &Path, name: &str) -> PathBuf {
    let v = find_all(root, name);
    assert_eq!(v.len(), 1, "{name} under {}: {v:?}", root.display());
    v.into_iter().next().unwrap()
}

/// The build script's binary in target dir `t`, where cargo runs it.
fn build_script(s: &Scripts, t: &str) -> PathBuf {
    find_one(&s.w.target(t), &exe_name("build_script_build"))
}

/// Whether the file at `p` is mmrc's trampoline.
fn is_trampoline(p: &Path) -> bool {
    mmrc::trampoline::is_trampoline(p)
}

/// A world with a daemon of `cores` slots (its config written before it starts) and a copy of
/// the fixture crate `fixture` (a build script that runs 4 jobs).
struct Scripts {
    d: Daemon,
    krate: PathBuf,
    /// Dropped last: the daemon has ended when its dir goes.
    w: World,
}

impl Scripts {
    fn new(cores: u32, fixture: &str) -> Scripts {
        let w = World::new();
        let dir = w.rf_dir("rf");
        write_config_in(&dir, &format!("cores = {cores}\n"));
        let d = start_daemon(&dir);
        let krate = w.root.join(fixture);
        copy_tree(&fixtures().join(fixture), &krate);
        Scripts { w, d, krate }
    }

    /// `cargo <args>` through mmrc, in target dir `t`.
    fn cargo(&self, t: &str, args: &[&str]) -> Command {
        cargo(&self.krate, &self.w.target(t), &self.d.dir, args)
    }

    /// The peak the fixture's build script wrote in target dir `t`.
    fn peak(&self, t: &str) -> u32 {
        let p = find_one(&self.w.target(t), "peak");
        std::fs::read_to_string(&p).unwrap().trim().parse().unwrap()
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.d.stats(), name)
    }
}

/// The build script runs admitted: its 6 jobs stay within its tokens (cores 4: its grant, 1 +
/// 4 / 4 = 2, and what its loan is lent of the idle pool, 4 at most), through the jobserver
/// pipe that is its loan.
#[test]
fn build_script_jobs_bounded() {
    let s = Scripts::new(4, "bs-jobs");
    ok(&mut s.cargo("a", &["build"]), "cargo build");
    let peak = s.peak("a");
    assert!((1..=4).contains(&peak), "peak {peak}");
    assert_eq!(s.stat("admitted_build_scripts"), 1);
    let out = build_script(&s, "a");
    assert!(is_trampoline(&out));
    // The native one, which keeps cargo's environment.
    assert!(mmrc::trampoline::installed_by(&out).is_some());
    assert!(mmrc::trampoline::real_path(&build_script(&s, "a")).is_file());
}

/// macOS's make 3.81 (which reads only `--jobserver-fds`) stays within its tokens too.
#[cfg(target_os = "macos")]
#[test]
fn make_381_under_trampoline() {
    if !Path::new("/usr/bin/make").exists() {
        mmrc::test_util::skip("no /usr/bin/make");
        return;
    }
    let s = Scripts::new(4, "bs-make");
    ok(&mut s.cargo("a", &["build"]), "cargo build");
    let peak = s.peak("a");
    assert!((1..=4).contains(&peak), "peak {peak}");
    assert_eq!(s.stat("admitted_build_scripts"), 1);
}

/// A second build is fresh: neither the trampoline nor the moved binary makes cargo rebuild or
/// rerun the script.
#[test]
fn second_build_is_fresh() {
    let s = Scripts::new(4, "bs-jobs");
    ok(&mut s.cargo("a", &["build"]), "cargo build");
    let o = ok(&mut s.cargo("a", &["build", "-v"]), "cargo build again");
    let err = text(&o.stderr);
    assert!(
        !err.contains("Compiling") && !err.contains("Running"),
        "{err}"
    );
    assert!(err.contains("Fresh bs-jobs"), "{err}");
    assert_eq!(s.stat("admitted_build_scripts"), 1);
}

/// Every file under `root`, by its bytes.
fn all_bytes(root: &Path) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd {
            let p = e.unwrap().path();
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            } else if let Ok(b) = std::fs::read(&p) {
                v.push(b);
            }
        }
    }
    v
}

/// A build script delivered from the store (another target dir) gets the trampoline too, and
/// the real binary beside it is the stored one.
#[test]
fn hit_installs_trampoline() {
    let s = Scripts::new(4, "bs-jobs");
    ok(&mut s.cargo("a", &["build"]), "cargo build a");
    let before = s.d.stats();
    ok(&mut s.cargo("b", &["build"]), "cargo build b");
    let after = s.d.stats();
    assert!(
        n(&after, "hits") > n(&before, "hits"),
        "{before} -> {after}"
    );
    assert!(is_trampoline(&build_script(&s, "b")));
    assert_eq!(n(&after, "admitted_build_scripts"), 2);
    assert!(s.peak("b") <= 4);
    let real = std::fs::read(mmrc::trampoline::real_path(&build_script(&s, "b"))).unwrap();
    assert!(real.len() > 4 && !real.starts_with(b"#!"));
    assert!(
        all_bytes(&s.d.dir.join("store")).contains(&real),
        "the real binary is not the stored one"
    );
}

/// A bin and an example whose crate names start with `build_script_` are the
/// programs cargo hands over (uplifted to `debug/` and `debug/examples/`), never trampolines:
/// they run as built. The package's real build script still runs admitted.
#[test]
fn bin_named_like_a_build_script_is_left_alone() {
    let s = Scripts::new(4, "bs-named-bin");
    ok(
        &mut s.cargo("a", &["build", "--bins", "--examples"]),
        "cargo build",
    );
    let t = s.w.target("a");
    for (name, says) in [
        ("build-script-x", "build-script-x bin"),
        ("build_script_ex", "build_script_ex example"),
    ] {
        let bin = find_all(&t, &exe_name(name))
            .into_iter()
            .find(|p| {
                p.parent()
                    .is_some_and(|d| d.ends_with("debug") || d.ends_with("examples"))
            })
            .unwrap_or_else(|| panic!("no {name} uplifted under {}", t.display()));
        assert!(!is_trampoline(&bin), "{} is a trampoline", bin.display());
        let o = Command::new(&bin).output().unwrap();
        assert!(o.status.success(), "{name}: {o:?}");
        assert_eq!(text(&o.stdout), format!("{says}, build script ran\n"));
    }
    // Only the real build script went aside.
    assert!(is_trampoline(&find_one(
        &t,
        &exe_name("build_script_build")
    )));
    let mut reals = Vec::new();
    let mut stack = vec![t.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() && !p.is_symlink() {
                stack.push(p);
            } else if mmrc::trampoline::is_real_script(&p) {
                reals.push(p);
            }
        }
    }
    assert_eq!(reals.len(), 1, "{reals:?}");
    assert!(
        reals[0].to_string_lossy().contains("build_script_build"),
        "{reals:?}"
    );
    assert_eq!(s.stat("admitted_build_scripts"), 1);
}

/// The trampoline changes no key and goes into no entry: a target dir built after it compiles
/// nothing, and the store holds neither a trampoline nor anything else of it.
#[test]
fn key_unchanged_by_trampoline() {
    let s = Scripts::new(2, "bs-jobs");
    // The lib includes the script's peak: `-j 2` makes the unadmitted run's peak the admitted
    // one's (the pool of 2 tokens), so the lib's key is the same too.
    // The entry made without the trampoline...
    ok(
        s.cargo("a", &["build", "-j", "2"])
            .env("MMRC_TEST_TRAMPOLINE_WRITE_FAILS", "1"),
        "cargo build a",
    );
    let before = s.d.stats();
    // ...is the one found with it, and found again after it.
    ok(&mut s.cargo("b", &["build", "-j", "2"]), "cargo build b");
    ok(&mut s.cargo("c", &["build", "-j", "2"]), "cargo build c");
    assert_eq!((s.peak("a"), s.peak("b"), s.peak("c")), (2, 2, 2));
    let after = s.d.stats();
    assert_eq!(compiled(&after), compiled(&before), "{before} -> {after}");
    assert!(is_trampoline(&build_script(&s, "c")));
    let tramp = std::fs::read(build_script(&s, "c")).unwrap();
    let store = all_bytes(&s.d.dir.join("store"));
    assert!(!store.iter().any(|b| b.starts_with(b"#!/bin/sh\n# mmrc")));
    assert!(!store.contains(&tramp));
}

/// The trampoline's mmrc is gone: the build script it stands for still runs (the real
/// one, directly), and the build succeeds.
#[test]
fn trampoline_runs_real_when_mmrc_missing() {
    let s = Scripts::new(4, "bs-jobs");
    // A mmrc of its own, deleted after the build.
    let own = s.w.root.join("own").join(exe_name("mmrc"));
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &own);
    ok(
        s.cargo("a", &["build"]).env("RUSTC_WRAPPER", &own),
        "cargo build",
    );
    let out = build_script(&s, "a");
    assert!(is_trampoline(&out));
    std::fs::remove_file(&own).unwrap();
    // The script runs again (its run's fingerprint gone), its compile stays fresh.
    let run = find_one(&s.w.target("a"), "run-build-script-build-script-build");
    std::fs::remove_dir_all(run.parent().unwrap()).unwrap();
    let peak = find_one(&s.w.target("a"), "peak");
    std::fs::remove_file(&peak).unwrap();
    ok(
        &mut plain_cargo(&s.krate, &s.w.target("a"), &["build"]),
        "plain cargo build",
    );
    assert!(is_trampoline(&out), "the build script was compiled again");
    assert!(peak.is_file(), "the build script did not run");
}

/// The trampoline itself (the shell script; on Windows the native one): once its mmrc is gone,
/// the real binary with the same args.
#[test]
fn trampoline_itself_runs_real_without_mmrc() {
    let tmp = common::scratch::Scratch::new("rfu");
    let out = saying(&tmp.path().join("build_script_build"), "real");
    let gone = tmp.path().join("gone").join(exe_name("mmrc"));
    std::fs::create_dir_all(gone.parent().unwrap()).unwrap();
    common::program::copy_program(Path::new(BIN), &gone);
    if cfg!(windows) {
        assert!(mmrc::trampoline::install_if_safe(&out, &gone).unwrap());
    } else {
        mmrc::trampoline::install(&out, &gone).unwrap();
    }
    std::fs::remove_file(&gone).unwrap();
    assert!(is_trampoline(&out));
    let o = Command::new(&out).arg("x y").output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(text(&o.stdout), "real x y\n");
}

/// Where [`trampoline_env_child`] writes what it saw.
const ENV_CHILD: &str = "MMRC_TEST_TRAMPOLINE_ENV_OUT";

/// The per-target variable the `cc` crate reads: no name a shell variable can have.
const TRIPLE_VAR: &str = "CC_x86_64-unknown-linux-musl";

/// The "build script" of `trampoline_keeps_the_environment`: this test binary, run through the
/// trampoline, writes the variables it was given to `$ENV_CHILD`.
#[test]
#[ignore = "child half of trampoline_keeps_the_environment"]
fn trampoline_env_child() {
    let Some(out) = std::env::var_os(ENV_CHILD) else {
        return;
    };
    let var = |k| std::env::var(k).unwrap_or_else(|_| "<unset>".into());
    let seen = ["DYLD_FALLBACK_LIBRARY_PATH", "PWD", TRIPLE_VAR].map(var);
    std::fs::write(out, seen.join("\n")).unwrap();
}

/// A trampolined build script gets cargo's environment unchanged. A shell would not do it: it
/// rewrites `PWD`, macOS's drops `DYLD_*`, and dash names that are no shell variable's.
#[cfg(unix)]
#[test]
fn trampoline_keeps_the_environment() {
    let tmp = common::scratch::Scratch::new("rfu");
    let out = tmp.path().join("build_script_build");
    // A build script that links only system dylibs: trampolined.
    std::fs::copy(std::env::current_exe().unwrap(), &out).unwrap();
    assert!(mmrc::trampoline::install_if_safe(&out, Path::new(BIN)).unwrap());
    assert!(is_trampoline(&out));
    let seen = tmp.path().join("seen");
    let o = Command::new(&out)
        .args([
            "--exact",
            &common::test_path(module_path!(), "trampoline_env_child"),
        ])
        .args(["--ignored", "--quiet"])
        .current_dir(tmp.path())
        .env(ENV_CHILD, &seen)
        .env("MMRC_DISABLE", "1")
        .env("DYLD_FALLBACK_LIBRARY_PATH", "/cargo/deps:/usr/lib")
        .env("PWD", "/where/cargo/ran")
        .env(TRIPLE_VAR, "musl-gcc")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        "/cargo/deps:/usr/lib\n/where/cargo/ran\nmusl-gcc"
    );
}

/// The trampoline can't be written: the real binary stays where cargo looks, and the build
/// script runs as cargo would.
#[test]
fn install_failure_leaves_real_binary() {
    let s = Scripts::new(4, "bs-jobs");
    ok(
        s.cargo("a", &["build"])
            .env("MMRC_TEST_TRAMPOLINE_WRITE_FAILS", "1"),
        "cargo build",
    );
    let out = build_script(&s, "a");
    assert!(!is_trampoline(&out));
    assert!(!mmrc::trampoline::real_path(&out).exists());
    assert!(s.peak("a") >= 1);
    assert_eq!(s.stat("admitted_build_scripts"), 0);
}

// ---- Step 5: fewer processes ----

/// A `RUSTC` for real compiles (not cargo's `___` probe): it makes `<SHIM_DIR>/started.<its
/// pid>`, waits while `<SHIM_DIR>/hold` exists, then runs the real rustc.
const HOLDING_RUSTC: &str = r#"use std::process::{exit, Command};
fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let name = args.iter().position(|a| a == "--crate-name").and_then(|i| args.get(i + 1));
    if name.is_some_and(|n| n != "___") {
        let dir = std::path::PathBuf::from(std::env::var_os("SHIM_DIR").unwrap());
        std::fs::write(dir.join(format!("started.{}", std::process::id())), "").unwrap();
        while dir.join("hold").exists() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let mut rustc = Command::new("rustc");
    rustc.args(args);
    #[cfg(unix)]
    {
        let e = std::os::unix::process::CommandExt::exec(&mut rustc);
        eprintln!("rustc: {e}");
        exit(127);
    }
    #[cfg(windows)]
    exit(rustc.status().unwrap().code().unwrap_or(1));
}
"#;

/// [`HOLDING_RUSTC`] in `dir`.
fn holding_rustc(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    program(&dir.join("rustc-shim"), HOLDING_RUSTC)
}

/// The pids of the shims that started in `dir`.
fn shims_started(dir: &Path) -> Vec<u32> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            name.strip_prefix("started.")?.parse().ok()
        })
        .collect()
}

/// The command names of the parents of `pids`, their file names only (without `.exe`).
fn parents_of(pids: &[u32]) -> Vec<String> {
    let all = common::procs::all();
    pids.iter()
        .map(|&pid| {
            let p = all.iter().find(|p| p.pid as u32 == pid).expect("it runs");
            let name = common::procs::comm(p.ppid);
            name.trim_end_matches(std::env::consts::EXE_SUFFIX)
                .to_string()
        })
        .collect()
}

/// An uncached compile (incremental: a passthrough) runs as the wrapper's own process: rustc's
/// parent is cargo, not mmrc. (Windows has no `exec`: there the wrapper waits for it.) Its slot
/// is held until it exits.
#[test]
fn uncached_run_execs() {
    let w = World::new();
    let d = start_daemon(&w.rf_dir("rf"));
    let ws = w.checkout("ws");
    let shim_dir = w.root.join("shim");
    let shim = holding_rustc(&shim_dir);
    std::fs::write(shim_dir.join("hold"), "").unwrap();
    let mut c = cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "mdir"]);
    c.env("RUSTC", &shim)
        .env("SHIM_DIR", &shim_dir)
        .env("CARGO_INCREMENTAL", "1");
    let run = spawn(&mut c, "cargo build");
    until("the compile started", || {
        !shims_started(&shim_dir).is_empty()
    });
    let started = shims_started(&shim_dir);
    assert_eq!(started.len(), 1, "{started:?}");
    let parent = if cfg!(windows) { "mmrc" } else { "cargo" };
    assert_eq!(parents_of(&started), [parent], "rustc's parent");
    let st = status_json(&d.dir).expect("status");
    assert!(st["slots_in_use"].as_u64().unwrap() >= 1, "{st}");
    std::fs::remove_file(shim_dir.join("hold")).unwrap();
    check(run.wait(), "cargo build");
    let s = d.stats();
    assert_eq!(n(&s, "exec_uncached"), 1, "{s}");
    assert_eq!(n(&s, "passthrough"), 1, "{s}");
    // Its exit is no death: the jobserver is not rotated for it.
    assert_eq!(n(&s, "rotations_on_death"), 0, "{s}");
}

/// With no process watcher, the daemon answers `Watching(false)`: the
/// wrapper stays rustc's parent (no `exec`), and no `exec_uncached` is counted for it.
#[test]
fn unwatched_uncached_run_not_counted_as_exec() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let d = start_daemon_with(
        Path::new(BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &[("MMRC_TEST_FAIL_PROCWATCH", std::ffi::OsStr::new("1"))],
    );
    let ws = w.checkout("ws");
    let shim_dir = w.root.join("shim");
    let shim = holding_rustc(&shim_dir);
    let mut c = cargo(&ws, &w.target("a"), &d.dir, &["build", "-p", "mdir"]);
    c.env("RUSTC", &shim)
        .env("SHIM_DIR", &shim_dir)
        .env("CARGO_INCREMENTAL", "1");
    std::fs::write(shim_dir.join("hold"), "").unwrap();
    let run = spawn(&mut c, "cargo build");
    until("the compile started", || {
        !shims_started(&shim_dir).is_empty()
    });
    let started = shims_started(&shim_dir);
    assert_eq!(started.len(), 1, "{started:?}");
    let parent = parents_of(&started);
    std::fs::remove_file(shim_dir.join("hold")).unwrap();
    check(run.wait(), "cargo build");
    assert_eq!(parent, ["mmrc"], "the wrapper is not rustc's parent");
    let s = d.stats();
    assert_eq!(n(&s, "exec_uncached"), 0, "{s}");
    assert_eq!(n(&s, "passthrough"), 1, "{s}");
}

/// 8 concurrent uncached compiles: none has a mmrc process waiting on it.
// Unix only: `exec`.
#[cfg(unix)]
#[test]
fn process_count_halved_for_uncached() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    write_config_in(&dir, "cores = 8\n");
    let d = start_daemon(&dir);
    let ws = w.checkout("ws");
    let shim_dir = w.root.join("shim");
    let shim = holding_rustc(&shim_dir);
    std::fs::write(shim_dir.join("hold"), "").unwrap();
    let runs: Vec<Running> = (0..8)
        .map(|i| {
            let mut c = cargo(
                &ws,
                &w.target(&format!("t{i}")),
                &d.dir,
                &["build", "-p", "mdir"],
            );
            // A cargo home each: cargo holds its package cache lock shared for the whole build,
            // and a macOS `flock` waiting to share it can miss its wakeup while others hold
            // it, which here they do until that cargo's compile starts.
            c.env("CARGO_HOME", w.target(&format!("home{i}")))
                .env("RUSTC", &shim)
                .env("SHIM_DIR", &shim_dir)
                .env("CARGO_INCREMENTAL", "1");
            spawn(&mut c, "cargo build")
        })
        .collect();
    until("8 compiles started", || shims_started(&shim_dir).len() == 8);
    let parents = parents_of(&shims_started(&shim_dir));
    std::fs::remove_file(shim_dir.join("hold")).unwrap();
    for r in runs {
        check(r.wait(), "cargo build");
    }
    assert!(
        parents.iter().all(|p| p == "cargo"),
        "mmrc processes waiting on rustc: {parents:?}"
    );
    assert_eq!(n(&d.stats(), "exec_uncached"), 8);
}

// ---- Step 6: plain cargo through the shim ----

/// A temp `HOME` with `~/.mmrc/bin/cargo` → mmrc, a fake real cargo in `<root>/real`
/// (`common/shim_cargo.rs`: it logs each call and answers the pool's queries like cargo) and a
/// workspace.
struct Shim {
    _tmp: common::scratch::Scratch,
    root: PathBuf,
    home: PathBuf,
    state: PathBuf,
    bin: PathBuf,
    real: PathBuf,
    ws: PathBuf,
    log: PathBuf,
}

impl Shim {
    fn new() -> Shim {
        let tmp = common::scratch::Scratch::new("rfs");
        let root = mmrc::sys::fs::simplified(&tmp.path().canonicalize().unwrap());
        let home = root.join("home");
        let state = root.join("state");
        let bin = home.join(".mmrc").join("bin");
        let real = root.join("real");
        let ws = root.join("ws");
        for d in [&state, &bin, &real, &ws.join("src")] {
            std::fs::create_dir_all(d).unwrap();
        }
        mmrc::sys::fs::symlink(BIN, bin.join(exe_name("cargo"))).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[package]\nname = \"w\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("src/lib.rs"), "").unwrap();
        program(&real.join("cargo"), include_str!("common/shim_cargo.rs"));
        let log = root.join("log");
        Shim {
            _tmp: tmp,
            root,
            home,
            state,
            bin,
            real,
            ws,
            log,
        }
    }

    /// `cargo <args>` run as plain cargo from a login shell: through the shim, first on `PATH`
    /// (`path`: that `PATH`).
    fn cargo_with_path(&self, path: &std::ffi::OsStr, args: &[&str]) -> Command {
        let mut c = Command::new(self.shim());
        scrub(&mut c);
        c.args(args)
            .current_dir(&self.ws)
            .env_remove("CARGO")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("MMRC_REAL_CARGO")
            .env("HOME", &self.home)
            // The home cargo and rustup go by on Windows.
            .env("USERPROFILE", &self.home)
            .env("MMRC_DIR", &self.state)
            .env("MMRC_AUTOSTART", "0")
            .env("FAKE_LOG", &self.log)
            .env("PATH", path)
            .stdin(Stdio::null());
        c
    }

    /// The shim's `cargo`.
    fn shim(&self) -> PathBuf {
        self.bin.join(exe_name("cargo"))
    }

    /// The fake real cargo.
    fn real_cargo(&self) -> PathBuf {
        self.real.join(exe_name("cargo"))
    }

    fn path(&self) -> std::ffi::OsString {
        search_path(&[&self.bin, &self.real])
    }

    fn cargo(&self, args: &[&str]) -> Command {
        self.cargo_with_path(&self.path(), args)
    }

    /// The fake real cargo's calls: (argv, the rest of its line).
    fn calls(&self) -> Vec<(String, String)> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let (a, rest) = l.split_once(" | ").unwrap();
                (a.to_string(), rest.to_string())
            })
            .collect()
    }

    /// The builds among them (not the pool's queries).
    fn builds(&self) -> Vec<(String, String)> {
        self.calls()
            .into_iter()
            .filter(|(a, _)| {
                let sub = a.split(" ").find(|w| !w.starts_with("+")).unwrap_or("");
                sub != "locate-project" && sub != "metadata" && sub != "-V"
            })
            .collect()
    }

    /// How many times the real cargo was asked its version.
    fn version_calls(&self) -> usize {
        self.calls()
            .iter()
            .filter(|(a, _)| a.ends_with("-V"))
            .count()
    }

    fn pool_runs(&self) -> u64 {
        mmrc::wrapper::events::tally(&self.state, std::time::UNIX_EPOCH).pool_runs
    }
}

impl Shim {
    /// mmrc's config file (under the fake `HOME`) set to `text`.
    fn config(&self, text: &str) {
        write_config_in(&self.home, text);
    }
}

/// Whether the fake cargo that logged `rest` ran as the shim's own process (`exec`): its
/// parent is this one. Windows, which has no `exec`, always says yes.
fn in_place(rest: &str) -> bool {
    cfg!(windows) || rest.ends_with(&format!("PPID={}", std::process::id()))
}

/// Plain `cargo build` from a login shell keeps cargo's own target dir
/// (the shim becomes the real cargo; no pool run). With `[cargo] pool = true` it goes through
/// the pool (one pool run), on the real cargo, which never sees the shim's dir on `PATH`.
#[test]
fn plain_cargo_via_shim_pools_only_when_configured() {
    let s = Shim::new();
    let o = s.cargo(&["build"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let builds = s.builds();
    assert_eq!(builds.len(), 1, "{:?}", s.calls());
    let (argv, rest) = &builds[0];
    assert!(argv.ends_with("build"), "{argv}");
    assert!(rest.contains("TARGET=unset"), "{rest}");
    assert!(in_place(rest), "not exec'd: {rest}");
    assert_eq!(s.pool_runs(), 0);
    assert!(!s.state.join("pools").exists());

    let s = Shim::new();
    s.config("[cargo]\npool = true\n");
    let o = s.cargo(&["build"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let builds = s.builds();
    assert_eq!(builds.len(), 1, "{:?}", s.calls());
    let (argv, rest) = &builds[0];
    assert!(argv.ends_with(" build"), "{argv}");
    let pools = s.state.join("pools");
    assert!(
        rest.contains(&format!("TARGET={}", pools.display())),
        "not a pool target dir: {rest}"
    );
    assert!(
        rest.contains(&format!("REAL={}", s.real_cargo().display())),
        "{rest}"
    );
    assert!(!rest.contains(&s.bin.display().to_string()), "{rest}");
    assert_eq!(s.pool_runs(), 1);
}

/// A shell that lets programs have few files open (256 on macOS): cargo gets more, for the jobs
/// of the whole farm, both as the shim's and as `mmrc cargo`'s.
#[cfg(unix)]
#[test]
fn cargo_may_have_a_file_open_for_each_job() {
    for pool in [false, true] {
        let s = Shim::new();
        s.config(&format!("[cargo]\npool = {pool}\n"));
        let mut c = s.cargo(&["build"]);
        // SAFETY: setrlimit is async-signal-safe and reads a struct of its own.
        unsafe {
            use std::os::unix::process::CommandExt;
            c.pre_exec(|| {
                let mut l: libc::rlimit = std::mem::zeroed();
                libc::getrlimit(libc::RLIMIT_NOFILE, &mut l);
                l.rlim_cur = 256;
                match libc::setrlimit(libc::RLIMIT_NOFILE, &l) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        let (_, rest) = &s.builds()[0];
        let files = rest.split("FILES=").nth(1).unwrap();
        let files: u64 = files.split(' ').next().unwrap().parse().unwrap();
        assert!(files > 256, "{files}, pool {pool}");
    }
}

/// Plain cargo for another platform, with a C compiler for it here and `[cargo] pool = true`:
/// one build in the pool, linked with that compiler.
#[test]
fn plain_cargo_for_another_platform_builds_in_the_pool() {
    let s = Shim::new();
    // Its std is not asked for: the fake cargo needs none.
    s.config("accept_toolchain_installs = false\n[cargo]\npool = true\n");
    saying(&s.real.join("riscv64-linux-gnu-gcc"), "gcc");
    let args = ["build", "--target", "riscv64gc-unknown-linux-gnu"];
    let o = s.cargo(&args).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let builds = s.builds();
    assert_eq!(builds.len(), 1, "{:?}", s.calls());
    let (argv, rest) = &builds[0];
    assert!(argv.split(' ').any(|a| a == "build"), "{argv}");
    assert!(!argv.split(' ').any(|a| a == "cargo"), "{argv}");
    let pools = s.state.join("pools");
    assert!(
        rest.contains(&format!("TARGET={}", pools.display())),
        "not a pool target dir: {rest}"
    );
    assert_eq!(s.pool_runs(), 1);
}

/// Outside any project (`locate-project` fails) the pool makes no slots: cargo runs
/// as it would, on its own target dir.
#[test]
fn no_pool_outside_a_project() {
    let s = Shim::new();
    s.config("[cargo]\npool = true\n");
    let nowhere = s.root.join("nowhere");
    std::fs::create_dir_all(&nowhere).unwrap();
    let o = s.cargo(&["build"]).current_dir(&nowhere).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let builds = s.builds();
    assert_eq!(builds.len(), 1, "{:?}", s.calls());
    assert!(builds[0].1.contains("TARGET=unset"), "{:?}", builds[0]);
    let pools = s.state.join("pools");
    let made = std::fs::read_dir(&pools).map_or(0, |d| d.count());
    assert_eq!(made, 0, "pool slots made outside a project");
    assert_eq!(s.pool_runs(), 0);
}

/// A pooled plain cargo asks the real cargo its version once: the shim, the pool
/// it hands over to and the pool's overlay check share the answer.
#[test]
fn pooled_shim_run_asks_the_version_once() {
    let s = Shim::new();
    s.config("[cargo]\npool = true\n");
    let o = s.cargo(&["build"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(s.builds().len(), 1, "{:?}", s.calls());
    assert_eq!(s.pool_runs(), 1);
    assert_eq!(s.version_calls(), 1, "{:?}", s.calls());
}

/// `cargo +nightly build`: the toolchain override reaches the real cargo (rustup's proxy) as
/// its first argument.
#[test]
fn shim_passes_toolchain_override() {
    let s = Shim::new();
    let o = s.cargo(&["+nightly", "build"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let builds = s.builds();
    assert_eq!(builds.len(), 1, "{:?}", s.calls());
    let argv = &builds[0].0;
    assert!(
        argv.starts_with("+nightly ") && argv.ends_with(" build"),
        "{argv}"
    );
}

/// `--config KEY=VALUE` only reaches a cargo that takes it (1.63
/// on). An older toolchain (`+old`: a fake 1.62 that rejects it) gets its arguments as given,
/// through the shim and the pool. Every routed invocation asks `cargo -V` afresh (no memo); a
/// cargo whose version can't be read gets nothing added.
#[test]
fn old_cargo_gets_no_config_args() {
    let s = Shim::new();
    mmrc::sys::fs::symlink(BIN, s.bin.join(exe_name("mmrc-rustdoc"))).unwrap();
    let only = |s: &Shim| {
        let b = s.builds();
        assert_eq!(b.len(), 1, "{:?}", s.calls());
        b[0].0.clone()
    };
    for _ in 0..2 {
        let o = s.cargo(&["+old", "test"]).output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        assert_eq!(only(&s), "+old test");
        assert_eq!(s.version_calls(), 1, "asked each time: {:?}", s.calls());
        std::fs::remove_file(&s.log).unwrap();
    }
    s.cargo(&["test"]).output().unwrap();
    assert_eq!(s.version_calls(), 1, "{:?}", s.calls());
    assert!(only(&s).starts_with("--config "), "{:?}", s.calls());
    std::fs::remove_file(&s.log).unwrap();
    // Through the pool too.
    s.config("[cargo]\npool = true\n");
    let o = s.cargo(&["+old", "test"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(only(&s), "+old test");
    assert!(!s.state.join("cargo-versions").exists(), "no memo");
    // A version that can't be read: nothing added.
    let s = Shim::new();
    mmrc::sys::fs::symlink(BIN, s.bin.join(exe_name("mmrc-rustdoc"))).unwrap();
    for _ in 0..2 {
        let o = s
            .cargo(&["test"])
            .env("FAKE_CARGO_VERSION", "none")
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
    }
    assert_eq!(s.version_calls(), 2, "{:?}", s.calls());
    assert!(
        s.builds().iter().all(|(a, _)| a == "test"),
        "{:?}",
        s.calls()
    );
}

/// A directory whose toolchain is old (a rustup
/// `override set 1.62`: no toolchain file) used after a new one still gets no `--config`.
#[test]
fn old_directory_override_after_new_gets_no_config_args() {
    let s = Shim::new();
    let old = s.root.join("old");
    std::fs::create_dir_all(old.join("src")).unwrap();
    std::fs::copy(s.ws.join("Cargo.toml"), old.join("Cargo.toml")).unwrap();
    std::fs::write(old.join("src/lib.rs"), "").unwrap();
    for (dir, want_config) in [(&s.ws, true), (&old, false)] {
        let o = s
            .cargo(&["test"])
            .current_dir(dir)
            .env("FAKE_OLD_DIR", &old)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}: {}", dir.display(), text(&o.stderr));
        let b = s.builds();
        assert_eq!(b.len(), 1, "{:?}", s.calls());
        assert_eq!(b[0].0.starts_with("--config "), want_config, "{:?}", b[0]);
        std::fs::remove_file(&s.log).unwrap();
    }
}

/// `mmrc cargo` run straight runs the `cargo` on
/// `PATH`. A new one first, then an old one: the old one gets no `--config`.
#[test]
fn mmrc_cargo_follows_the_cargo_on_path() {
    let s = Shim::new();
    let old = s.root.join("old-bin");
    std::fs::create_dir_all(&old).unwrap();
    program(&old.join("cargo"), include_str!("common/shim_cargo.rs"));
    std::fs::write(old.join("version"), "1.62.0").unwrap();
    for (first, want_config) in [(&s.real, true), (&old, false)] {
        let path = search_path(&[first]);
        let mut c = Command::new(BIN);
        scrub(&mut c);
        let o = c
            .args(["cargo", "test"])
            .current_dir(&s.ws)
            .env("HOME", &s.home)
            .env("MMRC_DIR", &s.state)
            .env("MMRC_AUTOSTART", "0")
            .env("FAKE_LOG", &s.log)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{}: {}",
            first.display(),
            text(&o.stderr)
        );
        let b = s.builds();
        assert_eq!(b.len(), 1, "{:?}", s.calls());
        assert_eq!(b[0].0.starts_with("--config "), want_config, "{:?}", b[0]);
        std::fs::remove_file(&s.log).unwrap();
    }
}

/// Plain `cargo test` gets the runner and rustdoc as `--config` for that
/// one invocation (setup writes neither), unless something already sets them: a config file in
/// cargo's chain (a project's `cfg` runner too), or the environment. A project whose own
/// rustc wrapper is not mmrc gets the real cargo untouched.
#[test]
fn shim_admits_tests_per_invocation_unless_set() {
    let host = mmrc::remote::server::host_triple();
    let s = Shim::new();
    let link = s.bin.join(exe_name("mmrc-rustdoc"));
    mmrc::sys::fs::symlink(BIN, &link).unwrap();
    let rf = mmrc::sys::fs::simplified(&Path::new(BIN).canonicalize().unwrap());
    let toml = |p: &Path| toml_edit::Value::from(p.display().to_string());
    let runner = format!("--config target.{host}.runner=[{}, \"run\"]", toml(&rf));
    let rustdoc = format!("--config build.rustdoc={}", toml(&link));
    let argv = |s: &Shim| -> (String, String) {
        let b = s.builds();
        assert_eq!(b.len(), 1, "{:?}", s.calls());
        std::fs::remove_file(&s.log).unwrap();
        b[0].clone()
    };
    let o = s.cargo(&["+stable", "test", "-q"]).output().unwrap();
    assert!(o.status.success(), "{}", text(&o.stderr));
    let (a, rest) = argv(&s);
    assert_eq!(a, format!("+stable {runner} {rustdoc} test -q"));
    assert!(in_place(&rest), "not exec'd: {rest}");
    // Not for unrouted subcommands.
    s.cargo(&["frobnicate"]).output().unwrap();
    assert_eq!(s.calls()[0].0, "frobnicate");
    std::fs::remove_file(&s.log).unwrap();
    // A project's cfg runner: kept (the triple key would beat it), rustdoc still added.
    let dotcargo = s.ws.join(".cargo");
    std::fs::create_dir_all(&dotcargo).unwrap();
    std::fs::write(
        dotcargo.join("config.toml"),
        format!(
            "[target.'cfg({})']\nrunner = \"my-runner\"\n",
            std::env::consts::FAMILY
        ),
    )
    .unwrap();
    s.cargo(&["test"]).output().unwrap();
    assert_eq!(argv(&s).0, format!("{rustdoc} test"));
    // The environment's runner and rustdoc: nothing added.
    std::fs::remove_file(dotcargo.join("config.toml")).unwrap();
    let var = format!(
        "CARGO_TARGET_{}_RUNNER",
        host.to_uppercase().replace('-', "_")
    );
    s.cargo(&["test"])
        .env(&var, "env-runner")
        .env("RUSTDOC", "/x/rustdoc")
        .output()
        .unwrap();
    assert_eq!(argv(&s).0, "test");
    // A wrapper of the project's own, in its config or the environment: cargo untouched.
    std::fs::write(
        dotcargo.join("config.toml"),
        "[build]\nrustc-wrapper = \"sccache\"\n",
    )
    .unwrap();
    s.cargo(&["test"]).output().unwrap();
    let (a, rest) = argv(&s);
    assert_eq!(a, "test");
    assert!(in_place(&rest), "not exec'd: {rest}");
    std::fs::remove_file(dotcargo.join("config.toml")).unwrap();
    s.cargo(&["test"])
        .env("RUSTC_WRAPPER", "/opt/sccache")
        .output()
        .unwrap();
    assert_eq!(argv(&s).0, "test");
    // mmrc as the wrapper (setup's): admitted.
    s.cargo(&["test"])
        .env("RUSTC_WRAPPER", BIN)
        .output()
        .unwrap();
    assert_eq!(argv(&s).0, format!("{runner} {rustdoc} test"));
    // The pool adds them too, and its slot as the target and build dir.
    s.config("[cargo]\npool = true\n");
    s.cargo(&["test"]).output().unwrap();
    let a = argv(&s).0;
    let (dir, build) = a
        .strip_prefix(&format!("{runner} {rustdoc} --config build.target-dir="))
        .and_then(|a| a.strip_suffix(" test"))
        .and_then(|a| a.split_once(" --config build.build-dir="))
        .unwrap_or_else(|| panic!("{a}"));
    assert_eq!(dir, build);
    let dir: toml_edit::Value = dir.parse().unwrap();
    assert!(Path::new(dir.as_str().unwrap()).ends_with("slot-0"), "{a}");
}

/// With `MMRC_DISABLE=1`, an unknown subcommand, or no state dir, the shim becomes the
/// real cargo (same argv, same process) and runs no pool.
#[test]
fn shim_execs_real_cargo_when_disabled() {
    for (args, disable, no_state) in [
        (&["build", "--release"][..], true, false),
        (&["frobnicate", "x"][..], false, false),
        (&["build"][..], false, true),
    ] {
        let s = Shim::new();
        if no_state {
            std::fs::remove_dir_all(&s.state).unwrap();
        }
        let mut c = s.cargo(args);
        if disable {
            c.env("MMRC_DISABLE", "1");
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
        let calls = s.calls();
        assert_eq!(calls.len(), 1, "{args:?}: {calls:?}");
        assert_eq!(calls[0].0, args.join(" "));
        assert!(
            in_place(&calls[0].1),
            "{args:?}: not exec'd: {}",
            calls[0].1
        );
        if !no_state {
            assert_eq!(s.pool_runs(), 0, "{args:?}");
        }
    }
}

/// A `cargo` run under the pool's `CARGO_HOME` overlay
/// (`MMRC_CARGO_HOME_REAL` set) that the shim `exec`s straight to the real cargo
/// (unrouted, disabled, no state) gets the real `CARGO_HOME` back, the variable dropped.
#[test]
fn shim_exec_restores_real_cargo_home() {
    for (args, disable) in [(&["frobnicate"][..], false), (&["build"][..], true)] {
        let s = Shim::new();
        let mut c = s.cargo(args);
        c.env("CARGO_HOME", s.root.join("overlay"))
            .env("MMRC_CARGO_HOME_REAL", s.root.join("real-home"));
        if disable {
            c.env("MMRC_DISABLE", "1");
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", text(&o.stderr));
        let calls = s.calls();
        assert_eq!(calls.len(), 1, "{args:?}: {calls:?}");
        let want = format!("CH={} | CHR=unset |", s.root.join("real-home").display());
        assert!(calls[0].1.contains(&want), "{args:?}: {}", calls[0].1);
    }
}

/// A `PATH` that names the shim's dir and no other cargo (a profile without rustup's line, a
/// service's own): the shim runs the cargo where rustup puts it, `$CARGO_HOME/bin`.
#[test]
fn shim_finds_rustups_cargo_off_the_path() {
    let s = Shim::new();
    let dirs = [s.home.join(".cargo"), s.root.join("ch")];
    for d in &dirs {
        program(
            &d.join("bin").join("cargo"),
            include_str!("common/shim_cargo.rs"),
        );
    }
    let path = search_path(&[&s.bin]);
    for (home, set) in [(&dirs[0], false), (&dirs[1], true)] {
        let mut c = s.cargo_with_path(&path, &["frobnicate"]);
        c.env_remove("CARGO_HOME");
        if set {
            c.env("CARGO_HOME", home);
        }
        check(run(&mut c, "cargo"), "cargo through the shim");
        let real = home.join("bin").join(exe_name("cargo"));
        let calls = s.calls();
        let last = &calls.last().unwrap().1;
        assert!(last.contains(&format!("REAL={}", real.display())), "{last}");
    }
}

/// The shim's dir twice on `PATH`, a symlinked alias of it, another link to mmrc named
/// `cargo`, and `MMRC_REAL_CARGO` naming the shim: the real cargo is still found, and
/// nothing recurses.
#[test]
fn shim_never_recurses() {
    let s = Shim::new();
    let alias = s.root.join("alias");
    mmrc::sys::fs::symlink(&s.bin, &alias).unwrap();
    let other = s.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    mmrc::sys::fs::symlink(BIN, other.join(exe_name("cargo"))).unwrap();
    let path = search_path(&[&s.bin, &s.bin, &alias, &other, &s.real]);
    let mut c = s.cargo_with_path(&path, &["frobnicate"]);
    c.env("MMRC_REAL_CARGO", s.shim());
    let run = spawn(&mut c, "cargo through the shim");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut run = run;
    while run.running() {
        assert!(
            Instant::now() < deadline,
            "the shim never ended: it recurses"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    check(run.wait(), "cargo through the shim");
    let calls = s.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let rest = &calls[0].1;
    assert!(
        rest.contains(&format!("REAL={}", s.real_cargo().display())),
        "{rest}"
    );
    let path = rest.split(" | ").next().unwrap();
    let path: Vec<_> = std::env::split_paths(path.strip_prefix("PATH=").unwrap()).collect();
    for d in [&s.bin, &alias, &other] {
        assert!(!path.contains(d), "{} still on PATH: {rest}", d.display());
    }
}

/// The shim never recurses even where its own identity is unknown
/// (`current_exe` failing, `HOME` not the profile's) or the "real" cargo is a copy of mmrc:
/// what it already `exec`d in this process is never taken again, and past
/// `MMRC_SHIM_DEPTH` 16 it runs the real cargo unrouted rather than loop.
#[test]
fn shim_loop_guard_needs_no_current_exe() {
    let s = Shim::new();
    // A bounded wait that kills a looping shim (an `exec` loop keeps its pid).
    let finish = |c: &mut Command, what: &str| {
        let mut child = c
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{what}: the shim recurses");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    };
    let real_only = |s: &Shim| {
        let calls = s.calls();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0]
                .1
                .contains(&format!("REAL={}", s.real_cargo().display())),
            "{calls:?}"
        );
    };
    // No identity, another HOME, the hint naming the shim.
    let mut c = s.cargo(&["frobnicate"]);
    c.env("MMRC_TEST_NO_CURRENT_EXE", "1")
        .env("HOME", s.root.join("elsewhere"))
        .env("MMRC_REAL_CARGO", s.shim());
    check(finish(&mut c, "no identity"), "no identity");
    real_only(&s);
    // Two copies of mmrc named `cargo` ahead of the real one.
    std::fs::remove_file(&s.log).unwrap();
    let mut dirs = vec![s.bin.clone()];
    for n in ["a", "b"] {
        let d = s.root.join(n);
        std::fs::create_dir_all(&d).unwrap();
        common::program::copy_program(Path::new(BIN), &d.join(exe_name("cargo")));
        dirs.push(d);
    }
    dirs.push(s.real.clone());
    let dirs: Vec<&Path> = dirs.iter().map(|d| &**d).collect();
    let path = search_path(&dirs);
    let mut c = s.cargo_with_path(&path, &["frobnicate"]);
    check(finish(&mut c, "copies"), "copies");
    real_only(&s);
    // Too deep: the real cargo, unrouted (no pool, nothing added).
    std::fs::remove_file(&s.log).unwrap();
    s.config("[cargo]\npool = true\n");
    let mut c = s.cargo(&["test"]);
    c.env("MMRC_SHIM_DEPTH", "16");
    let o = finish(&mut c, "too deep");
    assert!(o.status.success(), "{}", text(&o.stderr));
    let calls = s.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "test");
    assert!(calls[0].1.contains("TARGET=unset"), "{calls:?}");
    assert_eq!(s.pool_runs(), 0);
}

/// While another cargo holds the checkout's build dir, plain `cargo check` (and test, bench,
/// run, clippy) builds in a free pool slot, also with a target dir configured elsewhere, and
/// says so; `cargo build`, `test --no-run` and an explicit `--target-dir` wait as cargo does,
/// as does everything once the lock is free or with `when_busy = false`.
#[test]
fn busy_checkout_routes_check_to_a_slot() {
    let s = Shim::new();
    let shared = s.root.join("shared-target");
    let lock_dir = shared.join("debug");
    std::fs::create_dir_all(&lock_dir).unwrap();
    let lock = std::fs::File::create(lock_dir.join(".cargo-build-lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX).unwrap();
    std::fs::create_dir_all(s.ws.join(".cargo")).unwrap();
    let config = s.ws.join(".cargo/config.toml");
    let place = toml_edit::Value::from(shared.display().to_string());
    std::fs::write(&config, format!("[build]\ntarget-dir = {place}\n")).unwrap();
    let run = |args: &[&str]| {
        let _ = std::fs::remove_file(&s.log);
        let o = s.cargo(args).env("FAKE_TARGET", &shared).output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        let builds = s.builds();
        assert_eq!(builds.len(), 1, "{builds:?}");
        (builds[0].1.clone(), text(&o.stderr))
    };
    let (line, err) = run(&["check"]);
    let pools = s.state.join("pools");
    assert!(
        line.contains(&format!("TARGET={}", pools.display())),
        "{line}"
    );
    assert!(err.contains("another cargo is building"), "{err}");
    let (line, _) = run(&["test", "--lib"]);
    assert!(
        line.contains(&format!("TARGET={}", pools.display())),
        "{line}"
    );
    // Options first, nextest and an alias of `run` too.
    std::fs::write(
        &config,
        format!("[build]\ntarget-dir = {place}\n[alias]\nxtask = \"run -p xtask --\"\n"),
    )
    .unwrap();
    for moves in [
        &["--config", "net.offline=true", "check"][..],
        &["nextest", "run"],
        &["xtask", "ci"],
    ] {
        let (line, err) = run(moves);
        let slot = format!("TARGET={}", pools.display());
        assert!(line.contains(&slot), "{moves:?}: {line}\n{err}");
    }
    for waits in [
        &["build"][..],
        &["doc"],
        &["test", "--no-run"],
        &["check", "--target-dir", "x"],
        &["check", "--release"],
    ] {
        let (line, err) = run(waits);
        assert!(line.contains("TARGET=unset"), "{waits:?}: {line}");
        assert!(!err.contains("another cargo"), "{waits:?}: {err}");
    }
    s.config("[cargo]\nwhen_busy = false\n");
    let (line, _) = run(&["check"]);
    assert!(line.contains("TARGET=unset"), "off: {line}");
    s.config("");
    drop(lock);
    let (line, _) = run(&["check"]);
    assert!(line.contains("TARGET=unset"), "free: {line}");
}

/// `mmrc cargo` with a target dir configured elsewhere builds there while it is free, and in a
/// slot while another cargo holds it; `build` builds there either way.
#[test]
fn a_configured_target_dir_is_used_while_free() {
    let s = Shim::new();
    let shared = s.root.join("shared-target");
    std::fs::create_dir_all(shared.join("debug")).unwrap();
    std::fs::create_dir_all(s.ws.join(".cargo")).unwrap();
    let place = toml_edit::Value::from(shared.display().to_string());
    let config = format!("[build]\ntarget-dir = {place}\n");
    std::fs::write(s.ws.join(".cargo/config.toml"), config).unwrap();
    let run = |sub: &str| {
        let _ = std::fs::remove_file(&s.log);
        let like = s.cargo(&[]);
        let mut c = Command::new(BIN);
        c.args(["cargo", sub]).current_dir(&s.ws);
        for (k, v) in like.get_envs() {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        let o = c.env("FAKE_TARGET", &shared).output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        s.builds()[0].1.clone()
    };
    assert!(run("check").contains("TARGET=unset"), "free");
    let lock = std::fs::File::create(shared.join("debug/.cargo-build-lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX).unwrap();
    let slot = format!("TARGET={}", s.state.join("pools").display());
    assert!(run("check").contains(&slot), "held");
    assert!(run("build").contains("TARGET=unset"), "picked up by path");
}

/// Plain cargo costs no other run of cargo first: where it builds is plain (`target`, its lock
/// free) and its version known from the run before. A held lock there is still seen.
#[test]
fn plain_cargo_starts_no_cargo_first() {
    let s = Shim::new();
    let calls = |args: &[&str]| {
        let _ = std::fs::remove_file(&s.log);
        let o = s.cargo(args).output().unwrap();
        assert!(o.status.success(), "{}", text(&o.stderr));
        s.calls()
    };
    let first = calls(&["check"]);
    assert_eq!(first.len(), 2, "its version, then the build: {first:?}");
    assert_eq!(calls(&["check"]).len(), 1);
    // Another toolchain is asked.
    assert_eq!(calls(&["+old", "check"])[0].0, "+old -V");
    let dir = s.ws.join("target/debug");
    std::fs::create_dir_all(&dir).unwrap();
    let lock = std::fs::File::create(dir.join(".cargo-build-lock")).unwrap();
    mmrc::sys::flock(&lock, mmrc::sys::LOCK_EX).unwrap();
    calls(&["check"]);
    let pools = format!("TARGET={}", s.state.join("pools").display());
    assert!(s.builds()[0].1.contains(&pools), "{:?}", s.calls());
}

/// A `cargo` that puts the shim's dir (`$SHIM_BIN`) back first on `PATH` and runs `cargo` as a
/// child, 60 levels deep at most (then it exits 99). Each run adds a line to `$WRAPPER_RUNS`.
const LOOPING_CARGO: &str = r#"use std::io::Write;
use std::path::PathBuf;
use std::process::{exit, Command};
fn main() {
    if let Some(runs) = std::env::var_os("WRAPPER_RUNS") {
        let f = std::fs::OpenOptions::new().create(true).append(true).open(runs);
        f.unwrap().write_all(b"x\n").unwrap();
    }
    let n = std::env::var("LOOPN").map_or(0, |n| n.parse::<u32>().unwrap()) + 1;
    if n >= 60 {
        exit(99);
    }
    let path = std::env::var_os("PATH").unwrap();
    let shim = PathBuf::from(std::env::var_os("SHIM_BIN").unwrap());
    let path = std::env::join_paths([shim].into_iter().chain(std::env::split_paths(&path)));
    let st = Command::new("cargo")
        .args(std::env::args_os().skip(1))
        .env("LOOPN", n.to_string())
        .env("PATH", path.unwrap())
        .status();
    exit(st.unwrap().code().unwrap_or(1));
}
"#;

/// A `cargo` wrapper that puts the shim back first on `PATH` and runs
/// `cargo` as a child (a spawn loop, a new pid each pass) is stopped at depth 32 with exit 126
/// and the loop error. The wrapper caps itself at 60 levels (exit 99) so a missing stop ends.
#[test]
fn spawn_loop_through_a_wrapper_stops() {
    let s = Shim::new();
    let wrap = s.root.join("wrap");
    std::fs::create_dir_all(&wrap).unwrap();
    program(&wrap.join("cargo"), LOOPING_CARGO);
    let path = search_path(&[&s.bin, &wrap, &s.real]);
    let mut c = s.cargo_with_path(&path, &["frobnicate"]);
    c.env("SHIM_BIN", &s.bin);
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the loop never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    let o = child.wait_with_output().unwrap();
    assert_eq!(o.status.code(), Some(126), "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("cargo shim loop"),
        "{}",
        text(&o.stderr)
    );
    assert!(s.calls().is_empty(), "{:?}", s.calls());
}

/// In a spawn loop on a routed command, the shim's `cargo -V` check must not
/// re-enter the loop at every level: it runs one level deep at most (and quietly), so the
/// command ends in 126 with one loop error and a bounded number of wrapper runs.
#[test]
fn spawn_loop_on_a_routed_command_stays_bounded() {
    let s = Shim::new();
    let wrap = s.root.join("wrap");
    let runs = s.root.join("wrapper-runs");
    std::fs::create_dir_all(&wrap).unwrap();
    program(&wrap.join("cargo"), LOOPING_CARGO);
    let path = search_path(&[&s.bin, &wrap, &s.real]);
    let mut c = s.cargo_with_path(&path, &["test"]);
    c.env("SHIM_BIN", &s.bin).env("WRAPPER_RUNS", &runs);
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the loop never ended");
        std::thread::sleep(Duration::from_millis(20));
    }
    let o = child.wait_with_output().unwrap();
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(126), "{err}");
    assert_eq!(err.matches("cargo shim loop").count(), 1, "{err}");
    let n = std::fs::read_to_string(&runs).unwrap().lines().count();
    // The loop itself (32 levels), at most two wrapper runs per routed level's check, and two
    // for the first level's look at the build dir's lock.
    assert!(n <= 32 + 2 * 16 + 2, "{n} wrapper runs");
    assert!(s.calls().is_empty(), "{:?}", s.calls());
}

// ---- Admitted work that compiles through the daemon ----

/// A program that compiles one lib in a new dir of `$NESTED_TMP` through the mmrc wrapper
/// `$NESTED_MMRC`, the variable `$UNSET` names unset first, and prints `NESTED_OK`.
const NESTED: &str = r#"fn main() {
    let var = |k| std::env::var_os(k).unwrap();
    let id = std::process::id();
    let dir = std::path::PathBuf::from(var("NESTED_TMP")).join(format!("n.{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    let lib = dir.join("lib.rs");
    std::fs::write(&lib, format!("pub fn f() -> u32 {{ {id} }}\n")).unwrap();
    let mut c = std::process::Command::new(var("NESTED_MMRC"));
    if let Some(k) = std::env::var_os("UNSET").filter(|k| !k.is_empty()) {
        c.env_remove(k);
    }
    c.args(["rustc", "--crate-name", "nested", "--crate-type", "lib", "--edition", "2021"]);
    c.arg(&lib).arg("--out-dir").arg(&dir).arg("--emit=link");
    assert!(c.status().unwrap().success());
    println!("NESTED_OK");
}
"#;

/// A daemon of `cores` slots (config written before it starts) in a fresh world, and a "test
/// binary" (`<root>/t/debug/deps/nested-0123456789abcdef`) that compiles one lib through the
/// mmrc wrapper, `$UNSET` unset first (to drop `MMRC_GRANT`: the parent-chain check),
/// and prints `NESTED_OK`.
fn nested_world(cores: u32) -> (World, Daemon, PathBuf) {
    let w = World::new();
    let dir = w.rf_dir("rf");
    write_config_in(&dir, &format!("cores = {cores}\n"));
    let d = start_daemon(&dir);
    let deps = w.root.join("t/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let bin = program(&deps.join("nested-0123456789abcdef"), NESTED);
    (w, d, bin)
}

/// `mmrc run <bin>` for daemon `d`, with `NESTED_TMP` under the world.
fn nested_run(w: &World, d: &Daemon, bin: &Path, unset: &str) -> Command {
    let tmp = w.root.join("nested-tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let mut c = rf(&d.dir, &["run", bin.to_str().unwrap()]);
    c.env("MMRC_AUTOSTART", "0")
        .env("NESTED_TMP", &tmp)
        .env("NESTED_MMRC", BIN)
        .env("UNSET", unset)
        .stdin(Stdio::null());
    c
}

/// cores = 1: the test holds the only slot; its nested compile runs on its grant instead of
/// queueing behind it (by `MMRC_GRANT`, and with it unset, by the parent chain).
#[test]
fn nested_compile_under_admitted_test_runs() {
    let (w, d, bin) = nested_world(1);
    for unset in ["", "MMRC_GRANT"] {
        let run = spawn(&mut nested_run(&w, &d, &bin, unset), "mmrc run");
        let o = check(within(run, Duration::from_secs(120)), "mmrc run");
        assert!(
            text(&o.stdout).contains("NESTED_OK"),
            "{unset}: {}",
            text(&o.stderr)
        );
    }
    assert_eq!(d.stats()["admitted_tests"], 2);
}

/// cores = 4: two tests at once, each holding its grant (1 + 4 / 4 tokens: every slot), and
/// each compiling through the daemon: both finish.
#[test]
fn concurrent_tests_with_nested_compiles_finish() {
    let (w, d, bin) = nested_world(4);
    let runs: Vec<Running> = (0..2)
        .map(|_| spawn(&mut nested_run(&w, &d, &bin, ""), "mmrc run"))
        .collect();
    for r in runs {
        let o = check(within(r, Duration::from_secs(120)), "mmrc run");
        assert!(text(&o.stdout).contains("NESTED_OK"), "{}", text(&o.stderr));
    }
}

/// With no daemon (every build script and compile capped) and a cap of one
/// slot, a build script that compiles through the mmrc wrapper (a nested cargo, as
/// wasm-builder does) holds the only slot: its nested compile shares that slot
/// (`MMRC_FALLBACK_SLOT`) instead of waiting out `CAP_MAX_WAIT` behind its own ancestor.
#[test]
fn nested_compile_under_capped_build_script_shares_its_slot() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    std::fs::create_dir_all(dir.join("fallback")).unwrap();
    std::fs::write(dir.join("fallback/cap"), "1\n").unwrap();
    let tmp = w.root.join("nested-tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let build = program(&w.root.join("build-script-build"), NESTED);
    let mut c = rf(&dir, &["build-script", build.to_str().unwrap()]);
    c.env("MMRC_AUTOSTART", "0")
        .env("NESTED_TMP", &tmp)
        .env("NESTED_MMRC", BIN)
        .env("CARGO_PKG_NAME", "outer")
        .stdin(Stdio::null());
    let run = spawn(&mut c, "mmrc build-script");
    let o = check(within(run, Duration::from_secs(60)), "mmrc build-script");
    assert!(text(&o.stdout).contains("NESTED_OK"), "{}", text(&o.stderr));
}

/// `r`'s output if it ends within `limit` (else it is killed and the test fails: a hang).
fn within(mut r: Running, limit: Duration) -> Output {
    let deadline = Instant::now() + limit;
    while r.running() {
        if Instant::now() > deadline {
            let _ = r.child.kill();
            panic!("{}: still running after {limit:?} (deadlocked)", r.what);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    r.wait()
}

/// A grant id names its daemon instance. One from another daemon (or an
/// earlier life of this one) whose slot id matches a live grant here is not borrowed under it:
/// it queues like any request.
#[test]
fn grant_of_another_daemon_never_borrows() {
    let grant_of = |h: &Harness, work: &std::process::Child| {
        let mut c = admit(h, AdmitKind::Test, work.id());
        match next(&mut c) {
            ServerMsg::Admitted { grant, .. } => (c, grant),
            m => panic!("expected Admitted, got {m:?}"),
        }
    };
    let (a, b) = (
        Harness::start(cfg(1), |_| {}),
        Harness::start(cfg(1), |_| {}),
    );
    let (mut wa, mut wb, mut inner) = (sleeper(60), sleeper(60), sleeper(60));
    let (ca, ga) = grant_of(&a, &wa);
    let (cb, gb) = grant_of(&b, &wb);
    assert_ne!(ga, gb, "grant ids name their daemon");
    let mut s = dial(&b.state.paths.socket);
    let req = AdmitRequest {
        kind: AdmitKind::Test,
        cargo_pid: 0,
        target_dir: None,
        krate: "inner".into(),
        pid: inner.id(),
        grant: Some(ga),
        via: None,
    };
    write_frame(&mut s, &ClientMsg::Admit(req)).unwrap();
    assert_eq!(next(&mut s), ServerMsg::Queued, "a stale grant borrowed");
    for w in [&mut wa, &mut wb, &mut inner] {
        let _ = w.kill();
        let _ = w.wait();
    }
    drop((ca, cb, s));
}

/// A test `pid` run on grant `grant` asks to be admitted.
fn borrow(h: &Harness, grant: u64, pid: u32) -> mmrc::sys::net::UnixStream {
    let mut s = dial(&h.state.paths.socket);
    let req = AdmitRequest {
        kind: AdmitKind::Test,
        cargo_pid: 0,
        target_dir: None,
        krate: "inner".into(),
        pid,
        grant: Some(grant),
        via: None,
    };
    write_frame(&mut s, &ClientMsg::Admit(req)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s
}

/// Borrowed work held back by the memory gate is a legitimate wait: the
/// client is told `Queued` (so it waits, not taking silence for a stall), and is admitted once
/// memory allows.
#[test]
fn borrowed_memory_wait_is_queued() {
    let h = Harness::start(cfg(4), |o| {
        o.test_mem = Some(mmrc::daemon::memory::MemSample {
            available: 1 << 40,
            physical: 1 << 40,
            pressure: mmrc::daemon::memory::Pressure::Critical,
        });
        o.mem_resample = Duration::from_millis(50);
    });
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let grant = match next(&mut c) {
        ServerMsg::Admitted { grant, .. } => grant,
        m => panic!("expected Admitted, got {m:?}"),
    };
    // Nothing else runs than the work that waits on it: the first goes in, the next waits.
    let mut first = sleeper(60);
    let mut f = borrow(&h, grant, first.id());
    match next(&mut f) {
        ServerMsg::Admitted { .. } => {}
        m => panic!("expected Admitted at once, got {m:?}"),
    }
    let mut inner = sleeper(60);
    let mut s = borrow(&h, grant, inner.id());
    assert_eq!(next(&mut s), ServerMsg::Queued, "a silent memory wait");
    // Memory allows it once nothing else runs.
    let _ = first.kill();
    let _ = first.wait();
    drop(f);
    match next(&mut s) {
        ServerMsg::Admitted { tokens, .. } => assert_eq!(tokens, 1),
        m => panic!("expected Admitted, got {m:?}"),
    }
    let _ = inner.kill();
    let _ = inner.wait();
    let _ = work.kill();
    let _ = work.wait();
    drop(c);
}

/// Under memory "warn" two build scripts hold the work floor: a build script one of them runs
/// on its grant (a nested cargo's) is admitted at once, not held on memory until the queue's
/// safety net, while one on no grant still waits.
#[test]
fn nested_build_script_under_warn_is_never_held_by_its_lender() {
    use mmrc::daemon::memory::{MemSample, Pressure};
    let h = Harness::start(cfg(18), |o| o.mem_resample = Duration::from_millis(50));
    let mut scripts = [sleeper(60), sleeper(60)];
    let mut conns = Vec::new();
    let mut grants = Vec::new();
    for w in &scripts {
        let mut c = admit(&h, AdmitKind::BuildScript, w.id());
        match next(&mut c) {
            ServerMsg::Admitted { grant, .. } => grants.push(grant),
            m => panic!("expected Admitted, got {m:?}"),
        }
        conns.push(c);
    }
    let warn = MemSample {
        available: 60 << 30,
        physical: 64 << 30,
        pressure: Pressure::Warn,
    };
    h.state
        .admission
        .set_memory(std::sync::Arc::new(move || Ok(warn)));
    let mut inner = sleeper(60);
    let mut s = dial(&h.state.paths.socket);
    let req = AdmitRequest {
        kind: AdmitKind::BuildScript,
        cargo_pid: 0,
        target_dir: None,
        krate: "build_script_build".into(),
        pid: inner.id(),
        grant: Some(grants[0]),
        via: None,
    };
    write_frame(&mut s, &ClientMsg::Admit(req)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    match next(&mut s) {
        ServerMsg::Admitted { .. } => {}
        m => panic!("expected Admitted at once, got {m:?}"),
    }
    let mut other = sleeper(60);
    let mut c = admit(&h, AdmitKind::BuildScript, other.id());
    assert_eq!(
        next(&mut c),
        ServerMsg::Queued,
        "on no grant: held on memory"
    );
    for w in scripts.iter_mut().chain([&mut inner, &mut other]) {
        let _ = w.kill();
        let _ = w.wait();
    }
    drop((conns, s, c));
}

/// A test that notes a termination request (SIGTERM; on Windows the console's Ctrl-C): it
/// writes `got` to `$MARK` and exits 0. `$READY` appears, holding its pid, once it takes them.
const TERMINABLE: &str = r#"use std::sync::atomic::{AtomicBool, Ordering};
static GOT: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
fn take_requests() {
    extern "C" fn note(_: i32) {
        GOT.store(true, Ordering::SeqCst);
    }
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe { signal(15, note) };
}
#[cfg(windows)]
fn take_requests() {
    unsafe extern "system" fn note(_: u32) -> i32 {
        GOT.store(true, Ordering::SeqCst);
        1
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    assert_ne!(unsafe { SetConsoleCtrlHandler(Some(note), 1) }, 0);
}
fn main() {
    take_requests();
    let ready = std::path::PathBuf::from(std::env::var_os("READY").unwrap());
    let aside = ready.with_extension("tmp");
    std::fs::write(&aside, std::process::id().to_string()).unwrap();
    std::fs::rename(&aside, &ready).unwrap();
    for _ in 0..300 {
        if GOT.load(Ordering::SeqCst) {
            std::fs::write(std::env::var_os("MARK").unwrap(), "got\n").unwrap();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
"#;

/// When the daemon can't follow the work (`watching` false: no process
/// watcher), `mmrc run` stays its parent and passes SIGTERM (and SIGINT, SIGHUP) on, so a
/// `kill` of the runner ends the test rather than orphaning it. On Windows the console sends
/// Ctrl-C to both: the test takes it, and the runner stays until the test ends.
#[test]
fn unwatched_runner_forwards_signals() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let d = start_daemon_with(
        Path::new(BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &[("MMRC_TEST_FAIL_PROCWATCH", std::ffi::OsStr::new("1"))],
    );
    let deps = w.root.join("t/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let (ready, mark) = (w.root.join("ready"), w.root.join("mark"));
    let bin = program(&deps.join("sig-0123456789abcdef"), TERMINABLE);
    let mut c = rf(&d.dir, &["run", bin.to_str().unwrap()]);
    c.env("MMRC_AUTOSTART", "0")
        .env("READY", &ready)
        .env("MARK", &mark)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    common::console::own(&mut c);
    let mut run = c.spawn().unwrap();
    until("the test started", || ready.is_file());
    let child: u32 = std::fs::read_to_string(&ready).unwrap().parse().unwrap();
    let runner = run.id();
    assert_ne!(child, runner, "not watched: the runner stays the parent");
    // SAFETY: signalling the runner this test spawned.
    #[cfg(unix)]
    unsafe {
        libc::kill(runner as libc::pid_t, libc::SIGTERM)
    };
    #[cfg(windows)]
    common::console::press(runner, common::console::Key::CtrlC);
    let deadline = Instant::now() + Duration::from_secs(20);
    while run.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = run.kill();
            panic!("mmrc run: still running after it was asked to end");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let o = run.wait_with_output().unwrap();
    assert!(mark.is_file(), "the request never reached the test");
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));
    assert_eq!(d.stats()["admitted_tests"], 1);
}

/// A borrowed request held back by memory has the queue's safety net: past
/// `queue_timeout` it is told `GiveUp(QueueTimeout)` (the client then runs through the cap).
#[test]
fn borrowed_memory_wait_has_the_safety_net() {
    let h = Harness::start(cfg(4), |o| {
        o.test_mem = Some(mmrc::daemon::memory::MemSample {
            available: 1 << 40,
            physical: 1 << 40,
            pressure: mmrc::daemon::memory::Pressure::Critical,
        });
        o.mem_resample = Duration::from_millis(50);
        o.queue_timeout = Duration::from_millis(300);
    });
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let grant = match next(&mut c) {
        ServerMsg::Admitted { grant, .. } => grant,
        m => panic!("expected Admitted, got {m:?}"),
    };
    // Nothing else runs than the work that waits on it: the first goes in, the next waits.
    let mut first = sleeper(60);
    let mut f = borrow(&h, grant, first.id());
    match next(&mut f) {
        ServerMsg::Admitted { .. } => {}
        m => panic!("expected Admitted at once, got {m:?}"),
    }
    let mut inner = sleeper(60);
    let mut s = borrow(&h, grant, inner.id());
    assert_eq!(next(&mut s), ServerMsg::Queued);
    assert_eq!(
        next(&mut s),
        ServerMsg::GiveUp(mmrc::protocol::GiveUpReason::QueueTimeout)
    );
    for w in [&mut work, &mut first, &mut inner] {
        let _ = w.kill();
        let _ = w.wait();
    }
    drop((c, f));
}

/// The queue's safety net: a request queued past `queue_timeout` is told
/// `GiveUp(QueueTimeout)` (the client then runs it through the fallback cap).
#[test]
fn queued_past_safety_net_gives_up() {
    let h = Harness::start(cfg(1), |o| o.queue_timeout = Duration::from_millis(300));
    let _held = h.state.admission.acquire(Kind::Local);
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    assert_eq!(next(&mut c), ServerMsg::Queued);
    assert_eq!(
        next(&mut c),
        ServerMsg::GiveUp(mmrc::protocol::GiveUpReason::QueueTimeout)
    );
    // Its ticket goes right after the answer: this thread may have read that first.
    let until = Instant::now() + Duration::from_secs(60);
    while h.state.admission.waiting() > 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(h.state.admission.waiting(), 0, "it left the queue");
    let _ = work.kill();
    let _ = work.wait();
}

/// Admitted work's grant: an `Admit` naming it (a test that runs another test) is admitted
/// at once without a core token, though every slot is held.
#[test]
fn admit_under_live_grant_borrows() {
    let h = Harness::start(cfg(1), |_| {});
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let grant = match next(&mut c) {
        ServerMsg::Admitted {
            grant, watching, ..
        } => {
            assert!(watching, "its pid is followed");
            grant
        }
        m => panic!("expected Admitted, got {m:?}"),
    };
    assert_eq!(in_use(&h), 1);
    let mut inner = sleeper(60);
    let mut s = dial(&h.state.paths.socket);
    let req = AdmitRequest {
        kind: AdmitKind::Test,
        cargo_pid: 0,
        target_dir: None,
        krate: "inner".into(),
        pid: inner.id(),
        grant: Some(grant),
        via: None,
    };
    write_frame(&mut s, &ClientMsg::Admit(req)).unwrap();
    match next(&mut s) {
        ServerMsg::Admitted { tokens, .. } => assert_eq!(tokens, 1),
        m => panic!("expected Admitted at once, got {m:?}"),
    }
    assert_eq!(in_use(&h), 1, "borrowed: no core token");
    for w in [&mut work, &mut inner] {
        let _ = w.kill();
        let _ = w.wait();
    }
    drop((c, s));
    until("the slots back", || in_use(&h) == 0);
}

/// A borrowed request (under admitted work's grant) that finds an identical compile led by an
/// unrelated request still queued for a slot (cores 1, the token held by the admitted work
/// itself) does not wait behind it: it runs rustc itself at once, uncached.
#[test]
fn borrowed_follower_of_a_queued_leader_runs_itself() {
    let h = Harness::start(cfg(1), |o| o.heartbeat = Duration::from_millis(200));
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let grant = match next(&mut c) {
        ServerMsg::Admitted { grant, .. } => grant,
        m => panic!("expected Admitted, got {m:?}"),
    };
    // An unrelated build leads the unit and queues: the only token is the admitted work's.
    let mut leader = h.connect(inproc::unit(&h, &h.target("ta")));
    until("the leader queued", || h.state.admission.waiting() == 1);
    let mut req = inproc::unit(&h, &h.target("tb"));
    req.env
        .push((mmrc::daemon::handle::GRANT_ENV.into(), grant.to_string()));
    let mut nested = h.connect(req);
    assert_eq!(nested.recv_decision(), ServerMsg::Follow);
    // Heartbeats keep coming while it waits: bound the whole wait, not each read.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "the borrowed follower still waits on the queued leader"
        );
        match nested.recv() {
            ServerMsg::Heartbeat | ServerMsg::Queued => continue,
            ServerMsg::RunLocal { cache: false, .. } => break,
            m => panic!("expected RunLocal{{cache: false}}, got {m:?}"),
        }
    }
    assert_eq!(h.stat("follower_reruns"), 1);
    drop(nested);
    let _ = work.kill();
    let _ = work.wait();
    drop(c);
    assert_eq!(leader.recv_decision(), leader.run_local(true));
}

/// Leaves `<program> <args>`, its own arguments after `<pidfile>`, an orphan with its pid in
/// `<pidfile>`: this has exited before `<program>` runs. On Unix the child waits 0.5 s to become
/// it; on Windows it is started suspended.
#[cfg(any(target_os = "macos", windows))]
const ORPHANING: &str = r#"
use std::process::{Command, Stdio};
fn main() {
    let mut args = std::env::args_os().skip(1);
    let pidfile = args.next().unwrap();
    #[cfg(unix)]
    let mut c = {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", "sleep 0.5; exec \"$@\"", "sh"]);
        c
    };
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        const CREATE_SUSPENDED: u32 = 4;
        let mut c = Command::new(args.next().unwrap());
        c.creation_flags(CREATE_SUSPENDED);
        c
    };
    let child = c
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::fs::write(pidfile, child.id().to_string()).unwrap();
}
"#;

/// Soak a002-0016 (never worse than cargo): a build script (or compile) that cargo started just
/// before it was killed reaches mmrc only once it was reparented to init. Admitted then, it
/// would run after the build it belonged to was gone, alongside the rerun of that build: a
/// build script removing and rewriting its static library in `OUT_DIR` while the rerun's
/// compile of its crate bundled it (the rlib lacked the C objects; the link failed). Plain
/// cargo runs such an orphan at once, before any rerun. Neither runs: no marker, no rlib, and
/// nothing admitted. (Not on Linux: an orphan may go to a subreaper instead of init.) Windows
/// reparents nothing: there the orphan's parent has gone.
#[cfg(any(target_os = "macos", windows))]
#[test]
fn work_started_after_its_cargo_died_never_runs() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let d = start_daemon(&dir);
    let root = w.root.clone();
    let marker = root.join("ran");
    let real = program(
        &root.join("build-script-real"),
        r#"fn main() {
    let me = std::env::current_exe().unwrap();
    std::fs::write(me.with_file_name("ran"), "").unwrap();
}"#,
    );
    let src = root.join("orphan.rs");
    std::fs::write(&src, "pub fn orphan() -> u32 { 1 }\n").unwrap();
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let rustc = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let rustc = PathBuf::from(String::from_utf8(rustc.stdout).unwrap().trim())
        .join("bin")
        .join(exe_name("rustc"));
    let orphan = program(&root.join("orphaning"), ORPHANING);
    let runs: [(&str, Vec<&std::ffi::OsStr>); 2] = [
        (
            "build script",
            vec!["build-script".as_ref(), real.as_os_str()],
        ),
        (
            "compile",
            vec![
                rustc.as_os_str(),
                "--crate-name".as_ref(),
                "orphan".as_ref(),
                "--crate-type".as_ref(),
                "lib".as_ref(),
                "--emit=dep-info,metadata,link".as_ref(),
                src.as_os_str(),
                "--out-dir".as_ref(),
                out.as_os_str(),
            ],
        ),
    ];
    for (what, args) in runs {
        let pidfile = root.join(format!("{}.pid", what.replace(' ', "-")));
        let mut c = Command::new(&orphan);
        scrub(&mut c);
        test_home(&mut c, &dir);
        c.env("MMRC_DIR", &dir)
            .env("MMRC_AUTOSTART", "0")
            .env("CARGO_PKG_NAME", "orphan")
            .current_dir(&root)
            .arg(&pidfile)
            .arg(BIN)
            .args(args);
        assert!(c.status().unwrap().success());
        let pid = {
            let deadline = Instant::now() + inproc::PATIENCE;
            loop {
                if let Some(p) = std::fs::read_to_string(&pidfile)
                    .ok()
                    .and_then(|s| s.trim().parse::<mmrc::sys::Pid>().ok())
                {
                    break p;
                }
                assert!(Instant::now() < deadline, "the {what} never started");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        if cfg!(windows) {
            assert!(common::procs::paused(pid), "the {what} ran on");
            common::procs::resume(pid);
        }
        until(&format!("the orphaned {what} ended"), || {
            !mmrc::sys::alive(pid)
        });
    }
    assert!(!marker.exists(), "the orphaned build script ran");
    assert!(
        !out.join("liborphan.rlib").exists(),
        "the orphaned compile ran"
    );
    let s = d.stats();
    assert_eq!(n(&s, "admitted_build_scripts"), 0, "{s}");
    assert_eq!(n(&s, "requests"), 0, "{s}");
}

/// Work that waits for a daemon that is there but says nothing (stopped, stalled) ends soon after
/// its cargo was killed: its waits add up to minutes, and an agent that kills its build and starts
/// it again would leave a set of them each time.
#[cfg(unix)]
#[test]
fn work_waiting_on_a_silent_daemon_ends_with_its_cargo() {
    let w = World::new();
    let dir = w.rf_dir("rf");
    let root = w.root.clone();
    std::fs::create_dir_all(&dir).unwrap();
    // Connections are taken (by the backlog) and never answered.
    let _silent = std::os::unix::net::UnixListener::bind(dir.join("daemon.sock")).unwrap();
    let marker = root.join("ran");
    let real = program(
        &root.join("build-script-real"),
        r#"fn main() {
    let me = std::env::current_exe().unwrap();
    std::fs::write(me.with_file_name("ran"), "").unwrap();
}"#,
    );
    let src = root.join("waiting.rs");
    std::fs::write(&src, "pub fn waiting() -> u32 { 1 }\n").unwrap();
    let out = root.join("target");
    std::fs::create_dir_all(&out).unwrap();
    let rustc = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let rustc = PathBuf::from(String::from_utf8(rustc.stdout).unwrap().trim()).join("bin/rustc");
    let runs: [(&str, Vec<&std::ffi::OsStr>); 2] = [
        (
            "build script",
            vec!["build-script".as_ref(), real.as_os_str()],
        ),
        (
            "compile",
            vec![
                rustc.as_os_str(),
                "--crate-name".as_ref(),
                "waiting".as_ref(),
                "--crate-type".as_ref(),
                "lib".as_ref(),
                "--emit=dep-info,metadata,link".as_ref(),
                src.as_os_str(),
                "--out-dir".as_ref(),
                out.as_os_str(),
            ],
        ),
    ];
    for (what, args) in runs {
        let pidfile = root.join(format!("{}.pid", what.replace(' ', "-")));
        // The cargo: a shell that waits for the work it started.
        let mut c = Command::new("/bin/sh");
        scrub(&mut c);
        test_home(&mut c, &dir);
        let mut cargo = c
            .env("MMRC_DIR", &dir)
            .env("MMRC_AUTOSTART", "0")
            .env("CARGO_PKG_NAME", "waiting")
            .current_dir(&root)
            .args(["-c", "f=$1; shift; \"$@\" & echo $! > \"$f\"; wait", "sh"])
            .arg(&pidfile)
            .arg(BIN)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = || {
            std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|s| s.trim().parse::<mmrc::sys::Pid>().ok())
        };
        until(&format!("the {what} started"), || started().is_some());
        let pid = started().unwrap();
        // It waits: longer than the watch takes to look, with its cargo there.
        std::thread::sleep(Duration::from_millis(2500));
        assert!(mmrc::sys::alive(pid), "the {what} did not wait");
        cargo.kill().unwrap();
        cargo.wait().unwrap();
        let killed = Instant::now();
        until(&format!("the waiting {what} ended"), || {
            !mmrc::sys::alive(pid)
        });
        assert!(
            killed.elapsed() < Duration::from_secs(20),
            "the {what} outlived its cargo by {:?}",
            killed.elapsed()
        );
    }
    assert!(!marker.exists(), "the build script ran");
    assert!(!out.join("libwaiting.rlib").exists(), "the compile ran");
}

/// A borrowed follower whose wait gave up because its leader was queued, and
/// whose leader is admitted right after, still reruns: it is never left without a reply (its
/// wrapper would then say the daemon restarted). Cores 2, both held by admitted work: the
/// leader queues; the hook frees one token as the follower gives up, and waits for the leader
/// to be told to compile (its queue wait over) before the follower looks at why.
#[test]
fn borrowed_follower_reruns_when_its_leader_is_admitted_as_it_gives_up() {
    use mmrc::daemon::hooks::HookPoint;
    use std::sync::{Arc, Mutex};
    let h = Harness::start(cfg(2), |o| o.heartbeat = Duration::from_millis(200));
    let mut work = sleeper(60);
    let mut c = admit(&h, AdmitKind::Test, work.id());
    let grant = match next(&mut c) {
        ServerMsg::Admitted { grant, .. } => grant,
        m => panic!("expected Admitted, got {m:?}"),
    };
    let other = sleeper(60);
    let mut oc = admit(&h, AdmitKind::Test, other.id());
    assert!(matches!(next(&mut oc), ServerMsg::Admitted { .. }));
    let leader = h.connect(inproc::unit(&h, &h.target("ta")));
    until("the leader queued", || h.state.admission.waiting() == 1);
    let to_free = Mutex::new(Some((other, oc, leader)));
    // The leader, kept connected (told to compile) until the end.
    let admitted = Arc::new(Mutex::new(None));
    let kept = admitted.clone();
    h.state.opts.hooks.on(
        HookPoint::FollowerGaveUp,
        Arc::new(move || {
            let Some((mut other, oc, mut leader)) = to_free.lock().unwrap().take() else {
                return;
            };
            let _ = other.kill();
            let _ = other.wait();
            drop(oc);
            assert_eq!(leader.recv_decision(), leader.run_local(true));
            *kept.lock().unwrap() = Some(leader);
        }),
    );
    let mut req = inproc::unit(&h, &h.target("tb"));
    req.env
        .push((mmrc::daemon::handle::GRANT_ENV.into(), grant.to_string()));
    let mut nested = h.connect(req);
    assert_eq!(nested.recv_decision(), ServerMsg::Follow);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "the borrowed follower got no reply"
        );
        match read_frame::<_, ServerMsg>(&mut nested.s) {
            Ok(ServerMsg::Heartbeat | ServerMsg::Queued | ServerMsg::Notice(_)) => continue,
            Ok(ServerMsg::RunLocal { cache: false, .. }) => break,
            Ok(m) => panic!("expected RunLocal{{cache: false}}, got {m:?}"),
            Err(e) => panic!("the borrowed follower's request ended with no reply: {e}"),
        }
    }
    assert_eq!(h.stat("follower_reruns"), 1);
    assert!(admitted.lock().unwrap().is_some(), "the hook ran");
    drop(nested);
    drop(admitted.lock().unwrap().take());
    let _ = work.kill();
    let _ = work.wait();
    drop(c);
}
