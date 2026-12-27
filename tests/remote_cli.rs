//! `mmrc status` and `mmrc doctor` with peers: the real binary against an
//! in-process client daemon in one farm with a loopback peer (named `peer`).

use crate::common;

use common::harness::{self, cargo, ok, rf, start_daemon, text};
use common::loopback::{PEER_HOST, PeerWorld};
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::Daemon;
use mmrc::protocol::Status;
use mmrc::remote::peers::{PeerHandle, ToolchainState};
use mmrc::sys::net::UnixListener;
use mmrc::toolchain::{Toolchain, ToolchainCache};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert.
const PATIENCE: Duration = Duration::from_secs(60);

/// Wait until `f` gives `Some` (within [`PATIENCE`]).
fn wait_for<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The client: an in-process daemon in the world's client dir, serving its socket (so the CLI
/// can ask it). `w` ends it.
fn client(w: &PeerWorld) -> Daemon {
    let dir = w.client_dir();
    let paths = Paths {
        socket: dir.join("daemon.sock"),
        config_file: dir.join("none.toml"),
        dir,
    };
    let mut cfg = Config {
        cores: Some(4),
        ..Config::default()
    };
    common::inproc::isolate(&mut cfg, &paths);
    let d = Daemon::new(&paths, cfg, w.client_options());
    let listener = UnixListener::bind(&paths.socket).unwrap();
    w.serve(d.clone(), listener);
    d
}

/// `mmrc <args>` against the client daemon of `d` (its state dir is also the `HOME`).
fn rf_client(d: &Daemon, args: &[&str]) -> Command {
    let mut c = rf(&d.state().paths.dir, args);
    c.env("MMRC_SOCKET", &d.state().paths.socket);
    c
}

/// stdout of `mmrc doctor` against `d` (whose exit code depends on the machine: a volume
/// without clones fails it).
fn doctor(d: &Daemon) -> String {
    text(&harness::run(&mut rf_client(d, &["doctor"]), "mmrc doctor").stdout)
}

/// The client's one peer, once its control session is up.
fn connected(d: &Daemon) -> PeerHandle {
    wait_for("connected", || {
        d.state().peers.connected().into_iter().next()
    })
}

/// The real rustc on PATH, as its sysroot's `bin/rustc` (not a rustup proxy).
fn real_rustc() -> PathBuf {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    std::fs::canonicalize(sysroot.join("bin").join(mmrc::sys::fs::exe_name("rustc"))).unwrap()
}

/// The local toolchain.
fn local_toolchain() -> Arc<Toolchain> {
    let home = PathBuf::from(
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap(),
    );
    let env = [("HOME".to_string(), home.display().to_string())];
    ToolchainCache::new()
        .get(&[real_rustc()], &env, &home)
        .unwrap()
}

/// A peer process with `env`, killed when dropped.
struct PeerProcess(mmrc::spawn::LongChild);

impl Drop for PeerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Peer process `PEER_HOST` with `config` and `env`, in one farm with the client, which knows
/// where it listens.
fn peer_process(w: &PeerWorld, config: &str, env: &[(&str, &str)]) -> (PathBuf, PeerProcess) {
    let p = w.peer(
        PEER_HOST,
        &format!("cores = 8\nserve_slots = 3\nmin_free_bytes = 0\n{config}"),
    );
    w.pair(&p);
    let child = w.start_daemon(&p, env);
    w.meet(&p);
    (p, PeerProcess(child))
}

/// The peer's name, `connected`, its slots, toolchain and linking.
#[test]
fn status_shows_peers() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    let cfg = Config {
        cores: Some(8),
        serve_slots: Some(3),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    w.start_in_process(&p, cfg, |_| {});
    w.meet(&p);
    let d = client(&w);
    wait_for("connected with a Load", || {
        let s = d.state().peers.status().pop()?;
        (s.state == "connected" && s.load_age_ms.is_some()).then_some(())
    });
    let out = text(&ok(&mut rf_client(&d, &["status"]), "mmrc status").stdout);
    let peer = out
        .lines()
        .find(|l| l.starts_with("peer ") && l.contains(PEER_HOST))
        .unwrap_or_else(|| panic!("no peer line: {out}"));
    for want in ["connected", "lends 0 of 3 slots", "toolchain", "linking"] {
        assert!(peer.contains(want), "{want}: {peer}");
    }
    // `--json` carries the same, typed.
    let json = ok(&mut rf_client(&d, &["status", "--json"]), "status --json");
    let s: Status = serde_json::from_slice(&json.stdout).unwrap();
    assert!(s.peers[0].connection.starts_with("up"), "{s:?}");
    assert!(s.peers[0].session.starts_with("welcome: "), "{s:?}");
}

/// Review focus 2 (today's real state): with another `cc` on the peer, doctor says linking
/// stays local and names both `cc` versions (on every OS).
#[test]
fn doctor_reports_link_identity_mismatch() {
    let w = PeerWorld::new();
    let peer_cc = "cc version 1.0.0 (mmrc-test-cc)";
    let (_p, _peer) = peer_process(&w, "", &[("MMRC_TEST_LINK_CC", peer_cc)]);
    let d = client(&w);
    connected(&d);
    let local_cc = mmrc::remote::platform::current()
        .link_identity(&[])
        .expect("this machine links")
        .cc;
    assert_ne!(local_cc, peer_cc);
    let out = doctor(&d);
    let line = out
        .lines()
        .find(|l| l.contains("linking: stays local"))
        .unwrap_or_else(|| panic!("no linking line: {out}"));
    assert!(line.contains(&local_cc), "{line}");
    assert!(line.contains(peer_cc), "{line}");
    assert!(line.contains(PEER_HOST), "{line}");
}

/// A peer without the local toolchain (empty `HOMEBREW_PREFIX` and `RUSTUP_HOME`) that installs
/// none for others: doctor's toolchain line gives the fix.
#[test]
fn doctor_reports_toolchain_fix() {
    let w = PeerWorld::new();
    let empty = w.root.path().join("empty");
    let (brew, rustup) = (empty.join("brew"), empty.join("rustup"));
    std::fs::create_dir_all(&brew).unwrap();
    std::fs::create_dir_all(&rustup).unwrap();
    let (_p, _peer) = peer_process(
        &w,
        "accept_toolchain_installs = false\n",
        &[
            ("HOMEBREW_PREFIX", brew.to_str().unwrap()),
            ("RUSTUP_HOME", rustup.to_str().unwrap()),
        ],
    );
    let d = client(&w);
    let h = connected(&d);
    let tc = local_toolchain();
    let state = wait_for("the toolchain check settles", || {
        match h.ensure_toolchain(&tc) {
            ToolchainState::Checking | ToolchainState::Syncing => None,
            s => Some(s),
        }
    });
    let out = doctor(&d);
    match mmrc::toolchain::LocalOnly::of(&tc) {
        // A local toolchain no peer can install: said once, with its fix, not per peer.
        Some(l) => {
            assert_eq!(state, ToolchainState::LocalOnly(l.clone()));
            assert_eq!(out.matches(&l.what).count(), 1, "{out}");
            let line = out
                .lines()
                .find(|x| x.contains(&l.what))
                .unwrap_or_else(|| panic!("no local-only line: {out}"));
            assert!(
                line.contains("which other machines cannot install"),
                "{line}"
            );
            assert!(line.contains("mmrc setup"), "{line}");
            let peer = out
                .lines()
                .find(|x| x.contains(&format!("peer {PEER_HOST}: toolchain: ")))
                .unwrap_or_else(|| panic!("no peer toolchain line: {out}"));
            assert!(peer.contains("compiles stay here"), "{peer}");
        }
        None => {
            assert!(matches!(state, ToolchainState::Unavailable(_)), "{state:?}");
            let line = out
                .lines()
                .find(|l| l.contains("toolchain: "))
                .unwrap_or_else(|| panic!("no toolchain line: {out}"));
            assert!(line.contains(PEER_HOST), "{line}");
            assert!(line.contains("install"), "{line}");
        }
    }
    // Both toolchains' origins are named.
    let origins = out
        .lines()
        .find(|l| l.contains("toolchains: local "))
        .unwrap_or_else(|| panic!("no origins line: {out}"));
    let local = mmrc::toolchain::origin(&tc).to_string();
    assert!(origins.contains(&local), "{origins}");
}

/// A build of the fixture with `CARGO_INCREMENTAL=1` passes its workspace members
/// through uncached; doctor then gives the incremental fix.
#[test]
fn doctor_hints_incremental() {
    let w = harness::World::new();
    let dir = w.rf_dir("rf");
    let _d = start_daemon(&dir);
    let ws = w.checkout("ws");
    let mut build = cargo(&ws, &w.target("a"), &dir, &["build", "-p", "app"]);
    build.env("CARGO_INCREMENTAL", "1");
    ok(&mut build, "incremental build");
    let out = text(&harness::run(&mut rf(&dir, &["doctor"]), "mmrc doctor").stdout);
    let hint = out
        .lines()
        .find(|l| l.contains("hint: incremental: "))
        .unwrap_or_else(|| panic!("no incremental hint: {out}"));
    assert!(
        hint.contains(
            "To keep fast edits and the cache, set `[profile.dev] incremental = false` (or \
             `CARGO_INCREMENTAL=0`) and run `mmrc incremental cache-first`"
        ),
        "{hint}"
    );
}
