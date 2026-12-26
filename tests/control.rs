//! The typed control protocol and the config's reload: `status --json`
//! keeps its names, a reload (control or SIGHUP) puts a good file in force without a restart,
//! and a broken file leaves the last good config in force with its error in `status`.

use crate::common;

use common::harness::{self, rf};
use common::inproc::{self, Harness, cfg};
use mmrc::config::{Config, LAST_GOOD, config_path};
use mmrc::daemon::stats::COUNTERS;
use mmrc::protocol::{Control, ControlReply, Status};
use mmrc::sys::net::UnixStream;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `mmrc <args>` against the in-process daemon of `h`.
fn rf_at(h: &Harness, args: &[&str]) -> Command {
    let mut c = rf(&h.state.paths.dir, args);
    c.env("MMRC_SOCKET", &h.state.paths.socket);
    c
}

fn json(c: &mut Command, what: &str) -> Value {
    let o = harness::ok(c, what);
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("{what} is not JSON ({e}): {}", harness::text(&o.stdout)))
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

/// The config file a daemon started by `harness::start_daemon(dir)` reads, from the very
/// environment it gets (`HOME` is `dir`; `MMRC_*` and `XDG_*_HOME` scrubbed): never the
/// developer's own, whatever this process's environment holds.
fn daemon_config_file(dir: &Path) -> PathBuf {
    let env = harness::daemon_env(dir, &dir.join("daemon.sock"), dir);
    let file = config_path(&|k| {
        env.iter()
            .rev()
            .find(|(have, _)| have == k)
            .map(|(_, v)| v.clone())
    });
    assert!(
        file.starts_with(dir),
        "{} is not under {dir:?}",
        file.display()
    );
    file
}

fn tempdir() -> common::scratch::Scratch {
    common::scratch::Scratch::new("rfc")
}

fn write_config(file: &Path, text: &str) {
    harness::assert_in_temp(file);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// Write `text` as the config file of the in-process daemon of `h`, with the pool root it
/// started with (`inproc::isolate`) added at the end, so the reloaded config keeps it inside
/// the test's temp dir; returns the whole text written.
fn write_inproc_config(h: &Harness, text: &str) -> String {
    let pools = h.state.paths.dir.join("pools");
    let full = format!("{text}pool_root = {:?}\n", pools.to_str().unwrap());
    write_config(&h.state.paths.config_file, &full);
    full
}

/// `mmrc status --json` for the daemon in state dir `dir`, typed.
fn status_of(dir: &Path) -> Status {
    let o = harness::ok(&mut rf(dir, &["status", "--json"]), "mmrc status --json");
    serde_json::from_slice(&o.stdout).unwrap()
}

/// `status --json` and `stats --json` are the typed replies as JSON; every name they had
/// stays.
#[test]
fn status_json_names_unchanged() {
    let h = Harness::default();
    let v = json(&mut rf_at(&h, &["status", "--json"]), "mmrc status --json");
    let want: BTreeSet<String> = [
        "slots_total",
        "slots_in_use",
        "slots_outside",
        "flights",
        "store_bytes",
        "peers",
        "pid",
        "build",
        "protocol",
        "started_by",
        "config_file",
        "config_error",
        "stores",
        "pool_bytes",
        "waiting",
        "queue",
        "slots_follow_rustc",
        "swap_used",
        "swap_total",
        "wrapper_drift",
        "started_by_service",
        "maintenance",
        "plain_copy_mounts",
        "last_unknown_flag",
        "slots_stopped",
        "builds",
        "storage",
        "jobserver_off",
        "liveness_off",
        "placement",
        "farm_problems",
        "problems",
        "farm_notes",
        "vpns",
        "saved",
        "rules",
        "bound_crates",
        "estimates",
        "build_scripts",
        "shared_targets",
        "days",
    ]
    .map(String::from)
    .into();
    assert_eq!(keys(&v), want);
    assert_eq!(v["slots_total"], 4);
    assert_eq!(v["pid"], std::process::id());
    assert_eq!(v["started_by"], "InProcess");
    assert!(v["config_error"].is_null());
    let s: Status = serde_json::from_value(v).unwrap();
    assert_eq!(s.config_file, h.state.paths.config_file);

    let v = json(&mut rf_at(&h, &["stats", "--json"]), "mmrc stats --json");
    assert_eq!(keys(&v), COUNTERS.iter().map(|c| c.to_string()).collect());
    assert_eq!(harness::n(&v, "hits"), 0);
    assert_eq!(v["fallback_reasons"]["silence"], 0);
}

/// An in-process daemon runs in the test process, whose environment is the developer's: its
/// pools (which its janitor sizes and evicts) are in its temp dir all the same, before and
/// after a reload.
#[test]
fn inproc_daemon_pools_stay_in_temp() {
    let h = Harness::default();
    let pools = h.state.cfg().pool_root_dir();
    assert!(pools.starts_with(h.tmp.path()), "{}", pools.display());
    write_inproc_config(&h, "cores = 2\n");
    assert_eq!(h.control(Control::Reload), ControlReply::Reloaded(None));
    assert_eq!(h.state.cfg().pool_root_dir(), pools);
}

/// A good file is put in force by a reload, without a restart.
#[test]
fn reload_applies_without_restart() {
    let h = Harness::start(
        Config {
            serve_slots: Some(2),
            ..cfg(4)
        },
        |_| {},
    );
    write_inproc_config(&h, "cores = 4\nserve_slots = 2\n");
    assert_eq!(h.state.cfg().serve_slots(), 2);
    let good = write_inproc_config(&h, "cores = 4\nserve_slots = 3\n");
    assert_eq!(h.control(Control::Reload), ControlReply::Reloaded(None));
    assert_eq!(h.state.cfg().serve_slots(), 3);
    assert_eq!(h.status().config_error, None);
    // The file is kept as the last good config.
    assert_eq!(
        std::fs::read_to_string(h.state.paths.dir.join(LAST_GOOD)).unwrap(),
        good
    );
}

/// A reload names the keys it can't apply (read only at daemon start), and names them
/// again on the next reload: they take effect only at the restart.
#[test]
fn reload_names_restart_only_keys() {
    let h = Harness::default();
    write_inproc_config(&h, "cores = 2\n");
    assert_eq!(h.control(Control::Reload), ControlReply::Reloaded(None));
    write_inproc_config(&h, "cores = 3\nhash_cache_entries = 7\n");
    let later = ControlReply::ReloadedLater(vec!["hash_cache_entries".into()]);
    assert_eq!(h.control(Control::Reload), later);
    assert_eq!(h.state.cfg().cores(), 3, "the rest is put in force");
    assert_eq!(h.control(Control::Reload), later);
}

/// The config is held by the state and by the stores; a reload reaches both.
#[test]
fn reload_reaches_both_config_views() {
    let h = Harness::default();
    let store_cap = |name: &str| {
        let root = h.tmp.path().join(name);
        h.state.stores.store_at(&root).unwrap().cap_bytes()
    };
    // Unset, the budget is sized from the store's volume.
    let auto = mmrc::config::Config::default()
        .cache_cap_bytes_for(mmrc::config::volume_of(&h.tmp.path().join("s1")));
    assert_eq!(store_cap("s1"), auto);
    write_inproc_config(&h, "cache_size_gb = 1\n");
    assert_eq!(h.control(Control::Reload), ControlReply::Reloaded(None));
    assert_eq!(h.state.cfg().cache_cap_bytes(), 1 << 30);
    assert_eq!(store_cap("s2"), 1 << 30, "the stores follow the reload");
}

/// A broken file leaves the config in force, and its error is the reply and in
/// `status`; fixing the file and reloading clears it.
#[test]
fn reload_keeps_last_good_on_error() {
    let h = Harness::start(
        Config {
            serve_slots: Some(2),
            ..cfg(4)
        },
        |_| {},
    );
    let file = h.state.paths.config_file.clone();
    let before = h.state.cfg();
    write_inproc_config(&h, "serve_slots = 3\nbogus = 1\n");
    let ControlReply::Reloaded(Some(e)) = h.control(Control::Reload) else {
        panic!("expected a reload error")
    };
    assert!(e.contains("bogus"), "{e}");
    assert!(e.starts_with(&format!("{}:2:", file.display())), "{e}");
    assert_eq!(h.status().config_error, Some(e));
    assert_eq!(h.state.cfg(), before, "unchanged");
    assert_eq!(h.state.cfg().serve_slots(), 2);

    write_inproc_config(&h, "serve_slots = 3\n");
    assert_eq!(h.control(Control::Reload), ControlReply::Reloaded(None));
    assert_eq!(h.status().config_error, None);
    assert_eq!(h.state.cfg().serve_slots(), 3);
}

/// A unit in a cargo-shaped target dir under `root`, compiled by the real wrapper against
/// the daemon in state dir `dir`.
fn wrapper_compile(root: &Path, dir: &Path) -> std::process::Output {
    let ws = root.canonicalize().unwrap().join("ws");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), inproc::LIB_RS).unwrap();
    let t = root.join("t");
    std::fs::create_dir_all(t.join("debug/deps")).unwrap();
    std::fs::write(t.join(".rustc_info.json"), "{}").unwrap();
    let out = inproc::out_dir(&t);
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("gen.rs"), inproc::GEN_RS).unwrap();
    let mut args = inproc::lib_args(&t, "foo");
    args.pop(); // the wrapper appends the target remap itself
    let mut c = Command::new(harness::BIN);
    harness::scrub(&mut c);
    c.arg("rustc")
        .args(args)
        .current_dir(&ws)
        .env("OUT_DIR", &out)
        .env("MMRC_DIR", dir)
        .env("MMRC_AUTOSTART", "0")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// A daemon started on a broken file runs on the last good config, serves compiles, and
/// `status` reports the error.
#[test]
fn daemon_starts_on_last_good_with_error() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let file = daemon_config_file(&dir);
    write_config(&file, "cores = 3\n");
    let mut d = harness::start_daemon(&dir);
    assert_eq!(status_of(&dir).config_error, None);
    d.stop();
    assert_eq!(
        std::fs::read_to_string(dir.join(LAST_GOOD)).unwrap(),
        "cores = 3\n"
    );

    write_config(&file, "cores = 5\nbogus = 1\n");
    let _d = harness::start_daemon(&dir);
    let s = status_of(&dir);
    let e = s.config_error.expect("the config error");
    assert!(e.contains("bogus"), "{e}");
    assert_eq!(s.slots_total, 3, "the last good config is in force");
    let o = wrapper_compile(tmp.path(), &dir);
    assert!(o.status.success(), "{o:?}");
    let stats = json(&mut rf(&dir, &["stats"]), "mmrc stats");
    assert_eq!(harness::n(&stats, "local_cached"), 1, "{stats}");
}

/// SIGHUP reloads the config of a separately started daemon. Unix only: Windows has no
/// SIGHUP.
#[cfg(unix)]
#[test]
fn sighup_reloads_config() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let d = harness::start_daemon(&dir);
    assert_eq!(status_of(&dir).config_error, None);
    write_config(&daemon_config_file(&dir), "bogus = 1\n");
    let pid = d.child.as_ref().unwrap().id();
    // SAFETY: a signal to the daemon this test started.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGHUP) }, 0);
    let deadline = Instant::now() + harness::DAEMON_PATIENCE;
    let e = loop {
        if let Some(e) = status_of(&dir).config_error {
            break e;
        }
        assert!(
            Instant::now() < deadline,
            "SIGHUP never reloaded the config"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(e.contains("bogus"), "{e}");
}

/// Wait for daemon `d` to exit on its own, within `DAEMON_PATIENCE`; whether it exited 0.
fn exits_on_its_own(d: &mut harness::Daemon, what: &str) -> bool {
    let c = d.child.as_mut().unwrap();
    let deadline = Instant::now() + harness::DAEMON_PATIENCE;
    loop {
        if let Some(s) = c.try_wait().unwrap() {
            return s.success();
        }
        assert!(
            Instant::now() < deadline,
            "the daemon still runs after {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A daemon whose state dir is taken away exits.
// Unix only: Windows does not move a dir a running process has open.
#[cfg(unix)]
#[test]
fn daemon_exits_when_its_state_dir_is_gone() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let mut d = harness::start_daemon(&dir);
    assert_eq!(status_of(&dir).config_error, None);
    std::fs::rename(&dir, tmp.path().join("gone")).unwrap();
    assert!(exits_on_its_own(&mut d, "its state dir went"));
}

/// A daemon whose socket path is removed exits.
#[test]
fn daemon_exits_when_its_socket_is_gone() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let mut d = harness::start_daemon(&dir);
    assert_eq!(status_of(&dir).config_error, None);
    std::fs::remove_file(d.socket()).unwrap();
    assert!(exits_on_its_own(&mut d, "its socket went"));
}

/// A test daemon ends with the test process it was started for (`MMRC_TEST_PARENT`).
#[test]
fn test_daemon_exits_with_its_test_process() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let mut parent = harness::sleeper(600).spawn().unwrap();
    let pid = parent.id().to_string();
    let mut d = harness::start_daemon_with(
        Path::new(harness::BIN),
        &dir,
        &dir.join("daemon.sock"),
        &dir,
        &[("MMRC_TEST_PARENT", pid.as_ref())],
    );
    assert_eq!(status_of(&dir).config_error, None);
    parent.kill().unwrap();
    parent.wait().unwrap();
    assert!(exits_on_its_own(&mut d, "its test process ended"));
}

/// `mmrc config --json` names the socket the daemon listens on.
#[test]
fn config_command_json_paths() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let d = harness::start_daemon(&dir);
    let mut c = rf(&dir, &["config", "--json"]);
    c.env("HOME", &dir);
    let v = json(&mut c, "mmrc config --json");
    assert_eq!(
        keys(&v),
        ["auto", "config", "error", "paths"]
            .map(String::from)
            .into()
    );
    assert_eq!(v["paths"]["socket"], d.socket().to_str().unwrap());
    assert_eq!(v["paths"]["dir"], dir.to_str().unwrap());
    assert_eq!(
        v["paths"]["config_file"],
        daemon_config_file(&dir).to_str().unwrap()
    );
    assert!(v["error"].is_null());
    assert!(v["config"]["cores"].as_u64().unwrap() >= 1);
    UnixStream::connect(v["paths"]["socket"].as_str().unwrap()).unwrap();
}

/// 1000 connects of another version within the minute
/// are each counted, but logged once: the limiter suppressed 999.
#[test]
fn repeated_warning_rate_limited() {
    use mmrc::protocol::{Channel, Hello, HelloReply, read_hello_reply, write_hello};
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let d = harness::start_daemon(&dir);
    let started = Instant::now();
    let other = Hello {
        channel: Channel::Local,
        protocol: 99,
        build: "other".into(),
        wire: 0,
        time: 0,
    };
    std::thread::scope(|s| {
        for _ in 0..10 {
            s.spawn(|| {
                for _ in 0..100 {
                    let mut c = UnixStream::connect(d.socket()).unwrap();
                    write_hello(&mut c, &other).unwrap();
                    let reply = read_hello_reply(&mut c, Channel::Local).unwrap();
                    assert!(matches!(reply, HelloReply::Mismatch(_)), "{reply:?}");
                }
            });
        }
    });
    // The limiter's window: every one of them falls in it.
    assert!(started.elapsed() < Duration::from_secs(60));
    let stats = d.stats();
    assert_eq!(harness::n(&stats, "version_mismatch"), 1000, "{stats}");
    assert_eq!(stats["log_suppressed"]["version_mismatch"], 999, "{stats}");
}

/// An 11 MiB `daemon.log` (the service's stdout and
/// stderr, appended to as launchd does) is `daemon.log.1` after the daemon starts, and the
/// daemon writes to a fresh `daemon.log`. Unix only: there the service manager appends the
/// daemon's output to `daemon.log`; the Windows task gives it no output file.
#[cfg(unix)]
#[test]
fn service_log_rotated_at_start() {
    use std::os::fd::AsRawFd;
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    const BIG: u64 = 11 * 1024 * 1024;
    let log_path = dir.join("daemon.log");
    std::fs::write(&log_path, vec![b'x'; BIG as usize]).unwrap();
    let log = std::fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .unwrap();
    // As `harness::start_daemon` does, with the service's log as stdout and stderr.
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("daemon.lock"))
        .unwrap();
    assert!(mmrc::daemon::server::lock_exclusive(&lock).unwrap());
    let socket = dir.join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut env = harness::scrubbed_env();
    harness::set_env(&mut env, "MMRC_DIR", &dir);
    harness::set_env(&mut env, "HOME", &dir);
    harness::set_env(&mut env, "MMRC_LISTEN_FD", "3");
    harness::set_env(&mut env, "MMRC_LOCK_FD", "4");
    let spec = mmrc::spawn::Spec {
        program: harness::BIN.into(),
        args: vec!["daemon".into()],
        env,
        cwd: Some(dir.clone()),
    };
    let keep = [(listener.as_raw_fd(), 3), (lock.as_raw_fd(), 4)];
    // Killed if the test fails before it does.
    let mut child = harness::KillOnDrop(harness::spawn_logged(&spec, log, &keep));
    drop((listener, lock));
    let _ = status_of(&dir);
    let _ = child.kill();
    let _ = child.wait();
    let old = std::fs::metadata(dir.join("daemon.log.1")).expect("daemon.log.1");
    assert_eq!(old.len(), BIG);
    let fresh = std::fs::metadata(&log_path).expect("a fresh daemon.log");
    assert!(fresh.len() < 1024, "{}", fresh.len());
}

/// `mmrc farm serve <this machine> off|on --yes` switches serve, and the daemon's log names
/// the command and its pid for each change.
#[test]
fn serve_switch_logs_who_asked() {
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let d = harness::start_daemon(&dir);
    let v = json(&mut rf(&dir, &["farm", "status", "--json"]), "farm status");
    let me = v["me"].as_str().unwrap().to_string();
    let mut pids = Vec::new();
    for w in ["off", "on"] {
        let child = rf(&dir, &["farm", "serve", &me, w, "--yes"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        pids.push(child.id());
        let o = child.wait_with_output().unwrap();
        assert!(o.status.success(), "serve {w}: {o:?}");
    }
    let logs = || {
        let mut t = d.log();
        for e in std::fs::read_dir(dir.join("logs"))
            .into_iter()
            .flatten()
            .flatten()
        {
            t.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
        }
        t
    };
    for (w, pid) in ["off", "on"].iter().zip(&pids) {
        let want = format!("{me} asked for serve {w} (mmrc farm --yes, pid {pid})");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !logs().contains(&want) {
            assert!(Instant::now() < deadline, "no {want:?} in:\n{}", logs());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// A long-lived client (`mmrc top --json`) still running an old binary after an upgrade: the
/// daemon refuses it once, it runs the installed mmrc again, and its first line is the farm
/// view, not an error.
#[test]
fn old_top_recovers_by_running_installed_binary() {
    use std::io::BufRead;
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let d = harness::start_daemon(&dir);
    let mut child = rf(&dir, &["top", "--json"])
        .env("MMRC_TEST_OLD_WIRE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert!(v.get("error").is_none(), "{line}");
    assert!(v.get("me").is_some(), "{line}");
    assert_eq!(harness::n(&d.stats(), "version_mismatch"), 1);
}

/// The same client after a second upgrade: it was run again for an earlier build already, and
/// is again for this one.
#[test]
fn old_top_recovers_from_a_second_upgrade() {
    use std::io::BufRead;
    let tmp = tempdir();
    let dir = tmp.path().join("rf");
    std::fs::create_dir_all(&dir).unwrap();
    let _d = harness::start_daemon(&dir);
    let mut child = rf(&dir, &["top", "--json"])
        .env("MMRC_TEST_OLD_WIRE", "1")
        .env("MMRC_REEXEC", "an-earlier-build")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let v: Value = serde_json::from_str(&line).unwrap();
    assert!(v.get("error").is_none(), "{line}");
    assert!(v.get("me").is_some(), "{line}");
}

/// A reader that goes away early (`mmrc help | head -1`) ends the command as SIGPIPE would,
/// without a panic.
#[cfg(unix)]
#[test]
fn a_closed_pipe_ends_a_command_quietly() {
    let tmp = tempdir();
    let (r, w) = std::io::pipe().unwrap();
    drop(r);
    let o = rf(tmp.path(), &["help"])
        .stdout(w)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(harness::text(&o.stderr), "");
    assert_eq!(o.status.code(), Some(141));
}

/// `mmrc` alone prints the help; a mistyped command says where to look.
#[test]
fn a_mistyped_command_points_to_the_help() {
    let tmp = tempdir();
    let o = rf(tmp.path(), &[]).output().unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert!(harness::text(&o.stdout).contains("mmrc doctor"));
    let o = rf(tmp.path(), &["staus"]).output().unwrap();
    assert_eq!(o.status.code(), Some(127));
    let err = harness::text(&o.stderr);
    assert!(err.contains("unknown command? see `mmrc help`"), "{err}");
    // A rustc that is not there is no mistyped command.
    let o = rf(tmp.path(), &["/no/such/rustc", "-vV"]).output().unwrap();
    let err = harness::text(&o.stderr);
    assert!(!err.contains("unknown command"), "{err}");
}

/// `mmrc top` on a terminal of its own.
#[cfg(unix)]
mod terminal {
    use super::*;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::Child;
    use std::sync::{Arc, Mutex};

    pub struct Top {
        pub child: Child,
        /// Our side of the terminal, and the program's.
        pub master: std::fs::File,
        slave: OwnedFd,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl Top {
        /// Start top and wait until it draws.
        pub fn start(dir: &Path) -> Top {
            let (mut m, mut s) = (0, 0);
            let mut size = libc::winsize {
                ws_row: 24,
                ws_col: 80,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty fills the two descriptors; the size outlives the call.
            let r = unsafe {
                libc::openpty(
                    &mut m,
                    &mut s,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &raw mut size,
                )
            };
            assert_eq!(r, 0);
            // SAFETY: both were just opened and are owned by nothing else.
            let (master, slave) =
                unsafe { (std::fs::File::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
            let child = rf(dir, &["top"])
                .stdin(slave.try_clone().unwrap())
                .stdout(slave.try_clone().unwrap())
                .stderr(slave.try_clone().unwrap())
                .process_group(0)
                .spawn()
                .unwrap();
            let out = Arc::new(Mutex::new(Vec::new()));
            {
                let out = out.clone();
                let mut master = master.try_clone().unwrap();
                std::thread::spawn(move || {
                    let mut b = [0; 4096];
                    while let Ok(n @ 1..) = master.read(&mut b) {
                        out.lock().unwrap().extend_from_slice(&b[..n]);
                    }
                });
            }
            let t = Top {
                child,
                master,
                slave,
                out,
            };
            t.until("top drawn", |s| {
                s.contains("mmrc top") && s.contains("[?2004h")
            });
            t
        }

        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
        }

        pub fn forget(&self) {
            self.out.lock().unwrap().clear();
        }

        pub fn until(&self, what: &str, done: impl Fn(&str) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done(&self.text()) {
                assert!(Instant::now() < deadline, "{what}: {:?}", self.text());
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// Whether the terminal echoes and reads by the line, as a shell needs it.
        pub fn usable(&self) -> bool {
            // SAFETY: an all-zero termios is valid; tcgetattr fills it.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: the descriptor is the open terminal.
            assert_eq!(
                unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut t) },
                0
            );
            t.c_lflag & libc::ECHO != 0 && t.c_lflag & libc::ICANON != 0
        }

        pub fn signal(&self, s: i32) {
            // SAFETY: a signal to our own child, not yet waited for.
            unsafe { libc::kill(self.child.id() as i32, s) };
        }
    }

    impl Drop for Top {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// A signal that ends top leaves the terminal as it found it.
    #[test]
    fn a_signal_gives_the_terminal_back() {
        for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            let tmp = tempdir();
            let mut t = Top::start(tmp.path());
            assert!(!t.usable());
            t.signal(sig);
            let st = t.child.wait().unwrap();
            assert_eq!(st.signal(), Some(sig), "{st:?}");
            t.until("the screen given back", |s| {
                s.contains("[?1049l") && s.contains("[?2004l") && s.contains("[?25h")
            });
            assert!(t.usable(), "signal {sig}");
        }
    }

    /// Beside a daemon top fetches the selected machine's jobs, a click on its row opens its
    /// detail, the help shows, and the screen pauses.
    #[test]
    fn top_shows_the_machine_and_takes_a_click() {
        use std::io::Write;
        let tmp = tempdir();
        let _d = harness::start_daemon(tmp.path());
        let mut t = Top::start(tmp.path());
        t.until("its jobs", |s| s.contains("idle: no builds"));
        t.forget();
        // The left button, on the first machine's row.
        t.master.write_all(b"\x1b[<0;6;4M").unwrap();
        t.until("its detail", |s| s.contains("memory"));
        t.master.write_all(b"p").unwrap();
        t.until("paused", |s| s.contains("PAUSED"));
        t.master.write_all(b"?").unwrap();
        t.until("the help", |s| s.contains("Help 1/2"));
        t.master.write_all(b"\x03").unwrap();
        assert!(t.child.wait().unwrap().success());
        assert!(t.usable());
    }

    /// Ctrl-Z stops top with the terminal given back; it draws again when continued.
    #[test]
    fn ctrl_z_suspends_top() {
        use std::io::Write;
        let tmp = tempdir();
        let mut t = Top::start(tmp.path());
        t.master.write_all(b"\x1a").unwrap();
        t.until("the screen given back", |s| s.contains("[?1049l"));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let mut st = 0;
            // SAFETY: asks after our own child without reaping one that only stopped.
            let r = unsafe {
                libc::waitpid(
                    t.child.id() as i32,
                    &mut st,
                    libc::WUNTRACED | libc::WNOHANG,
                )
            };
            if r != 0 {
                assert!(libc::WIFSTOPPED(st), "{st}");
                break;
            }
            assert!(Instant::now() < deadline, "not stopped");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.usable());
        t.forget();
        t.signal(libc::SIGCONT);
        t.until("drawn again", |s| {
            s.contains("[?1049h") && s.contains("mmrc top")
        });
        assert!(!t.usable());
        t.master.write_all(b"q").unwrap();
        assert!(t.child.wait().unwrap().success());
        assert!(t.usable());
    }
}
