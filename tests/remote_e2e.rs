//! Remote leaders end to end: real cargo through a client daemon (a process with
//! `cores = 1`, in one farm with a loopback peer named `peer`, reached over the farm's TLS),
//! against peer daemons in this process or as processes of their own. Nothing here touches a
//! real host.
//!
//! Many tests hold the client's one slot with a parked wrapper (an uncached compile that stops
//! after `RunLocal`): a unit that may go remote then finds no local token and goes to the peer,
//! with no timing involved.

use crate::common;

#[cfg(unix)]
use common::fakes::Fakes;
use common::harness::{
    self, APP_OUTPUT_V1, APP_UNITS, BIN, Daemon, cargo, n, ok, plain_cargo, rf, run_bin,
    scrubbed_env, set_env, spawn, start_daemon_with, status_json, text,
};
#[cfg(unix)]
use common::loopback::write_script;
use common::loopback::{CLIENT_HOST, PEER_HOST, PeerWorld, link_from};
use mmrc::config::Config;
use mmrc::daemon::hooks::{HookPoint, park_once};
use mmrc::daemon::memory::{MemSample, Pressure};
use mmrc::daemon::slots::Kind;
use mmrc::daemon::state::State;
use mmrc::remote::proto::{Load, PeerReply, Purpose};
use mmrc::spawn::{Io, LongChild, Spec, spawn_long_lived};
use serde_json::Value;
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;

/// Upper bound on anything whose timing a test does not assert.
const PATIENCE: Duration = Duration::from_secs(120);

/// Wait until `f` holds (within [`PATIENCE`]).
fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !f() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `mkfifo path`. On Windows nothing: a parked process waits for `path` to exist ([`release`]).
fn mkfifo(path: &Path) {
    #[cfg(unix)]
    {
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(
            unsafe { libc::mkfifo(c.as_ptr(), 0o600) },
            0,
            "mkfifo {path:?}"
        );
    }
    #[cfg(windows)]
    let _ = path;
}

/// Let whoever waits on `go` go on: it opened the FIFO for reading, or on Windows it waits for
/// the file.
fn release(go: &Path) {
    #[cfg(unix)]
    drop(
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(go)
            .unwrap(),
    );
    #[cfg(windows)]
    std::fs::write(go, b"").unwrap();
}

/// `path` with `suffix` appended to its last component.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// The real rustc on `PATH`, as its sysroot's `bin/rustc` (not a rustup proxy).
fn real_rustc() -> PathBuf {
    let rustc = format!("bin/rustc{}", std::env::consts::EXE_SUFFIX);
    mmrc::sys::fs::simplified(&std::fs::canonicalize(real_sysroot().join(rustc)).unwrap())
}

fn real_sysroot() -> &'static Path {
    static SYSROOT: OnceLock<PathBuf> = OnceLock::new();
    SYSROOT.get_or_init(|| {
        let o = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        assert!(o.status.success());
        PathBuf::from(String::from_utf8(o.stdout).unwrap().trim())
    })
}

/// The real rustc's `release:` and `host:` (`rustc -vV`).
fn release_and_host() -> (String, String) {
    let o = Command::new(real_rustc()).arg("-vV").output().unwrap();
    let vv = String::from_utf8(o.stdout).unwrap();
    let field = |name: &str| {
        vv.lines()
            .find_map(|l| l.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {vv}"))
            .trim()
            .to_string()
    };
    (field("release:"), field("host:"))
}

/// `cp -R src dst`, cloning files where the file system can.
fn copy_dir(src: &Path, dst: &Path) {
    common::harness::clone_dir(src, dst);
}

/// A copy of the real sysroot's `bin` and `lib`, made once in the target dir's temp dir, so
/// each test's clone of it is cheap where the file system clones.
fn shared_sysroot() -> &'static Path {
    static COPY: OnceLock<PathBuf> = OnceLock::new();
    COPY.get_or_init(|| {
        let (release, _) = release_and_host();
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let from = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            real_sysroot().hash(&mut h);
            h.finish()
        };
        let dir = base.join(format!("mmrc-e2e-sysroot-{release}-{from:016x}"));
        // Whole only with its last file: a cache of the target dir may bring back part of one.
        let whole = dir.join("whole");
        if !whole.is_file() || !dir.join("bin/rustc").is_file() {
            let _ = std::fs::remove_dir_all(&dir);
            let tmp = base.join(format!("mmrc-e2e-sysroot-tmp-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            for sub in ["bin", "lib"] {
                copy_dir(&real_sysroot().join(sub), &tmp.join(sub));
            }
            std::fs::write(tmp.join("whole"), "").unwrap();
            if std::fs::rename(&tmp, &dir).is_err() {
                let _ = std::fs::remove_dir_all(&tmp);
            }
        }
        dir
    })
}

/// A copy of the real sysroot at `dst` (whose parent is made), from the shared one: a clone,
/// or on Linux hard links where they share a file system (tests only add files to it).
fn clone_sysroot(dst: &Path) {
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    common::harness::link_dir(shared_sysroot(), dst);
}

/// The client daemon: a process in the world's client dir (also its `HOME`), its config
/// `cores = 1`, in one farm with the peer in `p` and knowing where it listens.
struct Client {
    d: Daemon,
    dir: PathBuf,
}

impl Drop for Client {
    /// Stopped, so it ends its links.
    fn drop(&mut self) {
        let _ = harness::run(&mut rf(&self.dir, &["stop"]), "mmrc stop");
        if let Some(mut c) = self.d.child.take() {
            let deadline = Instant::now() + PATIENCE;
            while c.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Client {
    fn start(w: &PeerWorld, p: &Path, env: &[(&str, &OsStr)]) -> Client {
        Client::start_at(w, PeerWorld::address(&p.join("state")), p, env)
    }

    /// [`Client::start`], knowing the peer at `at` only.
    fn start_at(w: &PeerWorld, at: SocketAddr, p: &Path, env: &[(&str, &OsStr)]) -> Client {
        Client::start_with(w, at, p, env, "")
    }

    /// [`Client::start_at`], with `extra` lines in its config.
    fn start_with(
        w: &PeerWorld,
        at: SocketAddr,
        p: &Path,
        env: &[(&str, &OsStr)],
        extra: &str,
    ) -> Client {
        let dir = w.client_dir();
        harness::write_config_in(
            &dir,
            &format!("cores = 1\nmin_free_bytes = 0\nfarm_port = 0\n{extra}"),
        );
        PeerWorld::introduce(&dir, &PeerWorld::key_of(&p.join("state")), at);
        // Placement by slots alone: The planner (unit-tested) would keep a small unit
        // here once a loaded machine measured the peer's overhead above its compile time.
        let mut all: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_HOST", OsStr::new(CLIENT_HOST)),
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("1")),
        ];
        all.extend_from_slice(env);
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &all);
        let c = Client { d, dir };
        wait_until("the client is connected to its peer", || {
            c.peer()
                .is_some_and(|p| p["state"] == "connected" && !p["load_age_ms"].is_null())
        });
        c
    }

    fn stats(&self) -> Value {
        self.d.stats()
    }

    fn stat(&self, name: &str) -> u64 {
        n(&self.stats(), name)
    }

    /// `peers[0]` of `mmrc status --json`.
    fn peer(&self) -> Option<Value> {
        status_json(&self.dir).map(|s| s["peers"][0].clone())
    }

    fn peer_field(&self, name: &str) -> String {
        let p = self.peer().expect("status");
        p[name].as_str().unwrap_or_default().to_string()
    }

    /// `cargo <args>` in `ws` with target dir `target`, through this daemon.
    fn cargo(&self, ws: &Path, target: &Path, args: &[&str]) -> Command {
        cargo(ws, target, &self.dir, args)
    }

    /// Build the one-crate workspace `name` (made under `root`) here (`-j1`: its one unit
    /// takes the free local slot), which asks the peer about the toolchain; then wait until it
    /// answers `ready`. A session that moves to a better way loses the question: another
    /// build asks again.
    fn warm(&self, root: &Path, name: &str) {
        let ws = solo(root, name);
        let build = || {
            ok(
                &mut self.cargo(&ws, &root.join("t").join(name), &["build", "-j1"]),
                "warm-up build",
            )
        };
        build();
        let mut again = 0;
        self.wait_for("the peer has the toolchain", || {
            let known = self.peer_field("toolchain");
            if known == "not checked yet" {
                again += 1;
                let src = format!("pub fn {name}() -> u32 {{ {again} }}\n");
                std::fs::write(ws.join("src/lib.rs"), src).unwrap();
                build();
            }
            known == "ready"
        });
    }

    /// Build the fixture's `app` here (`-j1`: each unit takes the free local slot), which asks
    /// the peer about the toolchain; then wait until it answers `ready`.
    fn warm_fixture(&self, ws: &Path, target: &Path) {
        ok(
            &mut self.cargo(ws, target, &["build", "-p", "app", "-j1"]),
            "warm-up build",
        );
        self.wait_for("the peer has the toolchain", || {
            self.peer_field("toolchain") == "ready"
        });
    }

    /// [`wait_until`], the panic showing this daemon's stats and log.
    fn wait_for(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !f() {
            assert!(
                Instant::now() < deadline,
                "never: {what}\n{}\nSTATUS {:?}\n{}",
                self.stats(),
                status_json(&self.dir),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until gen and core_lib, compiling after a change to gen with the local slot
    /// held, were tried on the peer (compiled there, or failed there).
    fn wait_gen_and_core_lib_tried(&self, before: &serde_json::Value) {
        self.wait_for("gen and core_lib were tried on the peer", || {
            let s = self.stats();
            harness::delta(&s, before, "remote_compiles")
                + harness::delta(&s, before, "remote_fallbacks")
                >= 2
        });
    }

    /// Wait until `n` units compiled on the peer (the panic shows the stats and the log).
    fn wait_remote(&self, n: u64) {
        let deadline = Instant::now() + PATIENCE;
        while self.stat("remote_compiles") < n {
            assert!(
                Instant::now() < deadline,
                "never {n} remote compiles: {}\n{}",
                self.stats(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The daemon's stderr and its log files.
    fn log(&self) -> String {
        let mut all = self.d.log();
        if let Ok(rd) = std::fs::read_dir(self.dir.join("logs")) {
            for e in rd.flatten() {
                all.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
        all
    }
}

/// Append a function to the source file `f` (a change that keeps its output's behavior).
fn touch(f: &Path) {
    let mut src = std::fs::read_to_string(f).unwrap();
    src.push_str("\npub fn touched() -> u32 { 2 }\n");
    std::fs::write(f, src).unwrap();
}

/// Write at `shim` a `RUSTC_WRAPPER` that runs mmrc and appends what it prints on stderr to
/// `log` (still printing it). POSIX `sh` through a FIFO, not bash's `2> >(tee ...)`: a Linux
/// system may have no bash, or none at `/bin/bash`.
#[cfg(unix)]
fn tee_wrapper(shim: &Path, log: &Path) {
    write_script(
        shim,
        &format!(
            "#!/bin/sh\nf=\"{log}.$$.fifo\"\nmkfifo \"$f\" || exit 1\n\
             tee -a \"{log}\" < \"$f\" >&2 &\n\
             \"{BIN}\" \"$@\" 2> \"$f\"\ncode=$?\nwait\nrm -f \"$f\"\nexit $code\n",
            log = log.display()
        ),
    );
}

/// A one-crate workspace `<root>/<name>` (a library, one unit).
fn solo(root: &Path, name: &str) -> PathBuf {
    let ws = root.join(name);
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = \
             false\n\n[lib]\ndoctest = false\n\n[workspace]\n\n[profile.dev]\nincremental = \
             false\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        format!("pub fn {name}() -> u32 {{ 7 }}\n"),
    )
    .unwrap();
    ws
}

/// An uncached compile through the client daemon (incremental) that parks right after its
/// `RunLocal`, holding the client's one slot until [`Parked::release`] (or drop).
struct Parked {
    child: Option<LongChild>,
    go: PathBuf,
    log: PathBuf,
    /// Made when it parks.
    marker: PathBuf,
}

impl Parked {
    /// Started and parked: it holds the client's slot.
    fn start(c: &Client, root: &Path) -> Parked {
        let mut p = Parked::spawn(c, root);
        p.wait_parked();
        p
    }

    /// Started; it parks once it gets the client's slot ([`Parked::wait_parked`]).
    fn spawn(c: &Client, root: &Path) -> Parked {
        let d = root.join("parked");
        std::fs::create_dir_all(d.join("out")).unwrap();
        let src = d.join("parked.rs");
        std::fs::write(&src, "pub fn parked() -> u32 { 1 }\n").unwrap();
        let marker = d.join("park");
        let go = with_suffix(&marker, ".go");
        mkfifo(&go);
        let mut env = scrubbed_env();
        set_env(&mut env, "MMRC_DIR", &c.dir);
        set_env(&mut env, "HOME", &c.dir);
        set_env(&mut env, "MMRC_AUTOSTART", "0");
        set_env(&mut env, "MMRC_TEST_WRAPPER_PARK", &marker);
        let inc = format!("incremental={}", d.join("inc").display());
        let args: Vec<String> = [
            real_rustc().to_str().unwrap(),
            "--crate-name",
            "parked",
            "--edition=2021",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            &inc,
            src.to_str().unwrap(),
            "--out-dir",
            d.join("out").to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let spec = Spec {
            program: PathBuf::from(BIN),
            args: args.into_iter().map(Into::into).collect(),
            env,
            cwd: Some(d.clone()),
        };
        let log = d.join("parked.log");
        let f = std::fs::File::create(&log).unwrap();
        let out = f.try_clone().unwrap();
        let child = spawn_long_lived(
            &spec,
            [Io::Null, Io::Fd(out.into()), Io::Fd(f.into())],
            &[],
            false,
        )
        .unwrap();
        Parked {
            child: Some(child),
            go,
            log,
            marker,
        }
    }

    /// Wait until it holds the client's slot.
    fn wait_parked(&mut self) {
        let marker = self.marker.clone();
        wait_until("the parked wrapper holds the client's slot", || {
            marker.exists() || self.child.as_mut().unwrap().try_wait().unwrap().is_some()
        });
        assert!(
            marker.exists(),
            "the parked wrapper exited: {}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }

    /// Whether it is still parked (its compile not run).
    fn parked(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| c.try_wait().unwrap().is_none())
    }

    /// Let it go on, and wait for it to succeed.
    fn release(mut self) {
        release(&self.go);
        let st = self.child.take().unwrap().wait().unwrap();
        assert!(
            st.success(),
            "parked wrapper: {st}: {}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            release(&self.go);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// A peer's config: `cores = 4`, `serve_slots` = `serve`.
fn peer_config(serve: u32) -> Config {
    Config {
        cores: Some(4),
        serve_slots: Some(serve),
        min_free_bytes: Some(0),
        ..Config::default()
    }
}

fn peer_toml(serve: u32) -> String {
    format!("cores = 4\nserve_slots = {serve}\nmin_free_bytes = 0\n")
}

/// The peer in this process (`cores = 4`, `serve_slots` = `serve`), its options as
/// `tweak` leaves them.
fn peer_in_process(
    w: &PeerWorld,
    serve: u32,
    tweak: impl FnOnce(&mut mmrc::daemon::server::Options),
) -> (PathBuf, Arc<State>) {
    let p = w.peer(PEER_HOST, &peer_toml(serve));
    let state = w.start_in_process(&p, peer_config(serve), tweak);
    (p, state)
}

/// A peer daemon process (`cores = 4`, `serve_slots = 4`), killed when dropped (a stopped one
/// too).
struct PeerProcess {
    child: Option<LongChild>,
    p: PathBuf,
}

impl PeerProcess {
    fn start(w: &PeerWorld, env: &[(&str, &str)]) -> PeerProcess {
        let p = w.peer(PEER_HOST, &peer_toml(4));
        let child = w.start_daemon(&p, env);
        PeerProcess {
            child: Some(child),
            p,
        }
    }

    #[cfg(unix)]
    fn signal(&self, sig: libc::c_int) {
        let pid = self.child.as_ref().unwrap().pid;
        // SAFETY: our child, not reaped yet.
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            // SIGKILL ends a stopped daemon too; SIGCONT for good measure.
            #[cfg(unix)]
            unsafe {
                libc::kill(c.pid, libc::SIGKILL);
                libc::kill(c.pid, libc::SIGCONT);
            }
            #[cfg(windows)]
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    fn stats(&self) -> Value {
        let o = ok(&mut rf(&self.p.join("state"), &["stats"]), "peer stats");
        serde_json::from_slice(&o.stdout).unwrap()
    }
}

impl Drop for PeerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Lines of cargo's `--message-format=json` output that report an artifact.
#[cfg(unix)]
fn artifact_lines(stdout: &[u8]) -> Vec<String> {
    text(stdout)
        .lines()
        .filter(|l| l.contains("\"reason\":\"compiler-artifact\""))
        .map(str::to_string)
        .collect()
}

/// Peer `p`'s first `Load` over a control session of our own (as the client, whose daemon
/// is not running).
fn first_load(w: &PeerWorld, p: &Path) -> Load {
    let f = link_from(&w.client_dir(), CLIENT_HOST, &p.join("state"));
    let (mut s, _) = f
        .connect(Purpose::Control, f.node(), PATIENCE)
        .unwrap_or_else(|e| panic!("control session: {e}"));
    loop {
        match s.recv(PATIENCE) {
            Ok(PeerReply::Load(l)) => return l,
            Ok(PeerReply::Heartbeat) => {}
            other => panic!("no Load: {other:?}"),
        }
    }
}

// ---- tests ----

/// With the client's one slot busy, units go to the peer: the output equals plain cargo's,
/// every unit is counted once (here or there), and the peer served what the client sent.
/// (A rebuild after a change to gen: a fresh build would run gen's build script, which
/// needs the local token the parked compile holds.)
#[test]
fn saturated_local_slots_send_units_to_peer() {
    let w = PeerWorld::new();
    let (_p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &_p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    // gen, then core_lib, go to the peer (the one slot is held); app may follow either way.
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_gen_and_core_lib_tried(&before);
    parked.release();
    harness::check(build.wait(), "build");
    ok(
        &mut plain_cargo(&ws, &hw.target("plain"), &["build", "-p", "app"]),
        "plain build",
    );
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&hw.target("plain"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    let remote = harness::delta(&after, &before, "remote_compiles");
    assert!(remote >= 1, "nothing went remote: {after}\n{}", c.log());
    // Where a remote job's time went is in the log at its default level.
    let log = c.log();
    assert!(
        log.lines()
            .any(|l| l.contains("INFO") && l.contains(" client (") && l.contains(" prepare ")),
        "no job timing at info:\n{log}"
    );
    // The peer ran what the client sent. Without a manifest of its own, core_lib (which
    // `include_str!`s a file outside its package) gets its class's as a hint;
    // a failure there falls back here (`exit`). Every other failure would be a bug.
    let exits = harness::delta(
        &after["fallback_reasons"],
        &before["fallback_reasons"],
        "exit",
    );
    // Exactly core_lib's failures on the peer, which counts its failed jobs
    // per crate (test hooks).
    let core_lib_failed_there = peer.opts.hooks.counted("job_failed:core_lib");
    assert!(core_lib_failed_there <= 1, "{after}");
    assert_eq!(exits, core_lib_failed_there, "{after}\n{}", c.log());
    assert_eq!(
        harness::delta(&after, &before, "remote_fallbacks"),
        exits,
        "{after}\n{}",
        c.log()
    );
    assert_eq!(
        peer.stats.served_jobs.load(Ordering::Relaxed),
        remote + exits,
        "{after}\n{}",
        c.log()
    );
    // The units the change to gen rebuilds (all but macros, ext and gen's build script: gen,
    // core_lib and app), here or there, and the parked compile (here, passed through).
    let rebuilt = harness::APP_UNITS - 3;
    assert_eq!(
        harness::compiled_delta(&after, &before) + remote,
        rebuilt + 1,
        "{after}"
    );
}

/// Units go to the peer from a client whose slot is taken while `mmrc status` is asked over
/// and over from several threads: every status answers, promptly, and the build finishes.
#[test]
fn status_answers_while_units_go_to_the_peer() {
    let w = PeerWorld::new();
    let (_p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &_p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let parked = Parked::start(&c, &hw.root);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let askers: Vec<_> = (0..4)
        .map(|_| {
            let (dir, stop, tx) = (c.dir.clone(), stop.clone(), tx.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    let answered = status_json(&dir).is_some();
                    let _ = tx.send((answered, t.elapsed()));
                }
            })
        })
        .collect();
    drop(tx);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_gen_and_core_lib_tried(&before);
    parked.release();
    harness::check(build.wait(), "build");
    stop.store(true, Ordering::Relaxed);
    let mut asked = 0;
    for (answered, took) in rx.iter() {
        asked += 1;
        assert!(answered, "a status went unanswered:\n{}", c.log());
        assert!(
            took < Duration::from_secs(10),
            "a status took {took:?}:\n{}",
            c.log()
        );
    }
    for a in askers {
        a.join().unwrap();
    }
    assert!(asked > 4, "{asked} status answers");
    let after = c.stats();
    assert!(
        harness::delta(&after, &before, "remote_compiles") >= 1,
        "nothing went remote: {after}"
    );
    let stalled = after["fallback_reasons"]["handler_stalled"].as_u64();
    assert_eq!(stalled.unwrap_or(0), 0, "{after}");
}

/// What the peer compiled is stored here as well: a second target dir hits every unit.
#[test]
fn remote_results_hit_in_second_target_dir() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    // Built here first, then gen changed: gen and core_lib compile on the peer (the one slot
    // is held), and app after them here or there. (A fresh build with a free slot may keep
    // everything here; with the slot held, gen's build script, which needs a
    // local token, could not run.)
    c.warm_fixture(&ws, &hw.target("w"));
    touch(&ws.join("gen/src/lib.rs"));
    let warm = c.stats();
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("w"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_gen_and_core_lib_tried(&warm);
    parked.release();
    harness::check(build.wait(), "build");
    let rebuilt = c.stats();
    assert!(
        harness::delta(&rebuilt, &warm, "remote_compiles") >= 1,
        "{rebuilt}"
    );
    // A unit compiled against a remote rmeta is stored too (restoring the outputs left the
    // streamed rmeta alone).
    assert_eq!(n(&rebuilt, "racy_skips"), 0, "{rebuilt}");
    // Target dir a, fresh: everything from the store, gen and core_lib as the peer built
    // them; nothing compiles, here or there.
    ok(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build a",
    );
    let after = c.stats();
    assert_eq!(harness::compiled_delta(&after, &rebuilt), 0, "{after}");
    assert_eq!(
        harness::delta(&after, &rebuilt, "remote_compiles"),
        0,
        "{after}"
    );
    assert!(harness::delta(&after, &rebuilt, "hits") >= 2, "{after}");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
}

/// The peer dies with a job of ours done but not handed over: the unit compiles here, and the
/// build succeeds.
#[test]
fn peer_killed_mid_job_falls_back_locally() {
    let w = PeerWorld::new();
    let marker = w.root.path().join("job-output");
    let mut peer = PeerProcess::start(
        &w,
        &[("MMRC_TEST_JOB_OUTPUT_MARKER", marker.to_str().unwrap())],
    );
    let c = Client::start(&w, &peer.p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let ws = hw.checkout("ws");
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    wait_until("a job reached the peer's output", || marker.exists());
    peer.kill();
    parked.release();
    let o = harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let s = c.stats();
    assert!(n(&s, "remote_fallbacks") >= 1, "{s}");
    // The build is told, once, that the peer could not take it.
    let said: Vec<String> = text(&o.stderr)
        .lines()
        .filter(|l| l.starts_with("mmrc: ") && l.contains(" unavailable ("))
        .map(str::to_string)
        .collect();
    assert_eq!(said.len(), 1, "{}", text(&o.stderr));
    assert!(
        said[0].contains(&format!(": {PEER_HOST} unavailable (")),
        "{said:?}"
    );
    assert!(
        said[0].ends_with(
            "building here after 0 s. Nothing to do. mmrc keeps retrying the peer and builds \
             here meanwhile"
        ) || said[0].contains(" s. Nothing to do. mmrc keeps retrying the peer"),
        "{said:?}"
    );
}

/// The loopback interface's name, which the direct-interface hook marks direct.
fn loopback() -> String {
    (mmrc::net::netif::addresses().into_iter())
        .find(|a| a.loopback && a.addr.is_ipv4())
        .expect("a loopback interface")
        .name
}

/// The port of the direct listener on interface `name` of the daemon with state dir `dir`.
fn direct_port(dir: &Path, name: &str) -> u16 {
    let mut port = 0;
    wait_until(&format!("a direct listener on {name}"), || {
        let t = std::fs::read_to_string(dir.join(mmrc::daemon::listen::DIRECT_PORTS_FILE))
            .unwrap_or_default();
        port = (t.lines())
            .find_map(|l| {
                let (n, p) = l.rsplit_once(' ')?;
                (n == name).then(|| p.trim().parse().ok()).flatten()
            })
            .unwrap_or(0);
        port != 0
    });
    port
}

/// Both machines on a cable (the hook marks loopback direct, as each one's file says): jobs
/// go over it. Pulled while a job is held at the peer, the job is taken up again over the
/// peer's next address, still held there, so it is given up by its deadline (6 s with a 3 s
/// silence) and compiles here; the build succeeds, and the next job goes to the peer's next
/// address.
#[test]
fn pulling_the_direct_link_mid_job_falls_back() {
    let w = PeerWorld::new();
    let (theirs, mine) = (
        w.root.path().join("cable-peer"),
        w.root.path().join("cable-client"),
    );
    let lo = loopback();
    std::fs::write(&theirs, &lo).unwrap();
    std::fs::write(&mine, &lo).unwrap();
    let park = w.root.path().join("job-park");
    let go = with_suffix(&park, ".go");
    mkfifo(&go);
    let hook = format!("@{}", theirs.display());
    let peer = PeerProcess::start(
        &w,
        &[
            ("MMRC_TEST_DIRECT_IFS", hook.as_str()),
            ("MMRC_TEST_JOB_PARK", park.to_str().unwrap()),
        ],
    );
    let here = format!("@{}", mine.display());
    let c = Client::start(
        &w,
        &peer.p,
        &[
            ("MMRC_TEST_DIRECT_IFS", OsStr::new(&here)),
            ("MMRC_TEST_REMOTE_SILENCE_MS", OsStr::new("3000")),
        ],
    );
    let state = peer.p.join("state");
    let (cable, main) = (direct_port(&state, &lo), PeerWorld::address(&state).port());
    c.wait_for("the client reaches the peer over the cable", || {
        c.peer_field("connection").contains(&format!(":{cable}, "))
            && c.peer_field("link") == "direct"
    });
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let ws = hw.checkout("ws");
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    wait_until("a job reached the peer's output", || park.exists());
    std::fs::write(&theirs, "").unwrap();
    std::fs::write(&mine, "").unwrap();
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    assert!(n(&c.stats(), "remote_fallbacks") >= 1, "{}", c.stats());
    release(&go);
    // The next job: over the peer's next address.
    c.wait_for("the client reaches the peer at its main port", || {
        c.peer_field("connection").contains(&format!(":{main}, "))
            && c.peer_field("link") == "local"
    });
    let served = n(&peer.stats(), "served_jobs");
    touch(&ws.join("gen/src/lib.rs"));
    let hw2 = harness::World::new();
    let parked = Parked::start(&c, &hw2.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "second build",
    );
    c.wait_for("the peer served the next job", || {
        n(&peer.stats(), "served_jobs") > served
    });
    parked.release();
    harness::check(build.wait(), "second build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
}

/// A unit compiling on the peer tells its build so while it waits (first notice
/// after 50 ms here): the peer and the bytes received so far; the closing line says how it
/// ended.
#[test]
fn remote_compile_sends_notices() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[("MMRC_TEST_NOTICE_FIRST_MS", OsStr::new("50"))]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_gen_and_core_lib_tried(&before);
    parked.release();
    let o = harness::check(build.wait(), "build");
    let stderr = text(&o.stderr);
    let open: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            l.starts_with("mmrc: ") && l.contains(&format!(": compiling on {PEER_HOST} for "))
        })
        .collect();
    assert!(
        !open.is_empty(),
        "no Remote notice:\n{stderr}\n{}",
        c.stats()
    );
    assert!(
        open.iter().all(|l| l.contains(" received. Nothing to do")),
        "{open:#?}"
    );
    let compiled: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            l.starts_with("mmrc: ") && l.contains(&format!(": compiled on {PEER_HOST} in "))
        })
        .collect();
    let closed = !compiled.is_empty()
        || stderr.lines().any(|l| {
            l.starts_with("mmrc: ") && l.contains(&format!("{PEER_HOST} did not finish it"))
        });
    assert!(closed, "{stderr}");
    // A compile there ends with the bytes it took in all:
    // never the "0 B" of a notice sent while the job was parked.
    assert!(
        compiled.iter().all(|l| !l.ends_with(", 0 B received")),
        "{compiled:#?}"
    );
    assert!(n(&c.stats(), "notices") >= 1);
}

/// A peer that stops (`SIGSTOP`: no output, no heartbeats) mid-job is given
/// up after `remote_silence` (3 s here); the unit compiles here, and cargo sees each artifact
/// once although the peer's rmeta was streamed already.
// Unix only: a stopped (SIGSTOP) peer.
#[cfg(unix)]
#[test]
fn hung_peer_falls_back_after_silence() {
    let w = PeerWorld::new();
    let marker = w.root.path().join("job-output");
    let peer = PeerProcess::start(
        &w,
        &[("MMRC_TEST_JOB_OUTPUT_MARKER", marker.to_str().unwrap())],
    );
    let silence = OsStr::new("3000");
    let c = Client::start(&w, &peer.p, &[("MMRC_TEST_REMOTE_SILENCE_MS", silence)]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let ws = hw.checkout("ws");
    let build = spawn(
        &mut c.cargo(
            &ws,
            &hw.target("a"),
            &["build", "-p", "app", "-j4", "--message-format=json"],
        ),
        "build",
    );
    wait_until("a job reached the peer's output", || marker.exists());
    peer.signal(libc::SIGSTOP);
    parked.release();
    let o = harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let lines = artifact_lines(&o.stdout);
    let mut unique = lines.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), lines.len(), "an artifact twice: {lines:#?}");
    let s = c.stats();
    assert!(n(&s, "remote_fallbacks") >= 1, "{s}");
    assert!(
        s["fallback_reasons"]["silence"].as_u64().unwrap_or(0) >= 1,
        "{s}"
    );
    // The peer is back: what it compiles next is not given to cargo before all of it is here.
    peer.signal(libc::SIGCONT);
    c.warm(&hw.root, "again");
    std::fs::remove_file(&marker).unwrap();
    let gen_rmeta = || {
        let o = Command::new("find")
            .arg(hw.target("a"))
            .args(["-name", "libgen-*.rmeta"])
            .output()
            .unwrap();
        let path = String::from_utf8(o.stdout).unwrap();
        let path = path.lines().next()?;
        Some(std::fs::metadata(path).unwrap().modified().unwrap())
    };
    let before = gen_rmeta().expect("gen was built");
    std::fs::write(
        ws.join("gen/src/lib.rs"),
        std::fs::read_to_string(ws.join("gen/src/lib.rs")).unwrap() + "\npub fn more() {}\n",
    )
    .unwrap();
    let second = hw.root.join("second");
    std::fs::create_dir(&second).unwrap();
    let parked = Parked::start(&c, &second);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "second build",
    );
    wait_until("gen reached the peer's output", || marker.exists());
    assert_eq!(gen_rmeta(), Some(before), "given before the rest came");
    peer.signal(libc::SIGSTOP);
    parked.release();
    harness::check(build.wait(), "second build");
    peer.signal(libc::SIGCONT);
    drop(peer);
}

/// The entry stored by a local compile after a peer had streamed its rmeta
/// (and then hung) has each artifact line once, so a hit on it prints each once. (What the
/// wrapper prints is read through a `RUSTC_WRAPPER` shim teeing its stderr: cargo's own JSON
/// would hide a repeated line.)
// Unix only: a stopped (SIGSTOP) peer and a shell-script rustc.
#[cfg(unix)]
#[test]
fn hit_after_streamed_rmeta_fallback_prints_artifacts_once() {
    let w = PeerWorld::new();
    let marker = w.root.path().join("job-output");
    let armed = w.root.path().join("armed");
    let peer = PeerProcess::start(
        &w,
        &[
            ("MMRC_TEST_JOB_OUTPUT_MARKER", marker.to_str().unwrap()),
            ("MMRC_TEST_ARMED", armed.to_str().unwrap()),
        ],
    );
    let c = Client::start(
        &w,
        &peer.p,
        &[("MMRC_TEST_REMOTE_SILENCE_MS", OsStr::new("3000"))],
    );
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    std::fs::write(&armed, b"").unwrap();
    // gen, a library, is the one unit to compile (core_lib and app wait for it): it goes to
    // the peer, which streams its rmeta, then stops; gen compiles here and is stored.
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    wait_until("gen reached the peer's output", || marker.exists());
    peer.signal(libc::SIGSTOP);
    parked.release();
    harness::check(build.wait(), "build");
    let s = c.stats();
    assert!(s["fallback_reasons"]["silence"].as_u64() >= Some(1), "{s}");
    // A second target dir hits everything; the shim keeps what the wrapper printed.
    let log = hw.root.join("wrapper-stderr.log");
    let shim = hw.root.join("tee-wrapper.sh");
    tee_wrapper(&shim, &log);
    let before = c.stats();
    ok(
        c.cargo(&ws, &hw.target("b"), &["build", "-p", "app", "-j4"])
            .env("RUSTC_WRAPPER", &shim),
        "second build",
    );
    assert!(
        harness::delta(&c.stats(), &before, "hits") >= 1,
        "{}",
        c.stats()
    );
    let printed = std::fs::read_to_string(&log).unwrap_or_default();
    let lines: Vec<&str> = printed
        .lines()
        .filter(|l| l.contains("\"$message_type\":\"artifact\""))
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("libgen-") && l.contains(".rmeta")),
        "{printed}"
    );
    let mut unique = lines.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        lines.len(),
        "an artifact line twice: {lines:#?}"
    );
    peer.signal(libc::SIGCONT);
    drop(peer);
}

/// A remote leader gives its wrapper the lines rustc printed before the rmeta's
/// artifact line together with it, in rustc's order (a warning before that line, as a local
/// compile prints it); and when the peer then hangs and the unit compiles here, no line is
/// printed twice, by the leader's wrapper or by a follower's. (What the wrappers print is read
/// through a `RUSTC_WRAPPER` shim teeing their stderr: cargo's own output shows neither.)
// Unix only: a stopped (SIGSTOP) peer and a shell-script rustc.
#[cfg(unix)]
#[test]
fn remote_fallback_after_rmeta_prints_each_line_once_in_order() {
    let w = PeerWorld::new();
    let marker = w.root.path().join("job-output");
    let armed = w.root.path().join("armed");
    let peer = PeerProcess::start(
        &w,
        &[
            ("MMRC_TEST_JOB_OUTPUT_MARKER", marker.to_str().unwrap()),
            ("MMRC_TEST_ARMED", armed.to_str().unwrap()),
        ],
    );
    let pause = w.root.path().join("pause");
    mkfifo(&with_suffix(&pause, ".go"));
    let c = Client::start(
        &w,
        &peer.p,
        &[
            ("MMRC_TEST_REMOTE_SILENCE_MS", OsStr::new("3000")),
            ("MMRC_TEST_PAUSE_BEFORE_JOB", pause.as_os_str()),
            ("MMRC_TEST_ARMED", armed.as_os_str()),
        ],
    );
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    std::fs::write(&armed, b"").unwrap();
    // gen, now with a warning, is the one unit to compile: it goes to the peer, which streams
    // its rmeta, then stops; gen compiles here.
    let lib = ws.join("gen/src/lib.rs");
    let mut src = std::fs::read_to_string(&lib).unwrap();
    src.push_str("fn m11_unused_warning() {}\n");
    std::fs::write(&lib, src).unwrap();
    let tee = |name: &str| {
        let log = hw.root.join(format!("{name}-stderr.log"));
        let shim = hw.root.join(format!("{name}-tee.sh"));
        tee_wrapper(&shim, &log);
        (shim, log)
    };
    let build = |target: &str, shim: &Path| {
        let mut cmd = c.cargo(&ws, &hw.target(target), &["build", "-p", "app", "-j4"]);
        cmd.env("RUSTC_WRAPPER", shim);
        spawn(&mut cmd, target)
    };
    let ((shim_a, log_a), (shim_b, log_b)) = (tee("a"), tee("b"));
    let parked = Parked::start(&c, &hw.root);
    let a = build("a", &shim_a);
    // gen's leader is placed on the peer (and held there); a second build's gen follows it
    // (the local slot back for its build script's run).
    wait_until("the leader picked the peer", || pause.exists());
    parked.release();
    let b = build("b", &shim_b);
    wait_until("the second build follows", || c.stat("follows") >= 1);
    release(&with_suffix(&pause, ".go"));
    wait_until("gen reached the peer's output", || marker.exists());
    peer.signal(libc::SIGSTOP);
    harness::check(a.wait(), "a");
    harness::check(b.wait(), "b");
    let s = c.stats();
    assert!(s["fallback_reasons"]["silence"].as_u64() >= Some(1), "{s}");
    for (log, leader) in [(&log_a, true), (&log_b, false)] {
        let printed = std::fs::read_to_string(log).unwrap_or_default();
        let lines: Vec<&str> = printed.lines().collect();
        let warned: Vec<usize> = (0..lines.len())
            .filter(|&i| {
                lines[i].contains("m11_unused_warning")
                    && lines[i].contains("\"$message_type\":\"diagnostic\"")
            })
            .collect();
        assert_eq!(warned.len(), 1, "the warning not once: {printed}");
        let rmeta = lines
            .iter()
            .position(|l| l.contains("libgen-") && l.contains("\"emit\":\"metadata\""))
            .expect("gen's rmeta line");
        // A follower is given the rmeta line as it comes, the rest with the result.
        if leader {
            assert!(
                warned[0] < rmeta,
                "the warning after the rmeta line: {printed}"
            );
        }
    }
    peer.signal(libc::SIGCONT);
    drop(peer);
}

/// A peer that links with another `cc` runs no linking unit of ours, only
/// the others; status says linking stays local and names its `cc` (on every OS: the hook
/// takes this machine's own link identity and changes its `cc`).
#[test]
fn linking_units_stay_local_when_link_identity_differs() {
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[("MMRC_TEST_LINK_CC", "clang-0")]);
    let c = Client::start(&w, &peer.p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    // Everything here first: gen's build script links, and with the slot held below it could
    // not compile anywhere.
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    // gen (and core_lib after it) go to the peer; app, which links, waits for the slot.
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let ps = peer.stats();
    assert_eq!(n(&ps, "served_link_jobs"), 0, "{ps}");
    assert!(n(&ps, "served_jobs") >= 1, "{ps}");
    let linking = c.peer_field("linking");
    assert!(linking.starts_with("local"), "{linking}");
    assert!(linking.contains("clang-0"), "{linking}");
}

/// A peer without the toolchain (empty `HOMEBREW_PREFIX` and `RUSTUP_HOME`) installs it when
/// asked, through its rustup, side by side; meanwhile everything compiles here. Once it is
/// ready units go there.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn peer_lacking_toolchain_syncs_then_takes_units() {
    let w = PeerWorld::new();
    let root = w.root.path();
    let (release, host) = release_and_host();
    let rustup = root.join("rustup");
    let sysroot = rustup.join("toolchains").join(format!("{release}-{host}"));
    clone_sysroot(&sysroot);
    let empty_brew = root.join("empty-brew");
    std::fs::create_dir_all(&empty_brew).unwrap();
    let p = w.peer(
        PEER_HOST,
        &format!("{}accept_toolchain_installs = true\n", peer_toml(4)),
    );
    let fakes = Fakes::new(&root.join("pf"), &sysroot, Path::new(BIN));
    fakes.install_rustup(&p.join("home"));
    let peer_rustup = p.join("home/.rustup");
    let path = fakes.path();
    let child = w.start_daemon(
        &p,
        &[
            ("HOMEBREW_PREFIX", empty_brew.to_str().unwrap()),
            ("RUSTUP_HOME", peer_rustup.to_str().unwrap()),
            ("PATH", &path),
            ("SHELL", fakes.login_shell().to_str().unwrap()),
        ],
    );
    let _peer = PeerProcess {
        child: Some(child),
        p: p.clone(),
    };
    let c = Client::start(&w, &p, &[("RUSTUP_HOME", rustup.as_os_str())]);
    let rustc = sysroot.join("bin/rustc");
    let with_clone = |cmd: &mut Command| {
        cmd.env("RUSTC", &rustc).env("RUSTUP_HOME", &rustup);
    };

    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let mut first = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j1"]);
    with_clone(&mut first);
    ok(&mut first, "first build");
    assert_eq!(c.stat("remote_compiles"), 0);
    wait_until("the peer installed and has the toolchain", || {
        c.peer_field("toolchain") == "ready"
    });

    // A change to gen: gen, core_lib and app compile, gen on the peer (the one local slot is
    // held). The same target dir: gen's build script doesn't run again (it
    // would need that slot's token).
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let mut second = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]);
    with_clone(&mut second);
    let build = spawn(&mut second, "second build");
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "second build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);

    let calls = fakes.calls();
    let installs: Vec<&String> = calls
        .iter()
        .filter(|c| c.starts_with("rustup toolchain install "))
        .collect();
    assert_eq!(installs.len(), 1, "{calls:?}");
    assert!(installs[0].contains(&release), "{calls:?}");
    // It lists the peer's toolchains and reads its default first (an install it already has
    // is never claimed), and never sets a default: `rustup default` with no toolchain is the
    // query.
    assert!(
        calls.iter().any(|c| c == "rustup toolchain list"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("rustup default ")),
        "{calls:?}"
    );
    assert!(!calls.iter().any(|c| c.starts_with("brew")), "{calls:?}");
}

/// A client whose toolchain changes to one the peer lacks (a cloned sysroot
/// with a file added: another fingerprint, origin Other) compiles everything here; status
/// says why and how to fix it, nothing is asked of the peer, and the peer ran only the
/// original toolchain's jobs.
#[test]
fn toolchain_change_resyncs_and_never_mixes() {
    let w = PeerWorld::new();
    let root = w.root.path();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = hw.checkout("ws");
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "first build",
    );
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "first build");
    let served: Vec<String> = peer
        .stats
        .snapshot()
        .served_toolchains
        .into_keys()
        .collect();
    assert_eq!(served.len(), 1, "{served:?}");

    let (_, host) = release_and_host();
    let other = root.join("other");
    clone_sysroot(&other);
    std::fs::write(
        other.join("lib/rustlib").join(&host).join("lib/zz-marker"),
        "",
    )
    .unwrap();
    let before = c.stats();
    // The other toolchain's own cargo, and no library path: a rustup proxy's `LD_LIBRARY_PATH`
    // (Linux) names its toolchain's `lib`, and a `RUSTC` from another sysroot run with it loads
    // that toolchain's driver (and is that toolchain).
    let mut second = harness::cargo_at(
        &other.join("bin/cargo"),
        &ws,
        &hw.target("b"),
        &c.dir,
        &["build", "-p", "app", "-j4"],
    );
    second
        .env("RUSTC", other.join("bin/rustc"))
        .env_remove("LD_LIBRARY_PATH");
    ok(&mut second, "build with the other toolchain");
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        0,
        "{after}"
    );
    assert_eq!(
        harness::compiled_delta(&after, &before),
        APP_UNITS,
        "{after}"
    );
    wait_until("status says why the peer cannot take them", || {
        c.peer_field("toolchain").starts_with("local only: ")
    });
    let why = c.peer_field("toolchain");
    assert!(
        why.contains("not from rustup cannot be installed there"),
        "{why}"
    );
    let now: Vec<String> = peer
        .stats
        .snapshot()
        .served_toolchains
        .into_keys()
        .collect();
    assert_eq!(now, served);
}

/// While the peer's one serve slot is busy one more unit goes to wait there and the next queues
/// for the client's slot; that one takes the peer once a job ends: woken by the peer's `Load`,
/// while the local slot stays held.
#[test]
fn queued_leader_takes_peer_when_capacity_frees() {
    let w = PeerWorld::new();
    let job_park = w.root.path().join("job-park");
    mkfifo(&with_suffix(&job_park, ".go"));
    let jp = job_park.clone();
    let (p, peer) = peer_in_process(&w, 1, move |o| {
        o.hooks
            .on(HookPoint::BeforeJobOutput, Arc::new(move || park_once(&jp)));
    });
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let mut parked = Parked::start(&c, &hw.root);
    // Three one-crate builds (no build script: one would need the held token).
    let build = |name: &str| {
        let ws = solo(&hw.root, name);
        spawn(
            &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j4"]),
            name,
        )
    };
    let first = build("one");
    wait_until("a job holds the peer's serve slot", || job_park.exists());
    let second = build("two");
    wait_until("the second waits there", || {
        peer.peer_waits.others(&[0; 16]) == 1
    });
    // The third queues: no local token, enough waits on the peer.
    let third = build("three");
    wait_until("a leader queued here", || {
        status_json(&c.dir).is_some_and(|s| s["waiting"].as_u64().unwrap_or(0) >= 1)
    });
    assert_eq!(c.stat("remote_compiles"), 0);
    release(&with_suffix(&job_park, ".go"));
    c.wait_remote(3);
    assert!(parked.parked(), "the local slot was held throughout");
    parked.release();
    harness::check(first.wait(), "one");
    harness::check(second.wait(), "two");
    harness::check(third.wait(), "three");
    assert!(peer.stats.served_jobs.load(Ordering::Relaxed) >= 3);
}

/// The planner keeps units here (the peer's overhead seeded far above any compile), and the
/// one local slot is held. After the planner's probe, a queued unit goes to the idle peer
/// only speculatively, keeping its place here: its copy there finishing first is the result.
/// When the local slot frees first instead (the peer holds the copy before it compiles), that
/// copy is cancelled and the unit compiles here.
#[test]
fn a_queued_unit_goes_to_a_free_peer_speculatively_and_the_first_copy_wins() {
    let w = PeerWorld::new();
    let job_park = w.root.path().join("job-park");
    mkfifo(&with_suffix(&job_park, ".go"));
    let jp = job_park.clone();
    let jobs = Arc::new(AtomicU32::new(0));
    let counted = jobs.clone();
    let (p, peer) = peer_in_process(&w, 4, move |o| {
        let park = move || {
            if counted.fetch_add(1, Ordering::SeqCst) == 2 {
                park_once(&jp);
            }
        };
        o.hooks.on(HookPoint::JobQueued, Arc::new(park));
    });
    let c = Client::start(
        &w,
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
            ("MMRC_TEST_SPECULATE_ANY", OsStr::new("1")),
        ],
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    // Each crate built here first: the planner knows its compile time.
    for name in ["one", "two", "three"] {
        let ws = solo(&hw.root, name);
        ok(
            &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j1"]),
            name,
        );
    }
    let build = |name: &str| {
        let ws = hw.root.join(name);
        touch(&ws.join("src/lib.rs"));
        spawn(
            &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j4"]),
            name,
        )
    };
    let mut parked = Parked::start(&c, &hw.root);
    harness::check(build("one").wait(), "one");
    assert_eq!(c.stat("remote_compiles"), 1, "the probe: {}", c.stats());
    assert_eq!(c.stat("speculative_sent"), 0);
    harness::check(build("two").wait(), "two");
    let s = c.stats();
    assert_eq!(n(&s, "speculative_sent"), 1, "{s}\n{}", c.log());
    assert_eq!(n(&s, "speculative_won"), 1, "{s}");
    assert_eq!(n(&s, "remote_compiles"), 2, "{s}");
    assert!(parked.parked(), "the local slot was held throughout");
    let third = build("three");
    wait_until("the third copy is held on the peer", || job_park.exists());
    parked.release();
    harness::check(third.wait(), "three");
    let after = c.stats();
    assert_eq!(n(&after, "speculative_sent"), 2, "{after}");
    assert_eq!(n(&after, "speculative_lost"), 1, "{after}");
    assert_eq!(n(&after, "speculative_cancelled"), 1, "{after}");
    assert_eq!(n(&after, "speculative_kept"), 0, "{after}");
    assert_eq!(n(&after, "remote_compiles"), 2, "{after}");
    // The third unit, here (the parked compile was counted as it began).
    assert_eq!(harness::compiled_delta(&after, &s), 1, "{after}");
    release(&with_suffix(&job_park, ".go"));
    wait_until("the cancelled copy is gone from the peer", || {
        peer.stats.served_jobs_running.load(Ordering::Relaxed) == 0
    });
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 2);
}

/// A world where a queued unit's speculative copy on the peer is held once it is `Ready` there
/// (before its rustc runs), with the one local slot held: the client (through a proxy, if
/// `proxied`) and the peer, the parked local compile, the held copy's FIFO, and the spawned build of
/// crate `two`. The planner keeps units here (the peer's overhead seeded far above any
/// compile); `one` went to the peer as the planner's probe, measuring its speed.
struct HeldCopy {
    c: Client,
    peer: Arc<State>,
    proxy: Option<mmrc::test_util::netem::Proxy>,
    parked: Option<Parked>,
    go: PathBuf,
    two: harness::Running,
    _hw: harness::World,
}

impl HeldCopy {
    fn start(w: &PeerWorld, proxied: bool) -> HeldCopy {
        let job_park = w.root.path().join("job-park");
        mkfifo(&with_suffix(&job_park, ".go"));
        let jp = job_park.clone();
        let jobs = Arc::new(AtomicU32::new(0));
        let (p, peer) = peer_in_process(w, 4, move |o| {
            let park = move || {
                if jobs.fetch_add(1, Ordering::SeqCst) == 1 {
                    park_once(&jp);
                }
            };
            o.hooks.on(HookPoint::JobRunning, Arc::new(park));
            // A copy whose link broke ends soon after, and the peer with it.
            o.detach_grace = Duration::from_secs(5);
        });
        let env = [
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
            ("MMRC_TEST_SPECULATE_ANY", OsStr::new("1")),
            ("MMRC_LOG", OsStr::new("mmrc=debug")),
        ];
        let proxy = proxied
            .then(|| mmrc::test_util::netem::Proxy::start(PeerWorld::address(&p.join("state"))));
        let c = match &proxy {
            Some(proxy) => Client::start_at(w, proxy.addr(), &p, &env),
            None => Client::start(w, &p, &env),
        };
        let hw = harness::World::new();
        c.warm(&hw.root, "warm");
        for name in ["one", "two"] {
            let ws = solo(&hw.root, name);
            ok(
                &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j1"]),
                name,
            );
        }
        let build = |name: &str| {
            let ws = hw.root.join(name);
            touch(&ws.join("src/lib.rs"));
            spawn(
                &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j4"]),
                name,
            )
        };
        let parked = Parked::start(&c, &hw.root);
        harness::check(build("one").wait(), "one");
        let s = c.stats();
        assert_eq!(n(&s, "remote_compiles"), 1, "the probe: {s}\n{}", c.log());
        let two = build("two");
        wait_until("the copy of two is held on the peer", || job_park.exists());
        assert_eq!(c.stat("speculative_sent"), 1, "{}", c.stats());
        // Long enough there that the rest of its compile there is less than one here.
        std::thread::sleep(Duration::from_secs(3));
        HeldCopy {
            c,
            peer,
            proxy,
            parked: Some(parked),
            go: with_suffix(&job_park, ".go"),
            two,
            _hw: hw,
        }
    }

    /// The local slot frees: the held copy is expected to finish first, so it is kept and
    /// the slot goes on.
    fn free_the_slot(&mut self) {
        self.parked.take().unwrap().release();
        wait_until("the copy there is kept", || {
            self.c.stat("speculative_kept") == 1
        });
        assert_eq!(
            self.c.stat("speculative_cancelled"),
            0,
            "{}",
            self.c.stats()
        );
    }
}

/// A speculative copy compiling on the peer when the unit's local queue place gets a slot is
/// expected to finish first: it is kept, the slot goes to whoever waits next, and the copy
/// there is the result.
#[test]
fn a_speculative_copy_expected_to_finish_first_is_kept() {
    let w = PeerWorld::new();
    let mut h = HeldCopy::start(&w, false);
    let before = h.c.stats();
    h.free_the_slot();
    release(&h.go);
    harness::check(h.two.wait(), "two");
    let after = h.c.stats();
    assert_eq!(n(&after, "speculative_won"), 1, "{after}");
    assert_eq!(n(&after, "speculative_lost"), 0, "{after}");
    assert_eq!(n(&after, "remote_compiles"), 2, "{after}");
    // Nothing compiled here (the parked compile was counted as it began).
    assert_eq!(harness::compiled_delta(&after, &before), 0, "{after}");
    assert_eq!(h.peer.stats.served_jobs.load(Ordering::Relaxed), 2);
}

/// A kept copy whose link then breaks (the peer refused and every connection cut): the unit
/// takes a local slot again and compiles here, and the build succeeds.
#[test]
fn a_kept_copy_that_fails_compiles_here() {
    let w = PeerWorld::new();
    let mut h = HeldCopy::start(&w, true);
    let before = h.c.stats();
    h.free_the_slot();
    let proxy = h.proxy.as_ref().unwrap();
    proxy.refuse(true);
    proxy.cut_all();
    harness::check(h.two.wait(), "two");
    release(&h.go);
    let after = h.c.stats();
    assert_eq!(n(&after, "speculative_kept"), 1, "{after}");
    assert_eq!(n(&after, "speculative_lost"), 1, "{after}");
    assert_eq!(n(&after, "remote_compiles"), 1, "{after}");
    // Two, here (the parked compile was counted as it began).
    assert_eq!(harness::compiled_delta(&after, &before), 1, "{after}");
}

/// Each local compile of a class seen before measures the compile estimate, and a remote job
/// the peer's finish and its link cost: `status` shows how far off each was, a line in its
/// text and each kind in its JSON.
#[test]
fn status_shows_how_far_off_the_estimates_were() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(
        &w,
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
        ],
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "one");
    let target = hw.root.join("t").join("one");
    let edit = |n: u32| {
        let f = ws.join("src/lib.rs");
        let mut src = std::fs::read_to_string(&f).unwrap();
        src.push_str(&format!("\npub fn edited_{n}() -> u32 {{ {n} }}\n"));
        std::fs::write(f, src).unwrap();
    };
    ok(&mut c.cargo(&ws, &target, &["build", "-j1"]), "one");
    edit(1);
    ok(&mut c.cargo(&ws, &target, &["build", "-j1"]), "one again");
    // The local slot held: the planner's probe sends the unit to the peer.
    let parked = Parked::start(&c, &hw.root);
    edit(2);
    ok(
        &mut c.cargo(&ws, &target, &["build", "-j4"]),
        "one on the peer",
    );
    assert_eq!(c.stat("remote_compiles"), 1, "{}", c.stats());
    parked.release();
    let s = status_json(&c.dir).unwrap();
    let kinds: Vec<&str> = (s["estimates"].as_array().unwrap().iter())
        .map(|e| e["estimate"].as_str().unwrap())
        .collect();
    for kind in ["compile", "link", "peer"] {
        assert!(kinds.contains(&kind), "{kind}: {}", s["estimates"]);
    }
    let peer = (s["estimates"].as_array().unwrap().iter())
        .find(|e| e["estimate"] == "peer")
        .unwrap();
    // Its overhead seeded at ten minutes: far off.
    assert!(peer["off_percent"].as_u64().unwrap() > 100, "{peer}");
    let text = harness::run(&mut rf(&c.dir, &["status"]), "mmrc status");
    let text = String::from_utf8_lossy(&text.stdout);
    let line = text
        .lines()
        .find(|l| l.starts_with("estimates"))
        .unwrap_or_default();
    assert!(
        line.contains("compile within") && line.contains("peer "),
        "{text}"
    );
}

/// Bytes no compression makes smaller.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// A workspace of `n` libs that need nothing of each other, each with `files` files of `size`
/// bytes to send.
fn heavy_workspace(root: &Path, n: u32, files: u32, size: usize) -> PathBuf {
    let ws = root.join("heavy");
    let mut members = Vec::new();
    for i in 0..n {
        let d = ws.join(format!("h{i}"));
        std::fs::create_dir_all(d.join("src")).unwrap();
        let mut src = String::new();
        for f in 0..files {
            std::fs::write(
                d.join(format!("src/{f}.bin")),
                noise(u64::from(i * 100 + f + 1), size),
            )
            .unwrap();
            src.push_str(&format!(
                "pub fn d{f}() -> &'static [u8] {{ include_bytes!(\"{f}.bin\") }}\n"
            ));
        }
        std::fs::write(d.join("src/lib.rs"), src).unwrap();
        std::fs::write(
            d.join("Cargo.toml"),
            format!("[package]\nname = \"h{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        members.push(format!("\"h{i}\""));
    }
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[workspace]\nresolver = \"2\"\nmembers = [{}]\n\n[profile.dev]\nincremental = \
             false\n",
            members.join(", ")
        ),
    )
    .unwrap();
    ws
}

/// A client of the in-process peer behind a link of `rate` bytes per second out and ten times
/// that back, 100 ms there and back, that every connection shares; its planner decides.
fn behind_a_slow_link(
    w: &PeerWorld,
    rate: f64,
    tweak: impl FnOnce(&mut mmrc::daemon::server::Options),
) -> (Client, mmrc::test_util::netem::Proxy, Arc<State>) {
    let (p, peer) = peer_in_process(w, 4, tweak);
    let proxy = mmrc::test_util::netem::Proxy::start(PeerWorld::address(&p.join("state")));
    let c = Client::start_at(
        w,
        proxy.addr(),
        &p,
        &[
            ("MMRC_LOG", OsStr::new("mmrc=debug")),
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_DIRECT_IFS", OsStr::new("")),
        ],
    );
    let link = |rate: f64| {
        move |q: &mut mmrc::test_util::netem::Plan| {
            q.rate = Some(rate);
            q.delay = Duration::from_millis(50);
            q.shared = true;
        }
    };
    proxy.up(link(rate));
    proxy.down(link(rate * 10.0));
    (c, proxy, peer)
}

/// Over a slow link units go one after another: when the first starts compiling on the peer,
/// little more than its own inputs has gone, not a share of every unit's.
#[test]
fn over_a_slow_link_the_first_unit_arrives_soonest() {
    // On a machine too busy to run the peer for two seconds the session moves, and with the
    // link's speed known by then the units stay here: that is another test's case.
    let sent = (0..5).find_map(|_| sent_until_the_first_unit_starts());
    let sent = sent.expect("the session stayed up in one of five builds");
    // 3 MB of its own; four side by side had 12 on the way.
    assert!(sent < 7 << 20, "{sent} bytes");
}

/// What went over a slow link when the first of four units started compiling on the peer;
/// `None` if the session was lost before.
fn sent_until_the_first_unit_starts() -> Option<u64> {
    let w = PeerWorld::new();
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = started.clone();
    let (c, proxy, _peer) = behind_a_slow_link(&w, 1e6, move |o| {
        o.hooks.on(
            mmrc::daemon::hooks::HookPoint::JobRunning,
            Arc::new(move || s.store(true, Ordering::SeqCst)),
        );
    });
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = heavy_workspace(&hw.root, 4, 1, 3 << 20);
    let parked = Parked::start(&c, &hw.root);
    started.store(false, Ordering::SeqCst);
    let before = proxy.moved().0;
    let mut build = c
        .cargo(&ws, &hw.root.join("t"), &["build", "-j8"])
        .spawn()
        .unwrap();
    let mut moved = false;
    c.wait_for("a unit compiles on the peer", || {
        moved = c.log().contains("connecting again");
        moved || started.load(Ordering::SeqCst)
    });
    let sent = proxy.moved().0 - before;
    parked.release();
    assert!(build.wait().unwrap().success());
    println!("sent when the first unit started there: {sent}; the session moved: {moved}");
    (!moved).then_some(sent)
}

/// A unit whose inputs turn out to take far longer to send than it takes to compile comes back
/// once that shows, though the link's speed wasn't known when it was sent and the one slot here
/// is held; it compiles here when the slot frees.
#[test]
fn a_unit_that_crawls_over_the_link_is_taken_back() {
    let w = PeerWorld::new();
    let (c, proxy, _peer) = behind_a_slow_link(&w, 1e6, |_| {});
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = heavy_workspace(&hw.root, 1, 8, 12 << 20);
    let parked = Parked::start(&c, &hw.root);
    let before = proxy.moved().0;
    let mut build = c
        .cargo(&ws, &hw.root.join("t"), &["build", "-j8"])
        .spawn()
        .unwrap();
    c.wait_for("it is given up", || c.stat("remote_not_worth") == 1);
    parked.release();
    assert!(build.wait().unwrap().success());
    let sent = proxy.moved().0 - before;
    let s = c.stats();
    println!("sent of 96 MiB: {sent}");
    assert_eq!(n(&s, "remote_compiles"), 0, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert!(sent < 60 << 20, "{sent}");
}

/// A unit whose outputs come back far slower than it compiles is taken back once a slot here is
/// free: a link may carry much less one way than the other.
#[test]
fn a_unit_whose_outputs_crawl_back_is_taken_back() {
    let w = PeerWorld::new();
    let (c, proxy, _peer) = behind_a_slow_link(&w, 20e6, |_| {});
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    proxy.down(|q| q.rate = Some(0.25e6));
    let ws = heavy_workspace(&hw.root, 1, 1, 12 << 20);
    let parked = Parked::start(&c, &hw.root);
    let before = proxy.moved().1;
    let mut build = c
        .cargo(&ws, &hw.root.join("t"), &["build", "-j8"])
        .spawn()
        .unwrap();
    c.wait_for("its outputs come back", || {
        proxy.moved().1 - before > 1 << 20
    });
    parked.release();
    assert!(build.wait().unwrap().success());
    let came = proxy.moved().1 - before;
    let s = c.stats();
    println!("came back of 12 MiB: {came}");
    assert_eq!(n(&s, "remote_taken_back"), 1, "{s}");
    assert_eq!(n(&s, "remote_compiles"), 0, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert!(came < 8 << 20, "{came}");
}

/// With the link's speed known, a unit too much to send comes back before any of its inputs
/// went: the peer says what it lacks first, though its holdings are otherwise known well enough
/// to send ahead of that.
#[test]
fn a_unit_too_much_to_send_comes_back_before_any_input_goes() {
    let w = PeerWorld::new();
    let (c, proxy, _peer) = behind_a_slow_link(&w, 1e6, |_| {});
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = heavy_workspace(&hw.root, 2, 48, 1 << 20);
    let mut sent = Vec::new();
    for (i, krate) in ["h0", "h1"].into_iter().enumerate() {
        let parked = Parked::start(&c, &hw.root.join(krate));
        // What the one before left in the sockets' buffers has gone.
        let mut before = proxy.moved().0;
        c.wait_for("the link is quiet", || {
            std::thread::sleep(Duration::from_millis(500));
            let was = std::mem::replace(&mut before, proxy.moved().0);
            before - was < 20_000
        });
        let mut build = c
            .cargo(&ws, &hw.root.join("t"), &["build", "-j8", "-p", krate])
            .spawn()
            .unwrap();
        c.wait_for("it is given up", || {
            c.stat("remote_not_worth") == i as u64 + 1
        });
        parked.release();
        assert!(build.wait().unwrap().success());
        sent.push(proxy.moved().0 - before);
    }
    println!("sent of 48 MiB each: {sent:?}");
    assert_eq!(c.stat("remote_compiles"), 0, "{}", c.log());
    assert!(sent[1] < 300_000, "{sent:?}\n{}", c.log());
}

/// A unit on its build's critical path (a one-crate build: nothing else is pending) that would
/// wait for the held local slot is compared like any other: the peer (its overhead seeded
/// near zero) finishes it sooner, so it goes there, not speculatively. Over a metered link
/// that costs nothing per byte: no probe and no speculation could send it instead.
#[test]
fn a_critical_unit_that_would_wait_goes_where_it_finishes_sooner() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start_with(
        &w,
        PeerWorld::address(&p.join("state")),
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("1")),
            ("MMRC_METERED", OsStr::new("yes")),
            ("MMRC_LOG", OsStr::new("mmrc=debug")),
        ],
        "metered_cost_ms = 0\n",
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "one");
    let target = hw.root.join("t").join("one");
    // Long enough to compile that the trip to a peer on a busy machine is short beside it.
    let mut text = std::fs::read_to_string(ws.join("src/lib.rs")).unwrap();
    for i in 0..4000 {
        text.push_str(&format!(
            "pub fn f{i}(v: &[u32]) -> Vec<String> {{ v.iter().map(|x| format!(\"{i}{{x}}\")).collect() }}\n"
        ));
    }
    std::fs::write(ws.join("src/lib.rs"), text).unwrap();
    // Built here first: its compile time and its tail are known.
    ok(&mut c.cargo(&ws, &target, &["build", "-j1"]), "one here");
    let mut parked = Parked::start(&c, &hw.root);
    touch(&ws.join("src/lib.rs"));
    ok(&mut c.cargo(&ws, &target, &["build", "-j4"]), "one");
    let s = c.stats();
    assert_eq!(n(&s, "remote_compiles"), 1, "{s}\n{}", c.log());
    assert_eq!(n(&s, "speculative_sent"), 0, "{s}");
    assert!(parked.parked(), "the local slot was held throughout");
    assert!(
        c.log().contains(", critical: send"),
        "the unit was on its critical path: {}",
        c.log()
    );
    parked.release();
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// A unit the estimates keep here (the peer's overhead seeded at 10 minutes) waits while the
/// one local slot is held, `status` saying why it was not sent; once its wait passes the
/// queue's safety net it goes to the peer, which has room, instead of running here outside
/// admission.
#[test]
fn an_overdue_unit_goes_to_a_peer_with_room() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start_with(
        &w,
        PeerWorld::address(&p.join("state")),
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
            // No probe goes whatever the planner says.
            ("MMRC_METERED", OsStr::new("yes")),
            ("MMRC_TEST_QUEUE_TIMEOUT_MS", OsStr::new("4000")),
        ],
        "metered_cost_ms = 0\n",
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "one");
    let target = hw.root.join("t").join("one");
    ok(&mut c.cargo(&ws, &target, &["build", "-j1"]), "one here");
    assert_eq!(c.stat("remote_compiles"), 0, "kept here at first");
    let mut parked = Parked::start(&c, &hw.root);
    touch(&ws.join("src/lib.rs"));
    let mut build = c.cargo(&ws, &target, &["build", "-j4"]).spawn().unwrap();
    let mut why = String::new();
    wait_until("status says why the queued unit stays here", || {
        let s = status_json(&c.dir).unwrap_or_default();
        let kept = (s["builds"].as_array().into_iter().flatten())
            .flat_map(|b| b["kept"].as_array().cloned().unwrap_or_default())
            .find(|k| k[0] == "one");
        why = kept.map(|k| k[1].to_string()).unwrap_or_default();
        !why.is_empty()
    });
    assert!(why.contains(" vs ") && why.contains("here "), "{why}");
    assert!(build.wait().unwrap().success());
    assert!(parked.parked(), "the local slot was held throughout");
    let s = c.stats();
    assert_eq!(n(&s, "remote_compiles"), 1, "{s}\n{}", c.log());
    assert!(
        c.log()
            .contains("waited past the queue's safety net here: sent to"),
        "{}",
        c.log()
    );
    parked.release();
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// A unit that queued here while no peer was connected goes to one that connects meanwhile:
/// where it may go is worked out again then, not once for its whole wait.
#[cfg(unix)]
#[test]
fn a_unit_queued_with_no_peer_connected_goes_to_one_that_connects() {
    let w = PeerWorld::new();
    let mut peer = PeerProcess::start(&w, &[]);
    let c = Client::start_with(
        &w,
        PeerWorld::address(&peer.p.join("state")),
        &peer.p,
        &[],
        "",
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let before = c.stat("remote_compiles");
    let mut parked = Parked::start(&c, &hw.root);
    peer.kill();
    c.wait_for("the peer is gone", || c.peer_field("state") != "connected");
    let ws = solo(&hw.root, "one");
    let mut build = c
        .cargo(&ws, &hw.root.join("t").join("one"), &["build", "-j4"])
        .spawn()
        .unwrap();
    c.wait_for("the unit waits here for want of a peer", || {
        let s = status_json(&c.dir).unwrap_or_default();
        (s["builds"].as_array().into_iter().flatten())
            .flat_map(|b| b["kept"].as_array().cloned().unwrap_or_default())
            .any(|k| k[1].to_string().contains("no chosen peer"))
    });
    peer.child = Some(w.start_daemon(&peer.p, &[]));
    c.wait_for("the unit compiles on the peer", || {
        c.stat("remote_compiles") == before + 1
    });
    assert!(build.wait().unwrap().success());
    assert!(parked.parked(), "the local slot was held throughout");
    parked.release();
}

/// Speculation through a proxy at a few link classes: with the one local slot held, the time
/// a queued unit's build takes when its copy on the peer wins; then, with the peer holding the
/// copy before it compiles, the time from the local slot freeing to the build's end (the copy
/// there cancelled). Prints a table.
#[test]
#[ignore = "a measurement: run alone, in release"]
fn measure_speculation() {
    type Class = (&'static str, f64, u64, u64);
    const CLASSES: &[Class] = &[
        ("1 Gb/s", 1e9, 1, 0),
        ("300 Mb/s", 300e6, 3, 1),
        ("relayed vpn", 30e6, 120, 10),
    ];
    println!("class\tlocal build s\tspeculative win s\tlocal after cancel s");
    for &(name, rate, rtt, jitter) in CLASSES {
        let w = PeerWorld::new();
        let job_park = w.root.path().join("job-park");
        mkfifo(&with_suffix(&job_park, ".go"));
        let jp = job_park.clone();
        let jobs = Arc::new(AtomicU32::new(0));
        let counted = jobs.clone();
        let (p, _peer) = peer_in_process(&w, 4, move |o| {
            let park = move || {
                if counted.fetch_add(1, Ordering::SeqCst) == 2 {
                    park_once(&jp);
                }
            };
            o.hooks.on(HookPoint::JobQueued, Arc::new(park));
        });
        let proxy = mmrc::test_util::netem::Proxy::start(PeerWorld::address(&p.join("state")));
        proxy.both(|q| {
            q.rate = Some(rate / 8.0);
            q.delay = Duration::from_millis(rtt / 2);
            q.jitter = Duration::from_millis(jitter);
        });
        let c = Client::start_at(
            &w,
            proxy.addr(),
            &p,
            &[
                ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
                ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
                ("MMRC_TEST_SPECULATE_ANY", OsStr::new("1")),
            ],
        );
        let hw = harness::World::new();
        c.warm(&hw.root, "warm");
        let mut here = 0.0;
        for name in ["one", "two", "three"] {
            let ws = solo(&hw.root, name);
            let t = Instant::now();
            ok(
                &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j1"]),
                name,
            );
            here = t.elapsed().as_secs_f64();
        }
        let build = |name: &str| {
            let ws = hw.root.join(name);
            touch(&ws.join("src/lib.rs"));
            spawn(
                &mut c.cargo(&ws, &hw.root.join("t").join(name), &["build", "-j4"]),
                name,
            )
        };
        let parked = Parked::start(&c, &hw.root);
        harness::check(build("one").wait(), "one");
        let t = Instant::now();
        harness::check(build("two").wait(), "two");
        let won = t.elapsed().as_secs_f64();
        let third = build("three");
        wait_until("the third copy is held on the peer", || job_park.exists());
        let t = Instant::now();
        parked.release();
        harness::check(third.wait(), "three");
        let lost = t.elapsed().as_secs_f64();
        release(&with_suffix(&job_park, ".go"));
        let s = c.stats();
        assert_eq!(
            (n(&s, "speculative_won"), n(&s, "speculative_lost")),
            (1, 1),
            "{s}"
        );
        println!("{name}\t{here:.2}\t{won:.2}\t{lost:.2}");
    }
}

/// Over a metered link nothing goes speculatively: with the local slot held, a queued unit
/// waits for it.
#[test]
fn no_speculation_over_a_metered_link() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(
        &w,
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
            ("MMRC_METERED", OsStr::new("yes")),
        ],
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "one");
    ok(
        &mut c.cargo(&ws, &hw.root.join("t").join("one"), &["build", "-j1"]),
        "one here",
    );
    touch(&ws.join("src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let one = spawn(
        &mut c.cargo(&ws, &hw.root.join("t").join("one"), &["build", "-j4"]),
        "one",
    );
    wait_until("a leader queued here", || {
        status_json(&c.dir).is_some_and(|s| s["waiting"].as_u64().unwrap_or(0) >= 1)
    });
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(c.stat("speculative_sent"), 0, "{}", c.stats());
    assert_eq!(c.stat("remote_compiles"), 0, "{}", c.stats());
    parked.release();
    harness::check(one.wait(), "one");
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 0);
}

/// A compile error of the code's own on the peer (what the unit reads known from its class) is
/// the result: cargo prints the peer's error once and fails, and the unit is not compiled here
/// again.
#[test]
fn remote_compile_error_printed_once() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = hw.checkout("ws");
    // Built without the error first: what the crate reads is known for its class.
    let fine = c
        .cargo(&ws, &hw.target("a"), &["build", "-p", "broken", "-j4"])
        .output()
        .unwrap();
    assert!(fine.status.success(), "{}", text(&fine.stderr));
    let args = ["build", "-p", "broken", "--features", "broken", "-j4"];
    // Its build script runs first, here (it needs the local token the parked
    // compile will hold); broken fails here too, and no failure is stored.
    let first = c.cargo(&ws, &hw.target("a"), &args).output().unwrap();
    assert!(!first.status.success(), "{}", text(&first.stderr));
    assert_eq!(c.stat("remote_failures") + c.stat("remote_fallbacks"), 0);
    let mut parked = Parked::start(&c, &hw.root);
    let build = spawn(&mut c.cargo(&ws, &hw.target("a"), &args), "broken build");
    // The local slot stays held: the peer's failure is the result.
    let o = build.wait();
    assert!(parked.parked(), "the local slot was held throughout");
    parked.release();
    assert!(!o.status.success(), "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert_eq!(err.matches("error[E0308]").count(), 1, "{err}");
    assert_eq!(
        err.matches("could not compile `broken`").count(),
        1,
        "{err}"
    );
    assert!(peer.stats.served_jobs.load(Ordering::Relaxed) >= 1);
    let s = c.stats();
    assert_eq!(s["fallback_reasons"]["exit"].as_u64(), Some(0), "{s}");
    assert_eq!(s["remote_failures"].as_u64(), Some(1), "{s}");
}

/// A peer whose own compiles hold its 4 tokens, with 2 more queued, advertises no room
/// (`free == 0`, `queued == 2`), and a client with one slot sends it nothing.
#[test]
fn saturated_peer_advertises_no_capacity() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let held: Vec<_> = (0..4)
        .map(|_| peer.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued: Vec<_> = (0..2).map(|_| peer.admission.ticket(Kind::Local)).collect();
    let l = first_load(&w, &p);
    assert_eq!((l.free, l.queued), (0, 2), "{l:?}");
    let before = c.stats();
    let ws = hw.checkout("ws");
    ok(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        0,
        "{after}"
    );
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 0);
    assert_eq!(harness::compiled_delta(&after, &before), APP_UNITS);
    drop((queued, held));
}

/// The peer queues compiles of its own between the client's pick and its `Job`: the job
/// is refused `Busy` and the unit compiles here, counted as busy, not as a fallback.
#[test]
fn job_at_queued_peer_refused_busy_runs_locally() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let pause = w.root.path().join("pause");
    mkfifo(&with_suffix(&pause, ".go"));
    let armed = w.root.path().join("armed");
    let env = [
        ("MMRC_TEST_PAUSE_BEFORE_JOB", pause.as_os_str()),
        ("MMRC_TEST_ARMED", armed.as_os_str()),
    ];
    let c = Client::start(&w, &p, &env);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    std::fs::write(&armed, b"").unwrap();
    let parked = Parked::start(&c, &hw.root);
    let ws = solo(&hw.root, "busy");
    let build = spawn(
        &mut c.cargo(&ws, &hw.root.join("t/busy"), &["build", "-j4"]),
        "build",
    );
    wait_until("the leader picked the peer", || pause.exists());
    let held: Vec<_> = (0..4)
        .map(|_| peer.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued = peer.admission.ticket(Kind::Local);
    release(&with_suffix(&pause, ".go"));
    wait_until("the job was refused busy", || c.stat("remote_busy") >= 1);
    parked.release();
    harness::check(build.wait(), "build");
    let s = c.stats();
    assert_eq!(n(&s, "remote_busy"), 1, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert_eq!(n(&s, "remote_compiles"), 0, "{s}");
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 0);
    drop((queued, held));
}

/// A unit the peer refuses `Busy` while this machine has no slot free either goes there after
/// all once the peer has room: it doesn't wait for a slot here only.
#[test]
fn a_refused_unit_goes_to_whichever_machine_is_free_first() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let pause = w.root.path().join("pause");
    mkfifo(&with_suffix(&pause, ".go"));
    let armed = w.root.path().join("armed");
    let env = [
        ("MMRC_TEST_PAUSE_BEFORE_JOB", pause.as_os_str()),
        ("MMRC_TEST_ARMED", armed.as_os_str()),
    ];
    let c = Client::start(&w, &p, &env);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    std::fs::write(&armed, b"").unwrap();
    let parked = Parked::start(&c, &hw.root);
    let ws = solo(&hw.root, "busy");
    let build = spawn(
        &mut c.cargo(&ws, &hw.root.join("t/busy"), &["build", "-j4"]),
        "build",
    );
    wait_until("the leader picked the peer", || pause.exists());
    let held: Vec<_> = (0..4)
        .map(|_| peer.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued = peer.admission.ticket(Kind::Local);
    release(&with_suffix(&pause, ".go"));
    wait_until("the job was refused busy", || c.stat("remote_busy") >= 1);
    drop((queued, held));
    // The slot here stays taken all along.
    harness::check(build.wait(), "build");
    let s = c.stats();
    assert_eq!(n(&s, "remote_compiles"), 1, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 1);
    parked.release();
}

/// A client with its one slot taken, a peer with all of its own taken by jobs, and a unit sent
/// to wait there: the client, what holds its slot, what holds the peer's, and the build.
#[allow(clippy::type_complexity)]
fn unit_waiting_there(
    w: &PeerWorld,
    p: &Path,
    peer: &Arc<State>,
    hw: &harness::World,
    env: &[(&str, &OsStr)],
) -> (
    Client,
    Parked,
    Vec<mmrc::daemon::slots::SlotGuard>,
    impl FnOnce() + use<>,
) {
    let c = Client::start(w, p, env);
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let held: Vec<_> = (0..4)
        .map(|_| peer.admission.try_acquire(Kind::Remote).unwrap())
        .collect();
    let loads = peer.opts.hooks.counted("load_pushed");
    wait_until("the client knows its slots are taken", || {
        peer.opts.hooks.counted("load_pushed") >= loads + 3
    });
    let ws = solo(&hw.root, "waits");
    let build = spawn(
        &mut c.cargo(&ws, &hw.root.join("t/waits"), &["build", "-j4"]),
        "build",
    );
    wait_until("the unit waits there", || {
        peer.peer_waits.others(&[0; 16]) == 1
    });
    (c, parked, held, move || {
        harness::check(build.wait(), "build");
    })
}

/// A peer whose slots are all taken by jobs still gets the next unit, which waits there for the
/// first slot to come free.
#[test]
fn a_unit_waits_on_a_full_peer_for_its_next_slot() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let hw = harness::World::new();
    let (c, parked, held, done) = unit_waiting_there(&w, &p, &peer, &hw, &[]);
    drop(held);
    done();
    let s = c.stats();
    assert_eq!(n(&s, "remote_compiles"), 1, "{s}");
    assert_eq!(n(&s, "remote_busy"), 0, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert_eq!(peer.peer_waits.others(&[0; 16]), 0);
    parked.release();
}

/// A unit that waits on a full peer is taken back when a slot here comes free first.
#[test]
fn a_unit_waiting_on_a_full_peer_takes_a_slot_here() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let hw = harness::World::new();
    let (c, parked, held, done) = unit_waiting_there(
        &w,
        &p,
        &peer,
        &hw,
        &[("MMRC_TEST_ALWAYS_SEND", OsStr::new("0"))],
    );
    parked.release();
    done();
    let s = c.stats();
    assert_eq!(n(&s, "remote_taken_back"), 1, "{s}");
    assert_eq!(n(&s, "remote_compiles"), 0, "{s}");
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    wait_until("it left the queue there", || {
        peer.peer_waits.others(&[0; 16]) == 0
    });
    drop(held);
}

/// A peer that serves as many sessions of this machine as it may is busy: the unit compiles
/// here, and nothing counts as failed.
#[test]
fn a_peer_at_its_session_cap_is_busy() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let me = peer.membership.peers()[0].key;
    // On a loaded machine the link may pass for a slow one, which keeps sessions ready: a build
    // that finds one goes there, and the next has one less.
    let mut open = Vec::new();
    let mut went = 0;
    let build = loop {
        open.extend(std::iter::from_fn(|| peer.peer_sessions.open(&me).ok()));
        assert!(!open.is_empty() && went < 50, "{went} went there");
        let name = format!("cap{went}");
        let ws = solo(&hw.root, &name);
        let mut cmd = c.cargo(&ws, &hw.root.join("t").join(&name), &["build", "-j4"]);
        let build = spawn(&mut cmd, "build");
        wait_until("the unit went, or the peer had no session left", || {
            c.stat("remote_busy") >= 1 || c.stat("remote_compiles") > went
        });
        if c.stat("remote_busy") >= 1 {
            break build;
        }
        harness::check(build.wait(), "build");
        went += 1;
    };
    parked.release();
    harness::check(build.wait(), "build");
    let s = c.stats();
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
    assert_eq!(n(&s, "remote_compiles"), went, "{s}");
    drop(open);
}

/// With no compile allowed here, a unit the peer refuses `Busy` waits for it, and goes there
/// once it has room.
#[test]
fn a_unit_kept_off_this_machine_waits_out_a_busy_peer() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let pause = w.root.path().join("pause");
    mkfifo(&with_suffix(&pause, ".go"));
    let armed = w.root.path().join("armed");
    let env = [
        ("MMRC_TEST_PAUSE_BEFORE_JOB", pause.as_os_str()),
        ("MMRC_TEST_ARMED", armed.as_os_str()),
    ];
    let c = Client::start(&w, &p, &env);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    std::fs::write(&armed, b"").unwrap();
    let ws = solo(&hw.root, "busy");
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &hw.root.join("t/busy"), &["build", "-j4"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    let build = spawn(&mut cmd, "build");
    wait_until("the leader picked the peer", || pause.exists());
    let held: Vec<_> = (0..4)
        .map(|_| peer.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued = peer.admission.ticket(Kind::Local);
    release(&with_suffix(&pause, ".go"));
    wait_until("the job was refused busy", || c.stat("remote_busy") >= 1);
    drop((queued, held));
    harness::check(build.wait(), "build");
    let s = c.stats();
    assert_eq!(harness::delta(&s, &before, "remote_compiles"), 1, "{s}");
    assert_eq!(harness::compiled_delta(&s, &before), 0, "{s}");
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 1);
}

/// A peer with 0.5 GiB of memory free is not picked for units predicted at 1 GiB (the
/// default for a class with no history): they wait for the local slot.
#[test]
fn low_memory_peer_not_picked() {
    let w = PeerWorld::new();
    let physical = 8 * GIB;
    let (p, peer) = peer_in_process(&w, 4, |o| {
        o.test_mem = Some(MemSample {
            available: GIB / 2,
            physical,
            pressure: Pressure::Normal,
        });
    });
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let parked = Parked::start(&c, &hw.root);
    let ws = solo(&hw.root, "low");
    let build = spawn(
        &mut c.cargo(&ws, &hw.root.join("t/low"), &["build", "-j4"]),
        "build",
    );
    wait_until("the unit queued here", || {
        status_json(&c.dir).is_some_and(|s| s["waiting"].as_u64().unwrap_or(0) >= 1)
    });
    // Three more of the peer's `Load`s go out meanwhile (counted, not timed):
    // none makes it pickable.
    let loads = peer.opts.hooks.counted("load_pushed");
    wait_until("three more Loads pushed", || {
        peer.opts.hooks.counted("load_pushed") >= loads + 3
    });
    assert_eq!(c.stat("remote_compiles"), 0);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(c.stat("remote_compiles"), 0);
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), 0);
}

/// A target dir spelled with `..` (`CARGO_TARGET_DIR=<checkout>/../t`) goes remote
/// like any other: the peer places it where its `..` leads, as it does here.
#[test]
fn parent_dir_target_goes_remote() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = ws.join("../t/dotdot");
    c.warm_fixture(&ws, &target);
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target, "app"), APP_OUTPUT_V1);
}

/// With the planner on: a peer whose measured overhead
/// is inflated (a loaded machine's sample: here seeded at 10 minutes, far above any unit's
/// compile and queue wait) still gets a unit queued here while it is idle, within the probe
/// window.
#[test]
fn planner_probes_idle_peer_despite_inflated_overhead() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(
        &w,
        &p,
        &[
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("600000")),
        ],
    );
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    // Built here first: the planner knows each unit's compile time here.
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    // The one local slot is held, the peer is idle.
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    let t0 = Instant::now();
    c.wait_for("a unit reached the peer", || {
        harness::delta(&c.stats(), &before, "remote_compiles") >= 1
    });
    assert!(
        t0.elapsed() < mmrc::remote::peers::PROBE_EVERY,
        "{:?}",
        t0.elapsed()
    );
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
}

/// A linking unit queued for the one local slot, with a peer that has room
/// but links with another `cc`, can never go there: its link identity is computed once,
/// and it never waits for the peer's capacity (no re-pick at each `Load`).
#[test]
fn queued_unit_no_peer_can_take_is_not_repicked() {
    use common::inproc::{self, Harness};
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |o| {
        let (_, mut id) = mmrc::remote::platform::current()
            .peer_link_identity(None)
            .expect("this machine links");
        id.cc = "clang-0".into();
        o.hooks.set_link_identity(id);
    });
    let cfg = Config {
        cores: Some(1),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let client = w.client_dir();
    let h = Harness::start_seeded(
        cfg,
        |dir| {
            for f in ["identity.key", "farm.json"] {
                std::fs::copy(client.join(f), dir.join(f)).unwrap();
            }
            PeerWorld::introduce(
                dir,
                &PeerWorld::key_of(&p.join("state")),
                PeerWorld::address(&p.join("state")),
            );
        },
        |_| {},
    );
    wait_until("the client is connected with a Load", || {
        h.state
            .peers
            .connected()
            .first()
            .is_some_and(|p| p.load().is_some())
    });
    let held = h.state.admission.try_acquire(Kind::Local).unwrap();
    let t = h.target("t");
    std::fs::write(h.ws.join("src/main.rs"), "fn main() {}\n").unwrap();
    let args: Vec<String> = inproc::lib_args(&t, "app")
        .into_iter()
        .map(|a| match a.as_str() {
            "src/lib.rs" => "src/main.rs".to_string(),
            "lib" => "bin".to_string(),
            _ => a,
        })
        .collect();
    // As cargo passes it for a profile with debuginfo, before the wrapper's remap (which must
    // stay last): an Apple target's rustc default, `packed`, runs dsymutil and passes
    // through.
    let mut args = args;
    let at = args.len() - 1;
    args.splice(
        at..at,
        ["-C".to_string(), "split-debuginfo=unpacked".to_string()],
    );
    let mut c = h.connect(inproc::request(&h.ws, args, inproc::env_for(&t)));
    // (Heartbeats may come first: the link identity takes a few processes, slow under load.)
    let first = loop {
        match c.recv() {
            mmrc::protocol::ServerMsg::Heartbeat => continue,
            m => break m,
        }
    };
    assert_eq!(first, mmrc::protocol::ServerMsg::Queued);
    // The peer pushes a `Load` with room every 500 ms, and its toolchain answer comes too:
    // five more of them (counted, not timed).
    let loads = peer.opts.hooks.counted("load_pushed");
    wait_until("five more Loads pushed", || {
        peer.opts.hooks.counted("load_pushed") >= loads + 5
    });
    let hooks = &h.state.opts.hooks;
    let (computed, waits) = (
        hooks.counted("link_identity"),
        hooks.counted("capacity_wait"),
    );
    drop(c);
    drop(held);
    assert_eq!(computed, 1, "link identities computed for one placement");
    assert_eq!(waits, 0, "waits for a peer that can never take it");
}

/// After a change upstream, core_lib has no manifest for its new pre-key; its
/// class's newest manifest names the file it reads outside its package dir, which ships with
/// the job. It compiles on the peer, and no remote compile fails.
#[test]
fn rebuild_after_upstream_change_ships_the_class_hint() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    // gen, then core_lib, each on the peer or failed there; app waits for the local slot.
    c.wait_gen_and_core_lib_tried(&before);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_fallbacks"),
        0,
        "{after}\n{}",
        c.log()
    );
    assert!(
        harness::delta(&after, &before, "remote_compiles") >= 2,
        "{after}"
    );
}

/// A crate whose output here names its own dir (`env!("CARGO_MANIFEST_DIR")` kept as a string)
/// is compiled on a peer with that dir's name: its output is what one here writes.
#[test]
fn output_naming_its_dir_is_written_on_a_peer_as_here() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "named");
    let lib = ws.join("src/lib.rs");
    let source = |n: u32| {
        let s = format!(
            "pub fn dir() -> &'static str {{ env!(\"CARGO_MANIFEST_DIR\") }}\npub const N: u32 = {n};\n"
        );
        std::fs::write(&lib, s).unwrap();
    };
    source(1);
    let target = hw.target("named");
    ok(&mut c.cargo(&ws, &target, &["build", "-j1"]), "build here");
    source(2);
    let served = peer.stats.served_jobs.load(Ordering::Relaxed);
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &target, &["build", "-j1"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "rebuild");
    let after = c.stats();
    let delta = |name: &str| harness::delta(&after, &before, name);
    assert_eq!(delta("remote_fallbacks"), 0, "{after}\n{}", c.log());
    assert_eq!(delta("remote_compiles"), 1, "{after}\n{}", c.log());
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), served + 1);
    let there = std::fs::read(target.join("debug/libnamed.rlib")).unwrap();
    let mut here = plain_cargo(&ws, &target, &["build", "-j1"]);
    touch(&lib);
    ok(&mut here, "plain rebuild");
    let has = |b: &[u8], s: &str| b.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(has(&there, ws.to_str().unwrap()), "names its dir here");
    assert!(
        !has(&there, p.to_str().unwrap()),
        "names no dir of the peer"
    );
}

/// A program that keeps its dir's name, reads a file by it as it compiles, and has a macro do so
/// too, is compiled on a peer the first time it is seen: the file is found there, and the name in
/// the program is the one here.
#[test]
fn a_program_that_names_its_dir_goes_with_its_first_compile() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "named");
    std::fs::write(ws.join("data.txt"), "read there").unwrap();
    std::fs::write(
        ws.join("src/main.rs"),
        "const T: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/data.txt\"));\n\
         macro_rules! at { ($f:literal) => { concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/\", $f) } }\n\
         fn main() { println!(\"{T}|{}|{}\", env!(\"CARGO_MANIFEST_DIR\"), at!(\"x\")); }\n",
    )
    .unwrap();
    let target = hw.target("named");
    let links = peer.stats.served_link_jobs.load(Ordering::Relaxed);
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &target, &["build", "-j1"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build");
    let after = c.stats();
    let fell = harness::delta(&after, &before, "remote_fallbacks");
    assert_eq!(fell, 0, "{after}\n{}", c.log());
    let linked = peer.stats.served_link_jobs.load(Ordering::Relaxed);
    assert_eq!(linked, links + 1, "{}", c.log());
    let exe = target.join(format!("debug/named{}", std::env::consts::EXE_SUFFIX));
    let out = std::process::Command::new(&exe).output().unwrap();
    let dir = ws.to_str().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        format!("read there|{dir}|{dir}/x")
    );
    // And cargo has what it needs to know that nothing changed.
    let mut again = c.cargo(&ws, &target, &["build", "-j1"]);
    let said = again.output().unwrap();
    let said = String::from_utf8_lossy(&said.stderr).into_owned();
    assert!(!said.contains("Compiling"), "{said}");
}

/// Such a crate that also reads a file by that name is not given the peer's own file: the peer
/// drops the result, the crate compiles here, and its next change is not sent.
#[test]
fn a_file_read_by_that_name_keeps_the_crate_here() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "named");
    std::fs::write(ws.join("data.txt"), "data").unwrap();
    let target = hw.target("named");
    let build = |n: u32, local: &str| {
        let s = format!(
            "pub fn dir() -> &'static str {{ env!(\"CARGO_MANIFEST_DIR\") }}\npub const N: u32 = \
             {n};\npub const D: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \
             \"/data.txt\"));\n"
        );
        std::fs::write(ws.join("src/lib.rs"), s).unwrap();
        let before = c.stats();
        let mut cmd = c.cargo(&ws, &target, &["build", "-j1"]);
        cmd.env("MMRC_LOCAL_COMPILES", local);
        ok(&mut cmd, "build");
        harness::delta(&c.stats(), &before, "remote_fallbacks")
    };
    build(1, "1");
    assert_eq!(build(2, "0"), 1, "{}", c.log());
    let served = peer.stats.served_jobs.load(Ordering::Relaxed);
    assert_eq!(build(3, "0"), 0, "{}", c.log());
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), served);
}

/// A crate that reads a file of its workspace outside its package dir (`include_str!` through
/// `..`), built before without mmrc (no manifest, no class hint), goes to the peer with what
/// its own last `.d` names: the peer reads the file as rustc does here, and nothing falls back.
#[test]
fn own_last_dep_info_ships_what_lies_outside_the_package() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = hw.root.join("incws");
    std::fs::create_dir_all(ws.join("inc/src")).unwrap();
    std::fs::create_dir_all(ws.join("shared")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"inc\"]\nresolver = \"2\"\n\n[profile.dev]\nincremental = false\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("inc/Cargo.toml"),
        "[package]\nname = \"inc\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n\n\
         [lib]\ndoctest = false\n",
    )
    .unwrap();
    std::fs::write(ws.join("shared/data.txt"), "shared data\n").unwrap();
    let lib = ws.join("inc/src/lib.rs");
    std::fs::write(
        &lib,
        "pub const DATA: &str = include_str!(\"../../shared/data.txt\");\n",
    )
    .unwrap();
    let target = hw.target("inc");
    let mut plain = c.cargo(&ws, &target, &["build", "-j1"]);
    plain.env("MMRC_DISABLE", "1");
    ok(&mut plain, "build without mmrc");
    touch(&lib);
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &target, &["build", "-j1"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "rebuild");
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_fallbacks"),
        0,
        "{after}\n{}",
        c.log()
    );
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        1,
        "{after}"
    );
}

/// Once a compile here of that crate names no dir of its own any more, its next one goes to a
/// peer again.
#[test]
fn a_crate_that_no_longer_names_its_dir_goes_again() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "named");
    let lib = ws.join("src/lib.rs");
    let target = hw.target("named");
    let build = |source: &str, local: &str| {
        std::fs::write(&lib, source).unwrap();
        let mut cmd = c.cargo(&ws, &target, &["build", "-j1"]);
        cmd.env("MMRC_LOCAL_COMPILES", local);
        ok(&mut cmd, source);
    };
    build(
        "pub fn dir() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n",
        "1",
    );
    build("pub fn dir() -> &'static str { \"none\" }\n", "1");
    let served = peer.stats.served_jobs.load(Ordering::Relaxed);
    build("pub fn dir() -> &'static str { \"still none\" }\n", "0");
    assert_eq!(
        peer.stats.served_jobs.load(Ordering::Relaxed),
        served + 1,
        "{}",
        c.log()
    );
}

/// A macro reached through another crate puts the peer's path in a function body: the rmeta
/// says nothing of it, the outputs are thrown away, and the compile here has another hash. No
/// dependent may have been given the peer's rmeta by then.
#[test]
fn a_macro_behind_a_facade_gives_no_early_rmeta() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |o| {
        o.hooks.on(
            HookPoint::JobRustcDone,
            Arc::new(|| std::thread::sleep(Duration::from_secs(3))),
        );
    });
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = hw.root.join("facade");
    let member = |name: &str, more: &str, file: &str, code: &str| {
        let d = ws.join(name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        let toml = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}\n"
        );
        std::fs::write(d.join("Cargo.toml"), toml).unwrap();
        std::fs::write(d.join("src").join(file), code).unwrap();
    };
    member(
        "mac",
        "[lib]\nproc-macro = true",
        "lib.rs",
        "use proc_macro::{Literal, TokenStream, TokenTree};\n#[proc_macro]\npub fn dir(_: \
         TokenStream) -> TokenStream {\n    let d = \
         std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n    \
         TokenTree::from(Literal::string(&d)).into()\n}\n",
    );
    let on = |deps: &[&str]| {
        let all: String = (deps.iter())
            .map(|d| format!("{d} = {{ path = \"../{d}\" }}\n"))
            .collect();
        format!("[dependencies]\n{all}")
    };
    member("facade", &on(&["mac"]), "lib.rs", "pub use mac::dir;\n");
    member(
        "user",
        &on(&["facade"]),
        "lib.rs",
        "pub fn dir() -> &'static str { facade::dir!() }\n",
    );
    member(
        "mid",
        &on(&["user"]),
        "lib.rs",
        "pub fn len() -> usize { user::dir().len() }\n",
    );
    member(
        "app",
        &on(&["mid", "user"]),
        "main.rs",
        "fn main() { assert_eq!(mid::len(), user::dir().len()); }\n",
    );
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"mac\", \"facade\", \"user\", \"mid\", \
         \"app\"]\n\n[profile.dev]\nincremental = false\n",
    )
    .unwrap();
    let mut cmd = c.cargo(&ws, &hw.target("facade"), &["build", "-j4"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build");
    let s = c.stats();
    assert_eq!(s["fallback_reasons"]["scan"], 1, "the peer's `user`: {s}");
}

/// A build killed while its unit compiles on a peer gives the peer job up:
/// the client's reservation goes at once, with the peer still holding the job.
// Unix only: a build killed by a signal.
#[cfg(unix)]
#[test]
fn killed_build_cancels_its_remote_job() {
    let w = PeerWorld::new();
    let job_park = w.root.path().join("job-park");
    mkfifo(&with_suffix(&job_park, ".go"));
    let jp = job_park.clone();
    let (p, peer) = peer_in_process(&w, 4, move |o| {
        o.hooks
            .on(HookPoint::BeforeJobOutput, Arc::new(move || park_once(&jp)));
    });
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(&c, &hw.root);
    let mut build = spawn(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    wait_until("a job holds a peer slot", || job_park.exists());
    let running = || c.peer().map(|p| p["running"].as_u64().unwrap_or(0));
    assert!(running() >= Some(1), "{:?}", c.peer());
    // The build dies (cargo and its wrappers).
    for pid in common::procs::children(build.child.pid) {
        // SAFETY: a signal to a child of the cargo this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let _ = build.child.kill();
    wait_until("the client gave the peer job up", || running() == Some(0));
    // ... while the peer still holds it, parked (this was a vacuous check).
    let on_peer = || peer.stats.served_jobs_running.load(Ordering::Relaxed);
    assert!(on_peer() >= 1, "the peer job ended first");
    release(&with_suffix(&job_park, ".go"));
    wait_until("the peer job ended", || on_peer() == 0);
    drop(parked);
    let _ = build.wait();
    let s = c.stats();
    assert_eq!(n(&s, "remote_fallbacks"), 0, "{s}");
}

/// With `CARGO_TARGET_DIR=<checkout>/../t`, what the peer compiles is byte for
/// byte what this machine compiles: gen's rlib, rmeta and `.d`, built here first, then (the
/// store emptied, the source touched) on the peer.
#[test]
fn parent_dir_target_remote_bytes_equal_local() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = ws.join("../t/bytes");
    c.warm_fixture(&ws, &target);
    let local = gen_outputs(&target);
    assert_eq!(
        local.len(),
        3,
        "{:?}",
        local.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );
    ok(&mut rf(&c.dir, &["clean"]), "mmrc clean");
    // Newer, the same bytes: cargo compiles gen again, and nothing is stored to hit.
    let lib = ws.join("gen/src/lib.rs");
    std::fs::File::options()
        .write(true)
        .open(&lib)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    let before = c.stats();
    let parked = Parked::start(&c, &hw.root);
    let build = spawn(
        &mut c.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_remote(n(&before, "remote_compiles") + 1);
    parked.release();
    harness::check(build.wait(), "build");
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_fallbacks"),
        0,
        "{after}"
    );
    assert_same_outputs(&local, &gen_outputs(&target));
}

/// gen's rlib, rmeta and `.d` in target dir `target` (wherever this cargo puts them:
/// `debug/deps`, or `debug/build/gen/*/out`), as (file name, bytes), sorted.
fn gen_outputs(target: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(d: &Path, v: &mut Vec<(String, Vec<u8>)>) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, v);
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let ours = (name.starts_with("libgen-")
                && (name.ends_with(".rlib") || name.ends_with(".rmeta")))
                || (name.starts_with("gen-") && name.ends_with(".d"));
            if ours {
                v.push((name, std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut v = Vec::new();
    walk(&target.join("debug"), &mut v);
    v.sort();
    v
}

/// `local` and `remote` ([`gen_outputs`]) are the same files, byte for byte.
fn assert_same_outputs(local: &[(String, Vec<u8>)], remote: &[(String, Vec<u8>)]) {
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    assert_eq!(names(local), names(remote));
    for ((name, a), (_, b)) in local.iter().zip(remote) {
        assert!(
            a == b,
            "{name} differs between the local and the remote compile"
        );
    }
}

/// The first file under `dir` (recursively) whose name `want`s.
#[cfg(unix)]
fn find_named(dir: &Path, want: &dyn Fn(&str) -> bool) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Some(f) = find_named(&p, want) {
                return Some(f);
            }
        } else if want(&e.file_name().to_string_lossy()) {
            return Some(p);
        }
    }
    None
}

/// A committed follower (its wrapper printed the leader's rmeta artifact line) whose leader
/// is stopped and demoted is re-elected while the client's one slot is taken and the peer
/// has room. It compiles here, not on the peer (whose relayed output would repeat the rmeta
/// line, which makes cargo panic), and its build succeeds with every artifact line printed
/// once.
// Unix only: a stopped (SIGSTOP) leader and a shell-script rustc.
#[cfg(unix)]
#[test]
fn reelected_committed_follower_stays_local_and_prints_artifacts_once() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(
        &w,
        &p,
        &[
            ("MMRC_TEST_LIVENESS_MS", OsStr::new("100")),
            ("MMRC_TEST_STOPPED_FOR_MS", OsStr::new("1000")),
            ("MMRC_LOG", OsStr::new("info,mmrc=debug")),
        ],
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = solo(&hw.root, "x");
    // A `rustc` (so its toolchain is the real one's) whose first compile of x runs rustc and
    // then waits at a gate before it exits: its rmeta is published, and it can be stopped.
    let shim_dir = hw.root.join("shim");
    std::fs::create_dir_all(&shim_dir).unwrap();
    let shim = shim_dir.join("rustc");
    let marker = hw.root.join("x-leader");
    let gate = hw.root.join("gate.fifo");
    mkfifo(&gate);
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\n\
             real='{real}'\n\
             case \" $* \" in *' -vV '*|*' -V '*|*' --version '*|*' --print'*) exec \"$real\" \"$@\";; esac\n\
             name=-; prev=; for a in \"$@\"; do [ \"$prev\" = --crate-name ] && name=$a; prev=$a; done\n\
             if [ \"$name\" = x ] && mkdir '{marker}' 2>/dev/null; then\n\
             echo $$ > '{marker}/pid.tmp'; mv '{marker}/pid.tmp' '{marker}/pid'\n\
             \"$real\" \"$@\"; c=$?; exec 3< '{gate}'; exit $c\n\
             fi\n\
             exec \"$real\" \"$@\"\n",
            real = real_rustc().display(),
            marker = marker.display(),
            gate = gate.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // What the follower's wrapper prints, teed (cargo's own JSON would hide a repeat).
    let log = hw.root.join("follower-wrapper-stderr.log");
    let tee = hw.root.join("tee-wrapper.sh");
    tee_wrapper(&tee, &log);
    let before = c.stats();
    let leader = spawn(
        c.cargo(&ws, &hw.target("a"), &["build"])
            .env("RUSTC", &shim),
        "leader build",
    );
    let pid_file = marker.join("pid");
    c.wait_for("the leader's rustc at its gate", || pid_file.exists());
    let shim_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let follower = spawn(
        c.cargo(&ws, &hw.target("b"), &["build"])
            .env("RUSTC", &shim)
            .env("RUSTC_WRAPPER", &tee),
        "follower build",
    );
    let deps = hw.target("b").join("debug");
    c.wait_for("the follower given the leader's rmeta", || {
        find_named(&deps, &|n| n.starts_with("libx-") && n.ends_with(".rmeta")).is_some()
    });
    // Queued behind the leader for the one slot: it takes the token the stopped leader gives
    // back, so the re-elected follower finds none here, and the peer has room.
    let mut parked = Parked::spawn(&c, &hw.root);
    c.wait_for("the parked compile queued", || {
        status_json(&c.dir).is_some_and(|s| s["waiting"] == 1)
    });
    // SAFETY: the shim is a process of this test's.
    assert_eq!(unsafe { libc::kill(shim_pid, libc::SIGSTOP) }, 0);
    c.wait_for("the follower re-elected", || c.stat("reelections") == 1);
    parked.wait_parked();
    parked.release();
    let out = follower.wait();
    // SAFETY: as above.
    assert_eq!(unsafe { libc::kill(shim_pid, libc::SIGCONT) }, 0);
    // Held open until the leader is done: on Linux the shim's open of the gate, interrupted
    // by the stop, starts over once continued and misses a writer that came and went.
    let _gate = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&gate)
        .unwrap();
    let printed = std::fs::read_to_string(&log).unwrap_or_default();
    let after = c.stats();
    assert!(
        out.status.success(),
        "follower: {}\n--- printed\n{printed}\n{after}\n{}",
        text(&out.stderr),
        c.log()
    );
    harness::check(leader.wait(), "leader build");
    let lines: Vec<&str> = printed
        .lines()
        .filter(|l| l.contains("\"artifact\""))
        .collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("libx-") && l.contains(".rmeta")),
        "{printed}"
    );
    let mut unique = lines.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        lines.len(),
        "an artifact line twice: {lines:#?}"
    );
    assert_eq!(after["leader_demotion_causes"]["stopped"], 1, "{after}");
    assert_eq!(harness::delta(&after, &before, "reelections"), 1, "{after}");
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        0,
        "the re-elected follower compiled here: {after}"
    );
}

// ---- placement ----

/// `MMRC_LOCAL_COMPILES=0`: with the local slot free, the units a change to gen rebuilds
/// (gen, core_lib, app) go to the peer; only a failure there compiles here.
#[test]
fn local_compiles_0_sends_units_to_the_peer() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    let remote = harness::delta(&after, &before, "remote_compiles");
    let fell_back = harness::delta(&after, &before, "remote_fallbacks");
    assert_eq!(remote + fell_back, 3, "{after}\n{}", c.log());
    assert_eq!(
        harness::compiled_delta(&after, &before),
        fell_back,
        "only what failed there compiled here: {after}"
    );
}

/// `MMRC_LOCAL_COMPILES=0` with a peer that links differently: gen and core_lib go there,
/// app (which links) can't and compiles here at once; the build never waits for the peer.
#[test]
fn local_compiles_0_keeps_what_no_peer_can_take_here() {
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[("MMRC_TEST_LINK_CC", "clang-0")]);
    let c = Client::start(&w, &peer.p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let mut cmd = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let ps = peer.stats();
    assert_eq!(n(&ps, "served_link_jobs"), 0, "{ps}");
    assert!(n(&ps, "served_jobs") >= 1, "{ps}");
}

/// The daemon keeps cargo's jobs at its own slots plus its connected peers' serve slots and a
/// third more of those
/// (1 + 4 + 2 here), and drops the peer's when it goes.
#[test]
fn cargo_jobs_follow_the_farm() {
    let w = PeerWorld::new();
    let mut peer = PeerProcess::start(&w, &[]);
    let c = Client::start(&w, &peer.p, &[]);
    let file = c.dir.join("cargo-jobs.toml");
    let jobs = || {
        let t: toml::Table = toml::from_str(&std::fs::read_to_string(&file).ok()?).ok()?;
        t["build"]["jobs"].as_integer()
    };
    wait_until("jobs = 7", || jobs() == Some(7));
    peer.kill();
    wait_until("jobs = 1", || jobs() == Some(1));
}

/// A `send_to` naming no peer and a bad `MMRC_LOCAL_COMPILES`: the build compiles here,
/// nothing goes to the peer, and each problem is said once.
#[test]
fn unknown_send_to_compiles_here_and_says_so() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let c = Client::start(&w, &p, &[]);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    touch(&ws.join("gen/src/lib.rs"));
    let served = peer.stats.served_jobs.load(Ordering::Relaxed);
    let before = c.stats();
    let mut cmd = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]);
    cmd.env("MMRC_SEND_TO", "nosuch")
        .env("MMRC_LOCAL_COMPILES", "banana");
    let o = ok(&mut cmd, "build");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        0,
        "{after}"
    );
    assert_eq!(peer.stats.served_jobs.load(Ordering::Relaxed), served);
    let stderr = text(&o.stderr);
    let count = |s: &str| stderr.lines().filter(|l| l.contains(s)).count();
    assert_eq!(count("send_to names no peer \"nosuch\""), 1, "{stderr}");
    assert_eq!(count("MMRC_LOCAL_COMPILES=\"banana\""), 1, "{stderr}");
    assert_eq!(count("no chosen peer is connected"), 1, "{stderr}");
}

// ---- placement rules (`mmrc send`) ----

/// `mmrc send <args>` against the client daemon in `dir`: its stdout.
fn send(dir: &Path, args: &[&str]) -> String {
    let mut all = vec!["send"];
    all.extend_from_slice(args);
    text(&ok(&mut rf(dir, &all), "mmrc send").stdout)
}

/// `mmrc send --json`'s `rules`.
fn rules(dir: &Path) -> Value {
    let o = ok(&mut rf(dir, &["send", "--json"]), "mmrc send --json");
    serde_json::from_slice::<Value>(&o.stdout).unwrap()["rules"].clone()
}

/// The notifications a test daemon showed, a line each.
fn notified(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A client whose notifications go to `<root>/notify.log` and whose rules' clock reads
/// `<root>/clock`: those paths and the client.
fn rule_client(w: &PeerWorld, p: &Path) -> (PathBuf, PathBuf, Client) {
    let root = w.client_dir().parent().unwrap().to_path_buf();
    let (log, clock) = (root.join("notify.log"), root.join("clock"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(&clock, now.to_string()).unwrap();
    let c = Client::start(
        w,
        p,
        &[
            ("MMRC_TEST_NOTIFY_LOG", log.as_os_str()),
            ("MMRC_TEST_CLOCK_FILE", clock.as_os_str()),
        ],
    );
    (log, clock, c)
}

/// A rule that leaves this machine out: every unit the peer can take goes there (gen and
/// core_lib), app (which links, and the peer links differently) runs here at once and is
/// counted as staying; this machine stops serving others meanwhile.
#[test]
fn a_rule_without_this_machine_sends_what_the_peer_can_take() {
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[("MMRC_TEST_LINK_CC", "clang-0")]);
    let (_log, _clock, c) = rule_client(&w, &peer.p);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    let said = send(&c.dir, &[PEER_HOST]);
    assert!(
        said.contains(&format!("compiling on {PEER_HOST} only")),
        "{said}"
    );
    assert!(said.contains("takes no work from others"), "{said}");
    let r = rules(&c.dir);
    assert_eq!(r["serving_held"], true, "{r}");
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let ps_before = n(&peer.stats(), "served_jobs");
    ok(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build",
    );
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    assert!(
        n(&peer.stats(), "served_jobs") >= ps_before + 2,
        "{}",
        peer.stats()
    );
    let r = rules(&c.dir);
    let stayed: u64 = (r["stayed"].as_array().unwrap().iter())
        .map(|p| p[1].as_u64().unwrap())
        .sum();
    assert_eq!(stayed, 1, "app stayed: {r}");
    assert_eq!(
        harness::compiled_delta(&after, &before),
        harness::delta(&after, &before, "remote_fallbacks") + 1,
        "only app (and what failed there) compiled here: {after}"
    );
    let shown = send(&c.dir, &[]);
    assert!(shown.contains("ran here anyway: 1"), "{shown}");
}

/// The peer stops: units wait for it rather than compile here; the build is told once and
/// the user is notified once; `mmrc send release` lets that build compile here; the next
/// build waits again, and goes to the peer when it is back.
#[test]
fn units_wait_for_a_stopped_peer_until_released_or_it_returns() {
    let w = PeerWorld::new();
    let mut peer = PeerProcess::start(&w, &[]);
    let (log, _clock, c) = rule_client(&w, &peer.p);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    send(&c.dir, &[PEER_HOST]);
    peer.kill();
    c.wait_for("the peer is gone", || c.peer_field("state") != "connected");
    touch(&ws.join("gen/src/lib.rs"));
    let before = c.stats();
    let start = || {
        c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let build = start();
    let waiting = |c: &Client| rules(&c.dir)["waiting"].as_array().map_or(0, Vec::len);
    c.wait_for("a unit waits for the peer", || waiting(&c) == 1);
    assert_eq!(rules(&c.dir)["waiting"][0]["cause"], "Offline");
    let said = rules(&c.dir);
    assert!(said["machine"]["rule"]["id"].is_u64(), "{said}");
    assert_eq!(said["waiting"][0]["rule"], said["machine"]["rule"]["id"]);
    c.wait_for("the user is notified", || !notified(&log).is_empty());
    let shown = send(&c.dir, &[]);
    assert!(shown.contains("which is offline"), "{shown}");
    let said = send(&c.dir, &["release"]);
    assert!(said.contains("compiles here now"), "{said}{shown}");
    // gen compiles here, and the units after it in the same build, with the peer still gone.
    let told = |stderr: &str| {
        (stderr.lines())
            .filter(|l| l.contains("compiles wait for"))
            .count()
    };
    let o = build.wait_with_output().unwrap();
    let stderr = text(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    assert_eq!(told(&stderr), 1, "{stderr}");
    let released = c.stats();
    assert!(
        harness::compiled_delta(&released, &before) >= 2,
        "{released}"
    );
    assert_eq!(harness::delta(&released, &before, "remote_compiles"), 0);
    // The next build waits again: it goes to the peer once that is back.
    let gen_src = ws.join("gen/src/lib.rs");
    let mut src = std::fs::read_to_string(&gen_src).unwrap();
    src.push_str("\npub fn touched_again() -> u32 { 3 }\n");
    std::fs::write(&gen_src, src).unwrap();
    let build = start();
    c.wait_for("the next build waits", || waiting(&c) == 1);
    let back = w.start_daemon(&peer.p, &[]);
    peer.child = Some(back);
    let o = build.wait_with_output().unwrap();
    let stderr = text(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    assert_eq!(told(&stderr), 1, "{stderr}");
    assert_eq!(run_bin(&hw.target("a"), "app"), APP_OUTPUT_V1);
    let after = c.stats();
    assert!(
        harness::delta(&after, &released, "remote_compiles") >= 1,
        "the build went to the peer: {after}"
    );
    let alerts: Vec<String> = notified(&log)
        .into_iter()
        .filter(|l| l.starts_with("Compiles are waiting"))
        .collect();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
}

/// Units wait under a rule. With sending switched off, the build is told that, not that the
/// peer can't take them; a rule for their folder, set while they wait, is theirs at once.
#[test]
fn waiting_units_name_the_send_switch_and_follow_a_new_folder_rule() {
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[]);
    let (_log, _clock, c) = rule_client(&w, &peer.p);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    send(&c.dir, &[PEER_HOST]);
    ok(
        &mut rf(&c.dir, &["farm", "send", "local", "off", "--yes"]),
        "sending off",
    );
    touch(&ws.join("gen/src/lib.rs"));
    let build = c
        .cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let waiting = || rules(&c.dir)["waiting"].as_array().map_or(0, Vec::len);
    c.wait_for("a unit waits", || waiting() == 1);
    c.wait_for("its cause is known", || {
        !rules(&c.dir)["waiting"][0]["cause"].is_null()
    });
    let cause = rules(&c.dir)["waiting"][0]["cause"].clone();
    let dir = ws.to_str().unwrap();
    send(&c.dir, &["here", "--dir", dir]);
    c.wait_for("no unit waits", || waiting() == 0);
    let o = build.wait_with_output().unwrap();
    let stderr = text(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    assert_eq!(cause, "SendOff", "{stderr}");
    assert!(stderr.contains("sending work is switched off"), "{stderr}");
}

/// A rule for an hour: this machine stops serving; once the (injected) clock passes its
/// end, the rule is gone, serving is back, and the user is told once.
#[test]
fn a_rule_ends_on_time_and_serving_resumes() {
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[]);
    let (log, clock, c) = rule_client(&w, &peer.p);
    send(&c.dir, &[PEER_HOST, "--for", "1h"]);
    let r = rules(&c.dir);
    assert!(r["machine"]["rule"]["until"].is_u64(), "{r}");
    assert_eq!(r["serving_held"], true, "{r}");
    let now: u64 = std::fs::read_to_string(&clock)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::fs::write(&clock, (now + 3700).to_string()).unwrap();
    c.wait_for("the rule ended", || rules(&c.dir)["machine"].is_null());
    let r = rules(&c.dir);
    assert_eq!(r["serving_held"], false, "{r}");
    c.wait_for("the user is told", || {
        notified(&log)
            .iter()
            .any(|l| l.starts_with("Placement rule ended"))
    });
    let ended = notified(&log)
        .iter()
        .filter(|l| l.starts_with("Placement rule ended"))
        .count();
    assert_eq!(ended, 1);
    assert!(send(&c.dir, &[]).contains("automatic (no rule)"));
}

/// A directory's rule wins over this machine's, the deepest directory's over a shallower
/// one's, and a build's variables over both.
#[test]
fn a_folder_rule_wins_and_the_build_wins_over_it() {
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    let (_log, _clock, c) = rule_client(&w, &p);
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    c.warm_fixture(&ws, &hw.target("a"));
    send(&c.dir, &[PEER_HOST]);
    let root = ws.parent().unwrap().to_str().unwrap().to_string();
    send(&c.dir, &[PEER_HOST, "--dir", &root]);
    send(&c.dir, &["here", "--dir", ws.to_str().unwrap()]);
    let r = rules(&c.dir);
    assert_eq!(r["dirs"].as_array().unwrap().len(), 2, "{r}");
    touch(&ws.join("gen/src/lib.rs"));
    let served = peer.stats.served_jobs.load(Ordering::Relaxed);
    ok(
        &mut c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]),
        "build here",
    );
    assert_eq!(
        peer.stats.served_jobs.load(Ordering::Relaxed),
        served,
        "the folder's rule kept it here"
    );
    let gen_src = ws.join("gen/src/lib.rs");
    let mut src = std::fs::read_to_string(&gen_src).unwrap();
    src.push_str("\npub fn touched_again() -> u32 { 3 }\n");
    std::fs::write(&gen_src, src).unwrap();
    let mut cmd = c.cargo(&ws, &hw.target("a"), &["build", "-p", "app", "-j4"]);
    cmd.env("MMRC_SEND_TO", PEER_HOST)
        .env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build sent by its variables");
    assert!(peer.stats.served_jobs.load(Ordering::Relaxed) > served);
    assert!(send(&c.dir, &["auto", "--all"]).contains("compiles go anywhere again"));
    assert!(rules(&c.dir)["dirs"].as_array().unwrap().is_empty());
}

/// A rule kept for a machine that has left the farm shows it as gone, and the user is told
/// once that every machine the rule chose is gone.
#[test]
fn a_machine_gone_from_the_farm_shows_as_gone() {
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let dir = w.client_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("placement.json"),
        r#"{"machine":{"choice":{"selected":{"machines":[{"id":"00ff","name":"old-box"}],
            "here":false}},"until":null,"keep_serving":true,"set_at":1,"id":1},"last_id":1}"#,
    )
    .unwrap();
    let (log, _clock, c) = rule_client(&w, &p);
    let r = rules(&c.dir);
    assert_eq!(r["machine"]["gone"][0], "old-box", "{r}");
    assert!(send(&c.dir, &[]).contains("gone from the farm: old-box"));
    c.wait_for("the user is told", || {
        notified(&log).iter().any(|l| l.contains("left the farm"))
    });
}

// ---- a peer of another host ----

/// The other of `aarch64` and `x86_64` in the place of `host`'s architecture.
#[cfg(unix)]
fn other_arch(host: &str) -> String {
    let (arch, rest) = host.split_once('-').unwrap();
    let other = if arch == "x86_64" {
        "aarch64"
    } else {
        "x86_64"
    };
    format!("{other}-{rest}")
}

/// A client whose rustc is a rustup toolchain (a clone of the real one), and a peer process
/// whose host is another architecture (or the host [`CrossHost::start_as`] names): its mmrc
/// says so (`MMRC_TEST_HOST_TRIPLE`), and its rustup toolchain of the same release is a clone
/// whose `rustc -vV` says so too (the clone's real rustc runs as `rustc-real`, compiling for
/// the client's host with the `--target` the peer adds). Without `std_there` the peer's
/// toolchain lacks the client host's std, which the peer's fake `rustup target add` adds.
#[cfg(unix)]
struct CrossHost {
    c: Client,
    peer: PeerProcess,
    fakes: Fakes,
    host: String,
    rustup: PathBuf,
    rustc: PathBuf,
    _w: PeerWorld,
}

#[cfg(unix)]
impl CrossHost {
    fn start(peer_extra_toml: &str, std_there: bool) -> CrossHost {
        CrossHost::start_as(peer_extra_toml, std_there, None, &[])
    }

    /// [`CrossHost::start`] with a peer of host `peer_host` (else the other architecture) and
    /// `peer_env` added to its environment. The peer's fake rustup installs this machine's
    /// toolchain (`<release>-<host>`) as a clone of it.
    fn start_as(
        peer_extra_toml: &str,
        std_there: bool,
        peer_host: Option<&str>,
        peer_env: &[(&str, &str)],
    ) -> CrossHost {
        let w = PeerWorld::new();
        let root = w.root.path().to_path_buf();
        let (release, host) = release_and_host();
        let other = peer_host.map_or_else(|| other_arch(&host), str::to_string);
        let rustup = root.join("rustup");
        let sysroot = rustup.join("toolchains").join(format!("{release}-{host}"));
        clone_sysroot(&sysroot);

        let p = w.peer(PEER_HOST, &format!("{}{peer_extra_toml}", peer_toml(4)));
        let peer_rustup = p.join("home/.rustup");
        let theirs = peer_rustup
            .join("toolchains")
            .join(format!("{release}-{other}"));
        clone_sysroot(&theirs);
        let components = theirs.join("lib/rustlib/components");
        if let Ok(list) = std::fs::read_to_string(&components) {
            std::fs::remove_file(&components).unwrap();
            let theirs_list = list.replace(&format!("-{host}"), &format!("-{other}"));
            std::fs::write(&components, theirs_list).unwrap();
        }
        std::fs::rename(theirs.join("bin/rustc"), theirs.join("bin/rustc-real")).unwrap();
        write_script(
            &theirs.join("bin/rustc"),
            &format!(
                "#!/bin/sh\nd=${{0%/*}}\n\
                 if [ \"$1\" = -vV ]; then\n\
                 \"$d/rustc-real\" \"$@\" | while IFS= read -r l; do\n\
                 case $l in \"host: \"*) echo 'host: {other}' ;; *) printf '%s\\n' \"$l\" ;; esac\n\
                 done\nelse\nexec \"$d/rustc-real\" \"$@\"\nfi\n"
            ),
        );
        std::fs::create_dir_all(theirs.join("lib/rustlib").join(&other).join("lib")).unwrap();
        let fakes = Fakes::new(&root.join("pf"), &theirs, Path::new(BIN));
        if !std_there {
            std::fs::create_dir_all(fakes.dir.join("targets")).unwrap();
            std::fs::rename(
                theirs.join("lib/rustlib").join(&host),
                fakes.dir.join("targets").join(&host),
            )
            .unwrap();
        }
        fakes.install_rustup(&p.join("home"));
        clone_sysroot(&fakes.dir.join(format!("toolchain-{release}-{host}")));
        let empty_brew = root.join("empty-brew");
        std::fs::create_dir_all(&empty_brew).unwrap();
        let path = format!("{}:/usr/bin:/bin", fakes.dir.display());
        let shell = fakes.login_shell();
        let mut env = vec![
            ("HOMEBREW_PREFIX", empty_brew.to_str().unwrap()),
            ("RUSTUP_HOME", peer_rustup.to_str().unwrap()),
            ("PATH", &path),
            ("SHELL", shell.to_str().unwrap()),
            ("MMRC_TEST_HOST_TRIPLE", &other),
            ("MMRC_TEST_RUNS", ""),
        ];
        env.retain(|(k, _)| !peer_env.iter().any(|(e, _)| e == k));
        env.extend_from_slice(peer_env);
        let child = w.start_daemon(&p, &env);
        let peer = PeerProcess {
            child: Some(child),
            p: p.clone(),
        };
        let c = Client::start(&w, &p, &[("RUSTUP_HOME", rustup.as_os_str())]);
        CrossHost {
            c,
            peer,
            fakes,
            host,
            rustup,
            rustc: sysroot.join("bin/rustc"),
            _w: w,
        }
    }

    /// `cargo <args>` through the client, with the client's rustup toolchain.
    fn cargo(&self, ws: &Path, target: &Path, args: &[&str]) -> Command {
        let mut cmd = self.c.cargo(ws, target, args);
        cmd.env("RUSTC", &self.rustc)
            .env("RUSTUP_HOME", &self.rustup);
        cmd
    }

    /// The targets status says the peer has ready.
    fn targets(&self) -> Vec<String> {
        let p = self.c.peer().expect("status");
        (p["targets"].as_array().cloned().unwrap_or_default().iter())
            .filter_map(|t| t.as_str().map(str::to_string))
            .collect()
    }

    /// The peer's `rustup target add` calls.
    fn target_adds(&self) -> Vec<String> {
        (self.fakes.calls().into_iter())
            .filter(|c| c.starts_with("rustup target add"))
            .collect()
    }
}

/// A unit that links nothing (gen's rlib) compiles on a peer of another architecture with the
/// same rustc and the std of this host, byte for byte as here; what links (app, gen's build
/// script) and what loads a proc-macro (core_lib) compile here.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn cross_host_peer_compiles_what_links_nothing() {
    let x = CrossHost::start("accept_toolchain_installs = true\n", true);
    let c = &x.c;
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = hw.target("a");
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j1"]),
        "warm-up build",
    );
    c.wait_for("the peer has this host's std", || {
        c.peer_field("toolchain") == "ready"
    });
    assert_eq!(x.targets(), vec![x.host.clone()]);
    let local = gen_outputs(&target);
    assert_eq!(
        local.len(),
        3,
        "{:?}",
        local.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );

    ok(&mut rf(&c.dir, &["clean"]), "mmrc clean");
    // Newer, the same bytes: cargo compiles gen, core_lib and app again, nothing stored to hit.
    std::fs::File::options()
        .write(true)
        .open(ws.join("gen/src/lib.rs"))
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    let before = c.stats();
    let parked = Parked::start(c, &hw.root);
    let build = spawn(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_remote(n(&before, "remote_compiles") + 1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target, "app"), APP_OUTPUT_V1);
    let after = c.stats();
    assert_eq!(
        harness::delta(&after, &before, "remote_compiles"),
        1,
        "{after}"
    );
    assert_eq!(
        harness::delta(&after, &before, "remote_fallbacks"),
        0,
        "{after}"
    );
    let ps = x.peer.stats();
    assert_eq!(n(&ps, "served_jobs"), 1, "{ps}");
    assert_eq!(n(&ps, "served_link_jobs"), 0, "{ps}");
    assert_same_outputs(&local, &gen_outputs(&target));
    assert!(x.target_adds().is_empty(), "{:?}", x.fakes.calls());
}

/// A peer of another architecture without this host's std adds it when asked (it accepts
/// installs), and takes no unit until it has it.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn cross_host_peer_adds_the_std_before_it_takes_units() {
    let x = CrossHost::start("accept_toolchain_installs = true\n", false);
    let c = &x.c;
    let hold = x.fakes.dir.join("target-add.hold");
    std::fs::write(&hold, "").unwrap();
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = hw.target("a");
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "first build",
    );
    let started = x.fakes.dir.join("target-add.started");
    c.wait_for("the peer adds the std", || started.exists());
    assert_eq!(c.peer_field("toolchain"), "syncing");
    // While it adds it, units compile here.
    touch(&ws.join("gen/src/lib.rs"));
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build while the peer adds the std",
    );
    assert_eq!(c.stat("remote_compiles"), 0, "{}", c.stats());
    assert_eq!(n(&x.peer.stats(), "served_jobs"), 0);
    assert!(x.targets().is_empty(), "{:?}", x.targets());

    std::fs::write(x.fakes.dir.join("target-add.go"), "").unwrap();
    c.wait_for("the peer has this host's std", || {
        c.peer_field("toolchain") == "ready"
    });
    assert_eq!(x.targets(), vec![x.host.clone()]);
    let adds = x.target_adds();
    assert_eq!(adds.len(), 1, "{:?}", x.fakes.calls());
    assert!(
        adds[0].starts_with("rustup target add --toolchain "),
        "{adds:?}"
    );
    assert!(adds[0].ends_with(&format!(" {}", x.host)), "{adds:?}");

    let lib = ws.join("gen/src/lib.rs");
    let mut src = std::fs::read_to_string(&lib).unwrap();
    src.push_str("\npub fn touched_again() -> u32 { 3 }\n");
    std::fs::write(&lib, src).unwrap();
    let parked = Parked::start(c, &hw.root);
    let build = spawn(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build",
    );
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target, "app"), APP_OUTPUT_V1);
    assert_eq!(n(&x.peer.stats(), "served_link_jobs"), 0);
}

/// A peer of another architecture without this host's std that accepts no installs is never
/// asked to add it, takes no unit, and status says why.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn cross_host_peer_without_consent_takes_nothing() {
    let x = CrossHost::start("accept_toolchain_installs = false\n", false);
    let c = &x.c;
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = hw.target("a");
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "first build",
    );
    c.wait_for("status says the peer installs nothing", || {
        c.peer_field("toolchain")
            .contains("does not install toolchains")
    });
    touch(&ws.join("gen/src/lib.rs"));
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "second build",
    );
    assert_eq!(run_bin(&target, "app"), APP_OUTPUT_V1);
    assert_eq!(c.stat("remote_compiles"), 0, "{}", c.stats());
    assert_eq!(n(&x.peer.stats(), "served_jobs"), 0);
    assert!(x.targets().is_empty(), "{:?}", x.targets());
    let why = c.peer_field("toolchain");
    assert!(why.contains(&x.host), "{why}");
    assert!(x.target_adds().is_empty(), "{:?}", x.fakes.calls());
}

/// A build with `--target` (this host's, the one std the test sysroot has) sends its units
/// that link nothing to a peer of another architecture as well.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn cross_host_peer_takes_units_of_a_target_build() {
    let x = CrossHost::start("accept_toolchain_installs = true\n", true);
    let c = &x.c;
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = hw.target("a");
    let triple = x.host.as_str();
    ok(
        &mut x.cargo(
            &ws,
            &target,
            &["build", "-p", "app", "-j1", "--target", triple],
        ),
        "warm-up build",
    );
    c.wait_for("the peer has this host's std", || {
        c.peer_field("toolchain") == "ready"
    });
    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(c, &hw.root);
    let build = spawn(
        &mut x.cargo(
            &ws,
            &target,
            &["build", "-p", "app", "-j4", "--target", triple],
        ),
        "build",
    );
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target.join(triple), "app"), APP_OUTPUT_V1);
    assert_eq!(c.stat("remote_compiles"), 1, "{}", c.stats());
    assert_eq!(n(&x.peer.stats(), "served_link_jobs"), 0);
}

/// A peer that runs this host's programs emulated (`MMRC_TEST_RUNS`) installs this machine's
/// toolchain side by side when asked (`--force-non-host`), and then takes every unit with it:
/// those that load a proc-macro (core_lib) and those that link (app), as a peer of this host.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn emulating_peer_takes_proc_macro_users_and_linking_units() {
    let (_, host) = release_and_host();
    let x = CrossHost::start_as(
        "accept_toolchain_installs = true\n",
        true,
        None,
        &[("MMRC_TEST_RUNS", &host)],
    );
    let c = &x.c;
    let hw = harness::World::new();
    let ws = hw.checkout("ws");
    let target = hw.target("a");
    ok(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j1"]),
        "warm-up build",
    );
    c.wait_for("the peer installed this host's toolchain", || {
        c.peer_field("toolchain") == "ready"
    });
    let installs: Vec<String> = (x.fakes.calls().into_iter())
        .filter(|c| c.starts_with("rustup toolchain install "))
        .collect();
    assert_eq!(installs.len(), 1, "{:?}", x.fakes.calls());
    assert!(
        installs[0].contains(&format!("-{host} ")) && installs[0].contains("--force-non-host"),
        "{installs:?}"
    );
    assert!(
        c.peer_field("crossing").starts_with("every compile"),
        "{}",
        c.peer_field("crossing")
    );

    touch(&ws.join("gen/src/lib.rs"));
    let parked = Parked::start(c, &hw.root);
    let build = spawn(
        &mut x.cargo(&ws, &target, &["build", "-p", "app", "-j4"]),
        "build",
    );
    // gen, core_lib (which loads the proc-macro) and app (which links): all three there.
    c.wait_remote(3);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target, "app"), APP_OUTPUT_V1);
    let ps = x.peer.stats();
    assert_eq!(n(&ps, "served_jobs"), 3, "{ps}");
    assert_eq!(n(&ps, "served_link_jobs"), 1, "{ps}");
    assert_eq!(c.stat("remote_fallbacks"), 0, "{}", c.stats());
}

/// A one-crate workspace `<root>/<name>` that is a binary printing `<name>`.
#[cfg(unix)]
fn solo_bin(root: &Path, name: &str) -> PathBuf {
    let ws = solo(root, name);
    let manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        manifest.replace("[lib]\ndoctest = false\n", ""),
    )
    .unwrap();
    std::fs::remove_file(ws.join("src/lib.rs")).unwrap();
    std::fs::write(
        ws.join("src/main.rs"),
        format!("fn main() {{ println!(\"{name}\"); }}\n"),
    )
    .unwrap();
    ws
}

/// A binary that loads no proc-macro links on a Mac of the other architecture that links
/// alike, with that Mac's own toolchain and this target's std. Elsewhere a binary links only
/// on a peer of this host: none goes to the other architecture.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn cross_arch_peer_links_only_apple_targets() {
    let x = CrossHost::start("accept_toolchain_installs = true\n", true);
    let c = &x.c;
    let hw = harness::World::new();
    let ws = solo_bin(&hw.root, "hello");
    let target = hw.target("a");
    ok(
        &mut x.cargo(&ws, &target, &["build", "-j1"]),
        "warm-up build",
    );
    let main = ws.join("src/main.rs");
    let changed = |v: u32| {
        std::fs::write(&main, format!("fn main() {{ println!(\"hello {v}\"); }}\n")).unwrap();
    };
    if !x.host.ends_with("-apple-darwin") {
        changed(2);
        ok(&mut x.cargo(&ws, &target, &["build", "-j4"]), "build");
        assert_eq!(n(&x.peer.stats(), "served_jobs"), 0);
        assert!(
            c.peer_field("crossing")
                .contains("units that load no proc-macro"),
            "{}",
            c.peer_field("crossing")
        );
        return;
    }
    c.wait_for("the peer has this host's std", || {
        c.peer_field("toolchain") == "ready"
    });
    changed(2);
    let parked = Parked::start(c, &hw.root);
    let build = spawn(&mut x.cargo(&ws, &target, &["build", "-j4"]), "build");
    c.wait_remote(1);
    parked.release();
    harness::check(build.wait(), "build");
    assert_eq!(run_bin(&target, "hello"), "hello 2\n");
    let ps = x.peer.stats();
    assert_eq!(n(&ps, "served_link_jobs"), 1, "{ps}");
    assert_eq!(c.stat("remote_fallbacks"), 0, "{}", c.stats());
}

/// The dir [`outside_dep_ws`]'s dependency is in: a registry source dir of the `CARGO_HOME`
/// `<root>/cargo-home`.
#[cfg(unix)]
fn outside_dep(root: &Path) -> PathBuf {
    root.join("cargo-home/registry/src/index/dep-0.1.0")
}

/// A workspace `<root>/ws-out` whose one member (`top`) depends on `dep`, a crate outside the
/// workspace where a registry's are ([`outside_dep`]): cargo names `dep`'s crate root by its
/// absolute path.
#[cfg(unix)]
fn outside_dep_ws(root: &Path) -> PathBuf {
    let dep = outside_dep(root);
    std::fs::create_dir_all(dep.join("src")).unwrap();
    std::fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\n\
         doctest = false\n",
    )
    .unwrap();
    std::fs::write(dep.join("src/lib.rs"), "pub fn dep() -> u32 { 7 }\n").unwrap();
    let ws = root.join("ws-out");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\n\
         doctest = false\n\n[dependencies]\ndep = { path = \"../cargo-home/registry/src/index/\
         dep-0.1.0\" }\n\n[workspace]\n\n[profile.dev]\nincremental = false\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn top() -> u32 { dep::dep() }\n",
    )
    .unwrap();
    ws
}

/// A peer that says it is Windows takes this Unix machine's units only where both write the
/// same: a dependency outside the workspace (an absolute crate root) without debuginfo code
/// (`cargo check`). The member's units, and code with debuginfo (`cargo build`), stay here;
/// status says what it takes.
// Unix only: shell-script fake rustup and toolchain.
#[cfg(unix)]
#[test]
fn windows_peer_takes_only_what_writes_alike() {
    let (_, host) = release_and_host();
    let win = format!(
        "{}-pc-windows-msvc",
        other_arch(&host).split('-').next().unwrap()
    );
    let x = CrossHost::start_as("accept_toolchain_installs = true\n", true, Some(&win), &[]);
    let c = &x.c;
    let hw = harness::World::new();
    let ws = outside_dep_ws(&hw.root);
    // Cargo takes what is under `CARGO_HOME`'s registry for unchanging: each step builds in a
    // target dir of its own.
    let cargo = |target: &str, args: &[&str]| {
        let mut cmd = x.cargo(&ws, &hw.target(target), args);
        cmd.env("CARGO_HOME", hw.root.join("cargo-home"));
        cmd
    };
    ok(&mut cargo("a", &["check", "-j1"]), "warm-up check");
    c.wait_for("the peer has this host's std", || {
        c.peer_field("toolchain") == "ready"
    });
    let crossing = c.peer_field("crossing");
    assert!(crossing.contains("outside the workspace"), "{crossing}");

    ok(&mut rf(&c.dir, &["clean"]), "mmrc clean");
    let parked = Parked::start(c, &hw.root);
    let check = spawn(&mut cargo("b", &["check", "-j4"]), "check");
    c.wait_remote(1);
    parked.release();
    harness::check(check.wait(), "check");
    assert_eq!(n(&x.peer.stats(), "served_jobs"), 1);

    ok(&mut cargo("c", &["build", "-j4"]), "build");
    assert_eq!(
        n(&x.peer.stats(), "served_jobs"),
        1,
        "nothing of the build went there"
    );
    assert_eq!(c.stat("remote_fallbacks"), 0, "{}", c.stats());
}

/// A one-crate workspace `<root>/<name>` whose rlib holds `bytes` bytes of data (an assembler
/// fill: nothing of it in the metadata, and a compile well under a second), its one output
/// of that size (no debuginfo, so no object files beside it).
fn big_output_crate(root: &Path, name: &str, bytes: u64) -> PathBuf {
    let ws = solo(root, name);
    let manifest = std::fs::read_to_string(ws.join("Cargo.toml")).unwrap();
    std::fs::write(ws.join("Cargo.toml"), format!("{manifest}debug = 0\n")).unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        format!(
            "std::arch::global_asm!(\".data\", \".p2align 4\", \".fill {bytes}, 1, 7\", \
             \".text\");\npub fn {name}() -> u32 {{ 7 }}\n"
        ),
    )
    .unwrap();
    ws
}

/// The milliseconds a phase line gives for `name` (`<name> 12.3ms`).
fn phase_ms(line: &str, name: &str) -> f64 {
    let at = line
        .find(&format!("{name} "))
        .unwrap_or_else(|| panic!("no {name} in {line}"));
    let rest = &line[at + name.len() + 1..];
    let end = rest
        .find("ms")
        .unwrap_or_else(|| panic!("no ms after {name}"));
    rest[..end].parse().unwrap()
}

/// The first line of `log` that contains `needle`.
fn line_with(log: &str, needle: &str) -> Option<String> {
    log.lines().find(|l| l.contains(needle)).map(str::to_string)
}

/// Bench: one unit whose rlib is 200 MB, compiled on a peer daemon process over loopback TLS.
/// Prints both sides' phases, the job's overhead beyond its compile, and MB/s per phase.
#[test]
#[ignore]
fn transfer_bench_large_output() {
    const BYTES: u64 = 200_000_000;
    let w = PeerWorld::new();
    let peer = PeerProcess::start(&w, &[("MMRC_LOG", "mmrc=debug")]);
    let c = Client::start(&w, &peer.p, &[("MMRC_LOG", OsStr::new("mmrc=debug"))]);
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    let ws = big_output_crate(&hw.root, "big", BYTES);
    let parked = Parked::start(&c, &hw.root);
    let began = Instant::now();
    ok(
        &mut c.cargo(&ws, &hw.target("big"), &["build", "-j1"]),
        "build",
    );
    let wall = began.elapsed();
    parked.release();
    assert_eq!(c.stat("remote_compiles"), 1, "{}\n{}", c.stats(), c.log());
    let mut client = None;
    c.wait_for("the client's phase line", || {
        client = line_with(&c.log(), " client (big on ");
        client.is_some()
    });
    let client = client.unwrap();
    let id = client
        .split("job ")
        .nth(1)
        .and_then(|r| r.split(' ').next())
        .unwrap()
        .to_string();
    let peer_log = || {
        let mut all = String::new();
        for e in std::fs::read_dir(peer.p.join("state/logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            all.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
        all
    };
    let mut server = None;
    wait_until("the peer's phase line", || {
        server = line_with(&peer_log(), &format!("job {id} server"));
        server.is_some()
    });
    let server = server.unwrap();
    let get = |name: &str| phase_ms(&client, name);
    let srv = |name: &str| phase_ms(&server, name);
    let compile = srv("compile");
    let job = get("prepare")
        + get("open")
        + get("ship")
        + get("wait")
        + get("receive")
        + get("store")
        + get("restore");
    let mbs = |ms: f64| BYTES as f64 / 1e6 / (ms / 1e3);
    eprintln!("CLIENT {client}");
    eprintln!("SERVER {server}");
    eprintln!(
        "200 MB job: cargo build {:.0}ms, job {job:.0}ms, compile {compile:.0}ms, overhead \
         {:.0}ms",
        wall.as_secs_f64() * 1e3,
        job - compile
    );
    eprintln!(
        "MB/s: peer read outputs {:.0}, peer send {:.0}, client receive {:.0}, client store \
         {:.0}, client restore {:.0}, end to end after compile {:.0}",
        mbs(srv("read outputs")),
        mbs(srv("send")),
        mbs(get("receive")),
        mbs(get("store")),
        mbs(get("restore")),
        mbs(job - compile),
    );
}

/// The client daemon in this process (`cores = 1`), serving its socket, in one farm with a
/// peer it has met. The world ends it.
struct ClientInProcess {
    d: mmrc::daemon::server::Daemon,
    dir: PathBuf,
}

impl ClientInProcess {
    fn start(w: &PeerWorld) -> ClientInProcess {
        let dir = w.client_dir();
        let paths = mmrc::config::Paths {
            socket: dir.join("daemon.sock"),
            config_file: dir.join("none.toml"),
            dir: dir.clone(),
        };
        let mut cfg = Config {
            cores: Some(1),
            min_free_bytes: Some(0),
            ..Config::default()
        };
        common::inproc::isolate(&mut cfg, &paths);
        let d = mmrc::daemon::server::Daemon::new(&paths, cfg, w.client_options());
        let listener = mmrc::sys::net::UnixListener::bind(&paths.socket).unwrap();
        w.serve(d.clone(), listener);
        ClientInProcess { d, dir }
    }

    fn state(&self) -> &Arc<State> {
        self.d.state()
    }

    /// `peers[0]` of `mmrc status --json`, field `name`.
    fn peer_field(&self, name: &str) -> String {
        status_json(&self.dir)
            .and_then(|s| s["peers"][0][name].as_str().map(str::to_string))
            .unwrap_or_default()
    }
}

/// Bytes written and hashed by the open stores of `st`.
fn bytes_moved(st: &State) -> (u64, u64) {
    (st.stores.open_stores().iter())
        .map(|s| s.bytes_moved())
        .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
}

/// A remote output's bytes are written at most once and hashed once on each side: the peer
/// stores what rustc wrote (a clone, or one copy) and hashes it once; the client writes what
/// it pulls, hashes it once, and stores the output it restored as that blob. On a filesystem
/// without clones (NTFS) the client's store copies the output: twice on the client.
#[test]
fn a_remote_output_is_written_and_hashed_once_per_side() {
    const BYTES: u64 = 40 << 20;
    const SLACK: u64 = 1 << 20;
    let w = PeerWorld::new();
    let (p, peer) = peer_in_process(&w, 4, |_| {});
    w.meet(&p);
    let c = ClientInProcess::start(&w);
    let hw = harness::World::new();
    let warm = solo(&hw.root, "warm");
    let warm_up = || {
        ok(
            &mut cargo(&warm, &hw.target("warm"), &c.dir, &["build", "-j1"]),
            "warm-up build",
        )
    };
    warm_up();
    // A session that moves to a better way loses the question: another compile asks again.
    let mut again = 0;
    wait_until("the peer has the toolchain", || {
        let known = c.peer_field("toolchain");
        if known == "not checked yet" {
            again += 1;
            let src = format!("pub fn warm() -> u32 {{ {again} }}\n");
            std::fs::write(warm.join("src/lib.rs"), src).unwrap();
            warm_up();
        }
        known == "ready"
    });
    let (client0, peer0) = (bytes_moved(c.state()), bytes_moved(&peer));
    let ws = big_output_crate(&hw.root, "big", BYTES);
    let mut cmd = cargo(&ws, &hw.target("big"), &c.dir, &["build", "-j1"]);
    cmd.env("MMRC_LOCAL_COMPILES", "0");
    ok(&mut cmd, "build");
    let stats = &c.state().stats;
    assert_eq!(stats.remote_compiles.load(Ordering::Relaxed), 1);
    let (client1, peer1) = (bytes_moved(c.state()), bytes_moved(&peer));
    let client = (client1.0 - client0.0, client1.1 - client0.1);
    let served = (peer1.0 - peer0.0, peer1.1 - peer0.1);
    let probe = c.dir.join("clone-probe");
    std::fs::write(&probe, b"x").unwrap();
    let times = match mmrc::fsutil::clone_file_raw(&probe, &with_suffix(&probe, ".clone")) {
        Ok(()) => 1,
        Err(_) => 2,
    };
    assert!(
        (BYTES..=times * BYTES + SLACK).contains(&client.0),
        "client wrote {}",
        client.0
    );
    assert!(
        client.1 <= times * BYTES + SLACK,
        "client hashed {}",
        client.1
    );
    assert!(served.0 <= BYTES + SLACK, "peer wrote {}", served.0);
    assert!(
        (BYTES..=BYTES + SLACK).contains(&served.1),
        "peer hashed {}",
        served.1
    );
}

/// A request whose hello came before a drain began, and whose unit it then leads, is handed
/// back (`GiveUp(Restarting)`): a capped one (`MMRC_LOCAL_COMPILES=1`) with a peer that could
/// take it neither takes a local token nor goes to the peer.
#[test]
fn draining_daemon_places_no_new_leader() {
    use common::inproc::{self, Harness};
    use mmrc::protocol::{ClientMsg, GiveUpReason, ServerMsg, read_frame, write_frame};
    let w = PeerWorld::new();
    let (p, _peer) = peer_in_process(&w, 4, |_| {});
    let cfg = Config {
        cores: Some(4),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let client = w.client_dir();
    let h = Harness::start_seeded(
        cfg,
        |dir| {
            for f in ["identity.key", "farm.json"] {
                std::fs::copy(client.join(f), dir.join(f)).unwrap();
            }
            PeerWorld::introduce(
                dir,
                &PeerWorld::key_of(&p.join("state")),
                PeerWorld::address(&p.join("state")),
            );
        },
        |_| {},
    );
    wait_until("the client is connected with a Load", || {
        h.state
            .peers
            .connected()
            .first()
            .is_some_and(|p| p.load().is_some())
    });
    let t = h.target("t");
    let mut env = inproc::env_for(&t);
    env.push((mmrc::placement::LOCAL_ENV.into(), "1".into()));
    let req = inproc::request(&h.ws, inproc::lib_args(&t, "foo"), env);
    // In its hello when the drain begins.
    let mut s = inproc::dial(&h.state.paths.socket);
    assert!(h.state.end(mmrc::daemon::state::End::Drain));
    wait_until("draining", || h.state.draining());
    write_frame(&mut s, &ClientMsg::Request(req)).unwrap();
    let got = loop {
        match read_frame::<_, ServerMsg>(&mut s).unwrap() {
            ServerMsg::Heartbeat | ServerMsg::Notice(_) => continue,
            m => break m,
        }
    };
    assert_eq!(got, ServerMsg::GiveUp(GiveUpReason::Restarting));
    assert_eq!(h.state.admission.local_in_use(), 0);
    assert_eq!(h.stat("remote_compiles"), 0);
}

/// Three machines, no slot free here: a unit that would be done much sooner on the fast peer,
/// whose one slot is taken, waits for that slot, though the slow peer has room, and says so.
#[test]
fn a_unit_waits_for_the_fast_peer_rather_than_take_the_slow_one() {
    use common::inproc::{self, Harness};
    use mmrc::daemon::memory::UnitClass;
    use mmrc::daemon::slots::BuildId;
    use mmrc::remote::peers::JobSample;
    let w = PeerWorld::new();
    let peers: Vec<(PathBuf, Arc<State>)> = (["fast", "slow"].iter())
        .map(|name| {
            let p = w.peer(name, "cores = 1\nserve_slots = 1\nmin_free_bytes = 0\n");
            let cfg = Config {
                cores: Some(1),
                serve_slots: Some(1),
                min_free_bytes: Some(0),
                ..Config::default()
            };
            let st = w.start_in_process(&p, cfg, |_| {});
            (p, st)
        })
        .collect();
    let (fast, slow) = (&peers[0].1, &peers[1].1);
    let client = w.client_dir();
    let h = Harness::start_seeded(
        inproc::cfg(1),
        |dir| {
            for f in ["identity.key", "farm.json"] {
                std::fs::copy(client.join(f), dir.join(f)).unwrap();
            }
            for (p, _) in &peers {
                let at = p.join("state");
                PeerWorld::introduce(dir, &PeerWorld::key_of(&at), PeerWorld::address(&at));
            }
        },
        |_| {},
    );
    let connected = || h.state.peers.connected();
    wait_until("both peers are connected with a Load", || {
        connected().iter().filter(|p| p.load().is_some()).count() == 2
    });
    // Compiled here first, which asks both peers about the toolchain.
    let t = h.target("t");
    let lib = h.ws.join("src/lib.rs");
    let mut edit = 0;
    let mut write = || {
        edit += 1;
        std::fs::write(&lib, format!("pub fn answer() -> u32 {{ {edit} }}\n")).unwrap();
    };
    write();
    let req = inproc::unit(&h, &t);
    let mut c = h.connect(req.clone());
    assert_eq!(inproc::lead(&mut c, &req).code, 0);
    drop(c);
    wait_until("both peers have the toolchain", || {
        let ready = |p: &mmrc::protocol::PeerStatus| p.toolchain == "ready";
        h.state.peers.status().iter().filter(|p| ready(p)).count() == 2
    });
    // It takes 40 s here, 8 s on the fast peer, and 36 s on the slow one, which would do.
    let os: Vec<std::ffi::OsString> = req.args.iter().map(Into::into).collect();
    let mmrc::args::Parsed::Args(args) = mmrc::args::parse(&os, &h.ws) else {
        panic!("not a compile: {os:?}");
    };
    let class = UnitClass::of(&args, &req.env);
    for _ in 0..40 {
        (h.state.compile_times).record(&class, Duration::from_secs(40));
    }
    for p in connected() {
        let there = if p.host() == "fast" { 0.2 } else { 0.9 };
        let sample = JobSample {
            overhead: Duration::from_millis(100),
            bytes: 10,
            compile: Duration::from_secs_f64(40.0 * there),
            here: Some(Duration::from_secs(40)),
            ..JobSample::default()
        };
        p.record_job(sample, None);
    }
    let me = BuildId {
        cargo_pid: std::process::id(),
        target_dir: h.target("other"),
    };
    let take = |st: &State| {
        let mut got = None;
        wait_until("a slot to hold", || {
            got = st.admission.try_acquire_for(Kind::Local, &me, 1);
            got.is_some()
        });
        got
    };
    let (_here, there) = (take(&h.state), take(fast));
    wait_until("the fast peer says it is full", || {
        (connected().iter()).any(|p| p.host() == "fast" && p.free_slots() == 0)
    });
    write();
    let _c = h.connect(inproc::unit(&h, &t));
    wait_until("the unit waits for the fast peer", || {
        assert_eq!(h.stat("remote_compiles"), 0, "it went to the slow peer");
        let s = serde_json::to_string(&h.status()).unwrap();
        s.contains("slow has room, but fast would finish it sooner")
    });
    let served = |st: &State| st.stats.served_jobs.load(Ordering::Relaxed);
    assert_eq!((served(fast), served(slow)), (0, 0));
    drop(there);
    wait_until("it compiled on a peer", || h.stat("remote_compiles") == 1);
    assert_eq!((served(fast), served(slow)), (1, 0));
}

/// Network cost per job: a cold build of the workspace at `MMRC_NET_WS` (copied) and of a chain
/// of tiny crates, all units sent to a peer process through a proxy at `MMRC_NET_RATE` bytes/s
/// (0 = unlimited; shared by all connections with `MMRC_NET_SHARED=1`) and `MMRC_NET_RTT_US`
/// round trip; `MMRC_NET_NO_AHEAD=1` turns off sending ahead of need. Prints the wall times
/// and copies both daemons' logs to `MMRC_NET_OUT`.
// Unix only: a build killed by a signal.
#[cfg(unix)]
#[test]
#[ignore = "a measurement: run alone"]
fn measure_net_job_costs() {
    let var = |k: &str| std::env::var(k).ok();
    let rate: f64 = var("MMRC_NET_RATE")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let rtt_us: u64 = var("MMRC_NET_RTT_US")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let serve: u32 = var("MMRC_NET_SERVE")
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let jobs = var("MMRC_NET_JOBS").unwrap_or_else(|| "8".into());
    let out = PathBuf::from(var("MMRC_NET_OUT").expect("MMRC_NET_OUT"));
    let ws_src = var("MMRC_NET_WS").map(PathBuf::from);
    let label = var("MMRC_NET_LABEL").unwrap_or_else(|| "run".into());
    std::fs::create_dir_all(&out).unwrap();
    let w = PeerWorld::new();
    let p = w.peer(
        PEER_HOST,
        &format!("cores = {serve}\nserve_slots = {serve}\nmin_free_bytes = 0\n"),
    );
    // No direct-link listeners: every byte goes through the proxy.
    let mut peer = w.start_daemon(
        &p,
        &[("MMRC_LOG", "mmrc=debug"), ("MMRC_TEST_DIRECT_IFS", "")],
    );
    let proxy = mmrc::test_util::netem::Proxy::start(PeerWorld::address(&p.join("state")));
    let shared = var("MMRC_NET_SHARED").is_some_and(|v| v == "1");
    proxy.both(|q| {
        q.rate = (rate > 0.0).then_some(rate);
        q.delay = Duration::from_micros(rtt_us / 2);
        q.shared = shared;
    });
    let no_ahead = if var("MMRC_NET_NO_AHEAD").is_some_and(|v| v == "1") {
        "1"
    } else {
        "0"
    };
    let c = Client::start_at(
        &w,
        proxy.addr(),
        &p,
        &[
            ("MMRC_LOG", OsStr::new("mmrc=debug")),
            ("MMRC_TEST_DIRECT_IFS", OsStr::new("")),
            ("MMRC_TEST_NO_AHEAD", OsStr::new(no_ahead)),
        ],
    );
    let hw = harness::World::new();
    c.warm(&hw.root, "warm");
    // A chain of tiny libs: each waits for the one before.
    let chain = hw.root.join("chain");
    let n = 6;
    let mut members = Vec::new();
    for i in 0..n {
        let name = format!("k{i}");
        let d = chain.join(&name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        let dep = if i == 0 {
            String::new()
        } else {
            format!("k{} = {{ path = \"../k{}\" }}\n", i - 1, i - 1)
        };
        std::fs::write(
            d.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dep}"
            ),
        )
        .unwrap();
        let body = if i == 0 {
            "pub fn f() -> u32 { 1 }\n".to_string()
        } else {
            format!("pub fn f() -> u32 {{ k{}::f() + 1 }}\n", i - 1)
        };
        std::fs::write(d.join("src/lib.rs"), body).unwrap();
        members.push(format!("\"{name}\""));
    }
    // Two libs of `MMRC_NET_EDIT_FNS` functions, both edited and built again `MMRC_NET_EDITS`
    // times once the rest is built: with one slot here, one of them compiles on the peer; so
    // does one of the two libs that use both.
    let edit_fns: usize = var("MMRC_NET_EDIT_FNS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let big = |k: u32| {
        let mut src = format!("pub fn answer() -> u32 {{ {k} }}\n");
        for i in 0..edit_fns {
            src.push_str(&format!(
                "pub fn f{i}(x: u64) -> u64 {{ x.wrapping_mul({i}).rotate_left({}) ^ {i} }}\n",
                i % 63 + 1
            ));
        }
        src
    };
    let bigs = ["big0", "big1"];
    for name in bigs.iter().filter(|_| edit_fns > 0) {
        let d = chain.join(name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(
            d.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(d.join("src/lib.rs"), big(0)).unwrap();
        members.push(format!("\"{name}\""));
    }
    // Two libs using both: built again after each edit, one of them on the peer, which needs
    // the rmeta of the one edited lib built here.
    for name in ["top0", "top1"].iter().filter(|_| edit_fns > 0) {
        let d = chain.join(name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(
            d.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\nbig0 = {{ path = \"../big0\" }}\nbig1 = {{ path = \"../big1\" }}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            d.join("src/lib.rs"),
            "pub fn t() -> u32 { big0::answer() + big1::answer() }\n",
        )
        .unwrap();
        members.push(format!("\"{name}\""));
    }
    std::fs::write(
        chain.join("Cargo.toml"),
        format!(
            "[workspace]\nresolver = \"2\"\nmembers = [{}]\n",
            members.join(", ")
        ),
    )
    .unwrap();
    let t = Instant::now();
    ok(
        &mut c.cargo(&chain, &hw.root.join("t/chain"), &["build", "-j", &jobs]),
        "chain",
    );
    let chain_s = t.elapsed().as_secs_f64();
    let mut ws_s = 0.0;
    if let Some(src) = &ws_src {
        let ws = hw.root.join("wl");
        let st = Command::new("cp")
            .arg("-R")
            .arg(src)
            .arg(&ws)
            .status()
            .unwrap();
        assert!(st.success());
        let reg = PathBuf::from(var("MMRC_NET_REGISTRY").expect("MMRC_NET_REGISTRY"));
        std::fs::create_dir_all(c.dir.join(".cargo")).unwrap();
        let st = Command::new("cp")
            .arg("-R")
            .arg(&reg)
            .arg(c.dir.join(".cargo/registry"))
            .status()
            .unwrap();
        assert!(st.success());
        let t = Instant::now();
        let mut cmd = c.cargo(&ws, &hw.root.join("t/wl"), &["build", "-j", &jobs]);
        cmd.env("CARGO_NET_OFFLINE", "true");
        ok(&mut cmd, "workload");
        ws_s = t.elapsed().as_secs_f64();
    }
    let moved = proxy.moved();
    let edits: u32 = var("MMRC_NET_EDITS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    for k in (1..=edits).filter(|_| edit_fns > 0) {
        for name in bigs {
            std::fs::write(chain.join(name).join("src/lib.rs"), big(k)).unwrap();
        }
        let before = proxy.moved();
        let t = Instant::now();
        ok(
            &mut c.cargo(&chain, &hw.root.join("t/chain"), &["build", "-j", &jobs]),
            "edited",
        );
        let after = proxy.moved();
        println!(
            "EDIT {label}\t{k}\t{:.2}\tup {}\tdown {}",
            t.elapsed().as_secs_f64(),
            after.0 - before.0,
            after.1 - before.1
        );
    }
    println!(
        "RESULT {label}\trate {rate}\trtt_us {rtt_us}\tchain {chain_s:.2}\tws {ws_s:.2}\tup {}\tdown {}\tstats {}",
        moved.0,
        moved.1,
        c.stats()
    );
    std::fs::write(out.join(format!("{label}-client.log")), c.log()).unwrap();
    let mut plog = std::fs::read_to_string(p.join("state/test-daemon.log")).unwrap_or_default();
    if let Ok(rd) = std::fs::read_dir(p.join("state/logs")) {
        for e in rd.flatten() {
            plog.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
    }
    std::fs::write(out.join(format!("{label}-peer.log")), plog).unwrap();
    drop(c);
    unsafe {
        libc::kill(peer.pid, libc::SIGKILL);
    }
    let _ = peer.wait();
}

/// CPU time of this process's waited-for children so far (user + system).
#[cfg(unix)]
fn bench_children_cpu() -> Duration {
    // SAFETY: getrusage fills the struct it is given.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut u) };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(u.ru_utime) + tv(u.ru_stime)
}

/// The 1-minute load average.
#[cfg(unix)]
fn bench_load() -> f64 {
    let mut l = [0f64; 3];
    // SAFETY: three doubles.
    unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    l[0]
}

/// The test hooks a bench passes on to its client daemon from its own environment
/// (`MMRC_TEST_SHARED_CODEGEN`: codegen on the shared FIFO, to compare with loans).
#[cfg(unix)]
fn bench_env() -> Vec<(&'static str, std::ffi::OsString)> {
    ["MMRC_TEST_SHARED_CODEGEN"]
        .into_iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (k, v)))
        .collect()
}

/// [`bench_env`] as a daemon's environment.
#[cfg(unix)]
fn bench_passed<'a>(p: &'a [(&'static str, std::ffi::OsString)]) -> Vec<(&'static str, &'a OsStr)> {
    p.iter().map(|(k, v)| (*k, v.as_os_str())).collect()
}

/// A workspace of `wide` crates of `fns` small functions each and a `top` crate using them all.
#[cfg(unix)]
fn bench_workspace(root: &Path, wide: usize, fns: usize) -> (PathBuf, Vec<String>) {
    let ws = root.join("bench-ws");
    let mut members = Vec::new();
    for i in 0..wide {
        let name = format!("w{i}");
        let d = ws.join(&name);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(
            d.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [lib]\ndoctest = false\n"
            ),
        )
        .unwrap();
        let mut src = String::new();
        for f in 0..fns {
            src.push_str(&format!(
                "pub fn f{f}(x: u64) -> u64 {{ let mut a = x ^ {f}; for i in 0..(x % 7) {{ \
                 a = a.wrapping_mul(31).wrapping_add(i * {f}); }} a }}\n"
            ));
        }
        std::fs::write(d.join("src/lib.rs"), src).unwrap();
        members.push(name);
    }
    let top = ws.join("top");
    std::fs::create_dir_all(top.join("src")).unwrap();
    let deps: String = (members.iter())
        .map(|m| format!("{m} = {{ path = \"../{m}\" }}\n"))
        .collect();
    std::fs::write(
        top.join("Cargo.toml"),
        format!(
            "[package]\nname = \"top\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [lib]\ndoctest = false\n\n[dependencies]\n{deps}"
        ),
    )
    .unwrap();
    std::fs::write(top.join("src/lib.rs"), "pub fn t() -> u32 { 1 }\n").unwrap();
    let all: Vec<String> = (members.iter().chain(std::iter::once(&"top".to_string())))
        .map(|m| format!("\"{m}\""))
        .collect();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n[profile.dev]\nincremental = false\n",
            all.join(", ")
        ),
    )
    .unwrap();
    (ws, members)
}

/// Placement bench on loopback: a client of 4 slots and an in-process peer of 4 serve slots,
/// reached through a proxy at LAN speed or limited to 2 MB/s with a 120 ms round trip (a
/// relayed path). A 12-crate wide workspace (`MMRC_BENCH_WIDE`, `MMRC_BENCH_FNS`), built
/// local-only (`MMRC_SEND_TO` naming no peer) and farm-on, alternating, `MMRC_BENCH_REPS`
/// rounds: clean (every unit's key new: a fresh `--cfg`) and incremental (a third of the
/// crates edited). Prints a row per build: wall, children's CPU, compiles here and on the
/// peer, and the load average.
// Unix only: getrusage and the load average.
#[cfg(unix)]
#[test]
#[ignore = "a measurement: run alone"]
fn measure_placement_bench() {
    let env_n = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let (wide, fns, reps) = (
        env_n("MMRC_BENCH_WIDE", 12),
        env_n("MMRC_BENCH_FNS", 2500),
        env_n("MMRC_BENCH_REPS", 2),
    );
    let links: &[(&str, Option<(f64, u64)>)] =
        &[("lan", None), ("relayed 2 MB/s", Some((2e6, 120)))];
    let passed = bench_env();
    println!("BENCH\tlink\tmode\tcase\tround\twall s\tcpu s\tlocal\tremote\tload");
    for &(link, shape) in links {
        let w = PeerWorld::new();
        let (p, _peer) = peer_in_process(&w, 4, |_| {});
        let proxy = mmrc::test_util::netem::Proxy::start(PeerWorld::address(&p.join("state")));
        if let Some((rate, rtt)) = shape {
            proxy.both(|q| {
                q.rate = Some(rate);
                q.delay = Duration::from_millis(rtt / 2);
            });
        }
        let dir = w.client_dir();
        harness::write_config_in(&dir, "cores = 4\nmin_free_bytes = 0\nfarm_port = 0\n");
        PeerWorld::introduce(&dir, &PeerWorld::key_of(&p.join("state")), proxy.addr());
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_HOST", OsStr::new(CLIENT_HOST)),
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
        ];
        env.extend(bench_passed(&passed));
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
        let c = Client { d, dir };
        wait_until("connected", || {
            c.peer()
                .is_some_and(|p| p["state"] == "connected" && !p["load_age_ms"].is_null())
        });
        let hw = harness::World::new();
        c.warm(&hw.root, "warm");
        let (ws, members) = bench_workspace(&hw.root, wide, fns);
        let jobs = "-j8";
        // History: built here once (compile times), then farm-on once (the peer measured).
        let mut history = c.cargo(&ws, &hw.root.join("t-history"), &["build", jobs]);
        history.env("MMRC_SEND_TO", "mmrc-bench-no-such-peer");
        ok(&mut history, "history here");
        let mut nonce = 0u32;
        let mut warm = c.cargo(&ws, &hw.root.join("t-warm"), &["build", jobs]);
        warm.env("RUSTFLAGS", "--cfg mmrc_bench_warm");
        ok(&mut warm, "history on the farm");
        let mut edits = 0u32;
        for round in 0..reps {
            let modes: [&str; 2] = if round % 2 == 0 {
                ["local-only", "farm-on"]
            } else {
                ["farm-on", "local-only"]
            };
            for mode in modes {
                let target = hw.root.join(format!("t-{mode}-{round}"));
                nonce += 1;
                let flags = format!("--cfg mmrc_bench_{nonce}");
                for case in ["clean", "incremental"] {
                    if case == "incremental" {
                        for m in members.iter().step_by(3) {
                            edits += 1;
                            let f = ws.join(m).join("src/lib.rs");
                            let mut s = std::fs::read_to_string(&f).unwrap();
                            s.push_str(&format!("pub fn edited_{edits}() -> u32 {{ {edits} }}\n"));
                            std::fs::write(&f, s).unwrap();
                        }
                    }
                    let mut cmd = c.cargo(&ws, &target, &["build", jobs]);
                    cmd.env("RUSTFLAGS", &flags);
                    if mode == "local-only" {
                        cmd.env("MMRC_SEND_TO", "mmrc-bench-no-such-peer");
                    }
                    let before = c.stats();
                    let load = bench_load();
                    let cpu = bench_children_cpu();
                    let t = Instant::now();
                    ok(&mut cmd, "bench build");
                    let wall = t.elapsed().as_secs_f64();
                    let cpu = (bench_children_cpu() - cpu).as_secs_f64();
                    let s = c.stats();
                    let remote = n(&s, "remote_compiles") - n(&before, "remote_compiles");
                    let local = harness::compiled_delta(&s, &before);
                    println!(
                        "BENCH\t{link}\t{mode}\t{case}\t{round}\t{wall:.2}\t{cpu:.2}\t{local}\t\
                         {remote}\t{load:.1}"
                    );
                }
            }
        }
    }
}

/// Scheduling probe: the bench workspace rebuilt once its crates are known here (all `wide`
/// edited), through a client of `cores` slots whose memory reads as `mem` (`MMRC_TEST_MEM`),
/// with an idle 4-slot peer and the planner on. Prints wall, compiles here and on the peer,
/// and speculative copies sent and won.
// Unix only: the load average.
#[cfg(unix)]
#[test]
#[ignore = "a measurement: run alone"]
fn measure_sched_probe() {
    const PLENTY: &str = "68719476736,68719476736,normal";
    const WARN: &str = "1073741824,68719476736,warn";
    let passed = bench_env();
    println!("SCHED\tcase\twall s\tlocal\tremote\tspeculative\twon\tload");
    for (name, cores, mem) in [
        ("4 slots, memory fine", 4, PLENTY),
        ("4 slots, memory warn (floor 2)", 4, WARN),
        ("8 slots, memory warn (floor 2)", 8, WARN),
    ] {
        let w = PeerWorld::new();
        let (p, _peer) = peer_in_process(&w, 4, |_| {});
        let dir = w.client_dir();
        harness::write_config_in(
            &dir,
            &format!("cores = {cores}\nmin_free_bytes = 0\nfarm_port = 0\n"),
        );
        let at = PeerWorld::address(&p.join("state"));
        PeerWorld::introduce(&dir, &PeerWorld::key_of(&p.join("state")), at);
        let mut env: Vec<(&str, &OsStr)> = vec![
            ("MMRC_TEST_HOST", OsStr::new(CLIENT_HOST)),
            ("MMRC_TEST_ALWAYS_SEND", OsStr::new("0")),
            ("MMRC_TEST_PEER_OVERHEAD_MS", OsStr::new("1000")),
            ("MMRC_TEST_MEM", OsStr::new(mem)),
        ];
        env.extend(bench_passed(&passed));
        let d = start_daemon_with(Path::new(BIN), &dir, &dir.join("daemon.sock"), &dir, &env);
        let c = Client { d, dir };
        wait_until("connected", || {
            c.peer()
                .is_some_and(|p| p["state"] == "connected" && !p["load_age_ms"].is_null())
        });
        let hw = harness::World::new();
        c.warm(&hw.root, "warm");
        let (ws, members) = bench_workspace(&hw.root, 12, 2500);
        ok(
            &mut c.cargo(&ws, &hw.root.join("t1"), &["build", "-j1"]),
            "history",
        );
        let before = c.stats();
        for m in &members {
            let f = ws.join(m).join("src/lib.rs");
            let mut s = std::fs::read_to_string(&f).unwrap();
            s.push_str("pub fn changed() {}\n");
            std::fs::write(&f, s).unwrap();
        }
        let load = bench_load();
        let t = Instant::now();
        ok(
            &mut c.cargo(&ws, &hw.root.join("t2"), &["build", "-j13"]),
            "measured",
        );
        let wall = t.elapsed().as_secs_f64();
        let s = c.stats();
        let d = |k: &str| n(&s, k) - n(&before, k);
        println!(
            "SCHED\t{name}\t{wall:.2}\t{}\t{}\t{}\t{}\t{load:.1}",
            harness::compiled_delta(&s, &before),
            d("remote_compiles"),
            d("speculative_sent"),
            d("speculative_won"),
        );
    }
}
