//! Machine-spanning flights and the shared peer cache:
//! two daemons on this machine, A and B, in one farm (reached over the farm's TLS on
//! 127.0.0.1), both building the fixture. Nothing here touches a real host.
//!
//! Every build goes through one `RUSTC` shim of the test's ([`Shim`]): both daemons key their
//! units with the same toolchain (the shim's), which no peer can run, so no unit is sent to
//! the other daemon as a job: what moves between them is ownership and stored results. The
//! shim parks the first `core_lib` compile until released when asked to (a parked leader).

use crate::common;

use common::harness::{
    self, APP_OUTPUT_V1, APP_UNITS, BIN, Daemon, World, compiled, n, run_bin, spawn,
    start_daemon_with, status_json,
};
use common::loopback::{PeerWorld, Proxy, disable, free_port};
use common::procs;
use mmrc::config::Config;
use mmrc::daemon::hooks::OwnerPick;
use mmrc::daemon::server::PEER_STALE_CEILING;
use mmrc::remote::peers::{Owner, rendezvous};
use mmrc::sys::Pid;
use serde_json::Value;
use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing a test does not assert.
const PATIENCE: Duration = Duration::from_secs(120);

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !f() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn real_rustc() -> &'static Path {
    static RUSTC: OnceLock<PathBuf> = OnceLock::new();
    RUSTC.get_or_init(|| {
        let o = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .unwrap();
        assert!(o.status.success());
        let sysroot = PathBuf::from(String::from_utf8(o.stdout).unwrap().trim());
        std::fs::canonicalize(sysroot.join("bin").join(mmrc::sys::fs::exe_name("rustc"))).unwrap()
    })
}

/// The test's `RUSTC`: runs the real rustc; with [`Shim::park`], the first compile of crate
/// `core_lib` writes its pid to `<marker>/pid` and waits until the file `go` exists before it
/// runs (a file, not a FIFO: a release before the wait began is not lost). It stops waiting
/// too once `marker` is gone (the test's dir was removed), so it never outlives its test.
/// Each compile appends its crate name to `log` as it starts.
struct Shim {
    path: PathBuf,
    marker: PathBuf,
    go: PathBuf,
    log: PathBuf,
}

/// [`Shim`] as a program, for Windows: its paths and crate name are constants
/// put in front.
#[cfg(windows)]
const SHIM_SOURCE: &str = r#"
use std::path::Path;
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let asks = |a: &String| a == "-vV" || a == "-V" || a == "--version" || a.starts_with("--print");
    if !args.iter().any(asks) {
        let name = args
            .windows(2)
            .find(|w| w[0] == "--crate-name")
            .map_or("-", |w| w[1].as_str());
        if name != "___" {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(LOG).unwrap();
            f.write_all(format!("{name}\n").as_bytes()).unwrap();
        }
        if name == PARK && std::fs::create_dir(MARKER).is_ok() {
            let m = Path::new(MARKER);
            std::fs::write(m.join("pid.tmp"), std::process::id().to_string()).unwrap();
            std::fs::rename(m.join("pid.tmp"), m.join("pid")).unwrap();
            while !Path::new(GO).exists() && m.is_dir() {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
    let st = std::process::Command::new(REAL).args(&args).status().unwrap();
    std::process::exit(st.code().unwrap_or(1));
}
"#;

impl Shim {
    fn new(root: &Path, park: &str) -> Shim {
        let dir = root.join("shim");
        std::fs::create_dir_all(&dir).unwrap();
        let s = Shim {
            path: dir.join(mmrc::sys::fs::exe_name("rustc")),
            marker: root.join("parked"),
            go: root.join("go"),
            log: root.join("compiles.log"),
        };
        #[cfg(unix)]
        common::loopback::write_script(
            &s.path,
            &format!(
                "#!/bin/sh\n\
                 real='{real}'\n\
                 case \" $* \" in *' -vV '*|*' -V '*|*' --version '*|*' --print'*) exec \"$real\" \"$@\";; esac\n\
                 name=-; prev=; for a in \"$@\"; do [ \"$prev\" = --crate-name ] && name=$a; prev=$a; done\n\
                 [ \"$name\" = ___ ] || echo \"$name\" >> '{log}'\n\
                 if [ \"$name\" = '{park}' ] && mkdir '{marker}' 2>/dev/null; then\n\
                 echo $$ > '{marker}/pid.tmp'; mv '{marker}/pid.tmp' '{marker}/pid'\n\
                 while [ ! -e '{go}' ] && [ -d '{marker}' ]; do sleep 0.05; done\n\
                 fi\n\
                 exec \"$real\" \"$@\"\n",
                real = real_rustc().display(),
                log = s.log.display(),
                marker = s.marker.display(),
                go = s.go.display(),
            ),
        );
        #[cfg(windows)]
        common::program::build(
            &[
                ("REAL", &real_rustc()),
                ("LOG", &s.log),
                ("PARK", &park),
                ("MARKER", &s.marker),
                ("GO", &s.go),
            ],
            SHIM_SOURCE,
            &s.path,
        );
        s
    }

    /// The parked compile's pid, once it waits.
    fn parked(&self) -> Option<Pid> {
        std::fs::read_to_string(self.marker.join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn release(&self) {
        std::fs::write(&self.go, "").unwrap();
    }

    /// Kill the parked compile (the shim, or the rustc it became), for a test that killed the
    /// daemon watching it: that daemon would have ended it with its cargo (its rustc has a
    /// process group of its own), and nothing else will.
    fn kill_parked(&self) {
        if let Some(pid) = self.parked() {
            harness::kill_pid(pid);
        }
    }

    /// The crates compiled so far, in the order they started.
    fn compiles(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

/// A parked compile never outlives its test: it is released.
impl Drop for Shim {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.go, "");
    }
}

/// One daemon of the pair: a process with state dir (and `HOME`) `dir`, its config `cores`
/// slots and a fixed farm port.
struct Node {
    name: &'static str,
    dir: PathBuf,
    d: Daemon,
}

impl Node {
    /// Configure `dir` with `cores` slots and farm port `port`, and the lines `extra`.
    fn config(dir: &Path, cores: u32, port: u16, extra: &str) {
        harness::write_config_in(
            dir,
            &format!("cores = {cores}\nmin_free_bytes = 0\nfarm_port = {port}\n{extra}"),
        );
    }

    /// Daemons in `dirs` (named as given, listening on the given ports) made one farm, each
    /// knowing where the others listen.
    fn farm(dirs: &[(&Path, &str, u16)]) {
        let named: Vec<(&Path, &str)> = dirs.iter().map(|(d, n, _)| (*d, *n)).collect();
        PeerWorld::one_farm(&named);
        for (d, _, _) in dirs {
            for (o, _, port) in dirs.iter().filter(|(o, _, _)| o != d) {
                PeerWorld::introduce(
                    d,
                    &PeerWorld::key_of(o),
                    SocketAddr::from(([127, 0, 0, 1], *port)),
                );
            }
        }
    }

    fn start(name: &'static str, dir: &Path, env: &[(&str, &str)]) -> Node {
        let mut all: Vec<(&str, &OsStr)> = vec![("MMRC_TEST_HOST", OsStr::new(name))];
        all.extend(env.iter().map(|(k, v)| (*k, OsStr::new(*v))));
        let d = start_daemon_with(Path::new(BIN), dir, &dir.join("daemon.sock"), dir, &all);
        Node {
            name,
            dir: dir.to_path_buf(),
            d,
        }
    }

    fn pid(&self) -> Pid {
        self.d.child.as_ref().expect("running").pid
    }

    /// End the daemon at once.
    fn kill(&self) {
        assert!(harness::kill_pid(self.pid()));
    }

    /// Stop the daemon where it is, as a hung one.
    fn pause(&self) {
        assert!(procs::pause(self.pid()));
    }

    fn resume(&self) {
        procs::resume(self.pid());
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

    fn connected(&self) -> bool {
        self.peer()
            .is_some_and(|p| p["state"] == "connected" && !p["load_age_ms"].is_null())
    }

    /// `cargo build -p app` in `ws` through this daemon. Both machines' builds run with one
    /// `CARGO_HOME` path (as one user's `~/.cargo` on two machines): the wrapper's remap names it,
    /// so it is part of every pre-key, and a unit is the same unit on both only then.
    fn cargo(&self, ws: &Path, target: &Path, shim: &Shim) -> Command {
        let mut c = harness::cargo(ws, target, &self.dir, &["build", "-p", "app"]);
        c.env("RUSTC", &shim.path)
            .env("CARGO_HOME", self.cargo_home());
        c
    }

    /// The `CARGO_HOME` both machines' builds use ([`Node::cargo`]).
    fn cargo_home(&self) -> PathBuf {
        let home = self
            .dir
            .parent()
            .expect("under the world's root")
            .join("cargo-home");
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn log(&self) -> String {
        let mut all = self.d.log();
        if let Ok(rd) = std::fs::read_dir(self.dir.join("logs")) {
            for e in rd.flatten() {
                all.push_str(&std::fs::read_to_string(e.path()).unwrap_or_default());
            }
        }
        all
    }

    fn wait_for(&self, what: &str, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !f() {
            assert!(
                Instant::now() < deadline,
                "never: {what} ({})\n{}\n{}",
                self.name,
                self.stats(),
                self.log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stop the daemon (`mmrc stop`, so its links end), waiting for it to exit.
    fn stop(&mut self) {
        if self.d.child.is_none() {
            return;
        }
        let _ = harness::run(&mut harness::rf(&self.dir, &["stop"]), "mmrc stop");
        if let Some(mut c) = self.d.child.take() {
            let deadline = Instant::now() + PATIENCE;
            while c.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            procs::resume(c.pid);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Two daemons, A and B, each a peer of the other (stopped before their dirs go).
struct Pair {
    a: Node,
    b: Node,
    /// A's way to B, when [`Setup::proxy`].
    proxy: Option<Proxy>,
    w: World,
}

/// Options for [`Pair::start_with`].
#[derive(Default)]
struct Setup<'a> {
    env_a: Vec<(&'a str, &'a str)>,
    env_b: Vec<(&'a str, &'a str)>,
    cores_b: Option<u32>,
    /// B is not started (A only).
    no_b: bool,
    /// B keeps no link to A: B serves A, but never sends it a job (nor joins it).
    b_alone: bool,
    /// A reaches B first through a [`Proxy`] ([`Pair::proxy`]).
    proxy: bool,
    /// More config lines for A, for B.
    config_a: &'a str,
    config_b: &'a str,
}

/// Every daemon here: `peer_stale` floor 1 s (the tests).
const COMMON: [(&str, &str); 1] = [("MMRC_TEST_PEER_STALE_MS", "1000")];

impl Pair {
    fn start() -> Pair {
        Pair::start_with(Setup::default())
    }

    fn start_with(s: Setup<'_>) -> Pair {
        let w = World::new();
        let (da, db) = (w.rf_dir("a"), w.rf_dir("b"));
        let (pa, pb) = (free_port(), free_port());
        Node::config(&da, 4, pa, s.config_a);
        Node::config(&db, s.cores_b.unwrap_or(4), pb, s.config_b);
        Node::farm(&[(&da, "a", pa), (&db, "b", pb)]);
        if s.b_alone {
            disable(&db, &PeerWorld::key_of(&da));
        }
        let proxy = s.proxy.then(|| {
            let proxy = Proxy::start(SocketAddr::from(([127, 0, 0, 1], pb)));
            let m = mmrc::farm::membership::Membership::open(&da, None).unwrap();
            let key = PeerWorld::key_of(&db);
            m.set_local(|l| {
                l.addresses.clear();
            });
            m.reached(&key, proxy.at);
            proxy
        });
        let mut ea: Vec<(&str, &str)> = COMMON.to_vec();
        ea.extend_from_slice(&s.env_a);
        let mut eb: Vec<(&str, &str)> = COMMON.to_vec();
        eb.extend_from_slice(&s.env_b);
        let b = if s.no_b {
            // Not started: a placeholder whose stop does nothing.
            Node {
                name: "b",
                dir: db.clone(),
                d: Daemon {
                    dir: db.clone(),
                    child: None,
                },
            }
        } else {
            Node::start("b", &db, &eb)
        };
        let a = Node::start("a", &da, &ea);
        let p = Pair { a, b, proxy, w };
        if s.b_alone {
            p.a.wait_for("A connected to B", || p.a.connected());
        } else if !s.no_b {
            p.wait_connected();
        }
        p
    }

    fn wait_connected(&self) {
        self.a.wait_for("A connected to B", || self.a.connected());
        self.b.wait_for("B connected to A", || self.b.connected());
    }

    fn checkout(&self, name: &str) -> (PathBuf, PathBuf) {
        (self.w.checkout(name), self.w.target(name))
    }
}

/// `build`'s output if it ends by `deadline`; else `None`, the build killed. For a test whose
/// point is that a build resolves within a bound: a build that never resolves fails it at the
/// bound rather than hanging for the harness's patience (20 minutes).
fn wait_by(mut build: harness::Running, deadline: Instant) -> Option<std::process::Output> {
    while build.running() {
        if Instant::now() >= deadline {
            // The whole session: cargo alone would leave its wrappers and rustcs running.
            harness::kill_tree(&mut build.child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(build.wait())
}

/// End `build`, which still runs, with its whole session ([`harness::kill_tree`]: cargo alone
/// would leave its wrappers, a parked shim and their rustcs running as orphans), and check
/// nothing of it is left: no process whose argv names its target dir `target`.
fn kill_build(build: &mut harness::Running, target: &Path) {
    harness::kill_tree(&mut build.child);
    let mut names = vec![target.to_str().unwrap().to_string()];
    if let Ok(c) = target.canonicalize() {
        names.push(c.to_str().unwrap().to_string());
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<_> = common::procs::all()
            .into_iter()
            .filter(|q| names.iter().any(|n| q.args.contains(n.as_str())))
            .collect();
        if left.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the killed build left processes running: {left:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn check(o: std::process::Output, what: &str, nodes: &[&Node]) {
    if !o.status.success() {
        let logs: Vec<String> = nodes
            .iter()
            .map(|n| format!("--- {} log\n{}", n.name, n.log()))
            .collect();
        panic!(
            "{what} failed ({}):\n{}\n{}",
            o.status,
            harness::text(&o.stderr),
            logs.join("\n")
        );
    }
}

/// Units compiled by a daemon, here or as its jobs on a peer.
fn compiles(v: &Value) -> u64 {
    compiled(v) + n(v, "remote_compiles")
}

/// Both machines build the same commit at once. Each unit compiles once across the
/// two machines: the unit's owner decides who compiles it, and the other takes the result.
#[test]
fn two_daemons_same_unit_compiled_once() {
    let p = Pair::start();
    let shim = Shim::new(&p.w.root, "none");
    let (wa, ta) = p.checkout("wa");
    let (wb, tb) = p.checkout("wb");
    let ba = spawn(&mut p.a.cargo(&wa, &ta, &shim), "build on A");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, &shim), "build on B");
    check(ba.wait(), "build on A", &[&p.a, &p.b]);
    check(bb.wait(), "build on B", &[&p.a, &p.b]);
    let (sa, sb) = (p.a.stats(), p.b.stats());
    assert_eq!(
        compiles(&sa) + compiles(&sb),
        APP_UNITS,
        "each unit once across both\nA {sa}\nB {sb}\n{:?}",
        shim.compiles()
    );
    let shared = |v: &Value| n(v, "remote_waits") + n(v, "remote_hits");
    assert!(shared(&sa) + shared(&sb) >= 1, "A {sa}\nB {sb}");
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// B built `app`; A's build of a copy takes every unit from B's store (checked
/// against A's own files) and compiles none.
#[test]
fn peer_store_hit_without_compiling() {
    let p = Pair::start();
    let shim = Shim::new(&p.w.root, "none");
    let (wb, tb) = p.checkout("wb");
    check(
        harness::run(&mut p.b.cargo(&wb, &tb, &shim), "build on B"),
        "build on B",
        &[&p.b],
    );
    let before = p.a.stats();
    let (wa, ta) = p.checkout("wa");
    check(
        harness::run(&mut p.a.cargo(&wa, &ta, &shim), "build on A"),
        "build on A",
        &[&p.a, &p.b],
    );
    let sa = p.a.stats();
    assert_eq!(compiles(&sa), 0, "{sa}");
    let misses = harness::delta(&sa, &before, "requests")
        - harness::delta(&sa, &before, "hits")
        - harness::delta(&sa, &before, "passthrough");
    assert!(misses > 0, "{sa}");
    assert_eq!(harness::delta(&sa, &before, "remote_hits"), misses, "{sa}");
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
}

/// Both stores encrypted: B serves every unit from its sealed store (opened, sent as
/// plaintext inside the farm's TLS), and A seals what it receives; nothing plain is in either
/// store. A's next build in another target dir hits its own store.
#[test]
fn peer_result_is_sealed_by_an_encrypting_receiver() {
    let p = Pair::start_with(Setup {
        config_a: "encrypt_cache = true\n",
        config_b: "encrypt_cache = true\n",
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "none");
    let (wb, tb) = p.checkout("wb");
    check(
        harness::run(&mut p.b.cargo(&wb, &tb, &shim), "build on B"),
        "build on B",
        &[&p.b],
    );
    let before = p.a.stats();
    let (wa, ta) = p.checkout("wa");
    check(
        harness::run(&mut p.a.cargo(&wa, &ta, &shim), "build on A"),
        "build on A",
        &[&p.a, &p.b],
    );
    let sa = p.a.stats();
    // Most units come from B (a first one may compile here while A still asks whether B has
    // the toolchain); what A stores is sealed either way.
    assert!(harness::delta(&sa, &before, "remote_hits") > 0, "{sa}");
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    let tc = p.w.target("again");
    check(
        harness::run(&mut p.a.cargo(&wa, &tc, &shim), "build on A again"),
        "build on A again",
        &[&p.a, &p.b],
    );
    let again = p.a.stats();
    assert_eq!(compiles(&again), compiles(&sa), "{again}");
    assert_eq!(harness::delta(&again, &sa, "remote_hits"), 0, "{again}");
    assert_eq!(run_bin(&tc, "app"), APP_OUTPUT_V1);
    let count = |p: &Path| {
        let mut todo = vec![p.to_path_buf()];
        let mut files = 0;
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_type().unwrap().is_dir() {
                    todo.push(e.path());
                } else {
                    files += 1;
                }
            }
        }
        files
    };
    for n in [&p.a, &p.b] {
        let store = n.dir.join("store");
        for part in ["blobs", "entries", "manifests"] {
            assert_eq!(count(&store.join(part)), 0, "{}: plain {part}", n.name);
        }
        assert!(count(&store.join(mmrc::store::SEALED)) > 0, "{}", n.name);
    }
}

/// B owns every pre-key; its build parks `core_lib`, and A's build waits on that flight.
fn owner_b_with_a_waiting(p: &Pair, shim: &Shim) -> (harness::Running, harness::Running) {
    let (wb, tb) = p.checkout("wb");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, shim), "build on B");
    p.b.wait_for("B's core_lib parked", || shim.parked().is_some());
    let (wa, ta) = p.checkout("wa");
    let ba = spawn(&mut p.a.cargo(&wa, &ta, shim), "build on A");
    p.a.wait_for("A waits on B's flight", || p.a.stat("remote_waits") >= 1);
    (ba, bb)
}

/// The owner dies while A waits on its flight: A's build compiles the unit
/// itself and succeeds.
#[test]
fn owner_lost_mid_flight_requester_compiles() {
    let mut p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (ba, mut bb) = owner_b_with_a_waiting(&p, &shim);
    p.b.kill();
    check(ba.wait(), "build on A", &[&p.a]);
    assert_eq!(run_bin(&p.w.target("wa"), "app"), APP_OUTPUT_V1);
    shim.kill_parked();
    kill_build(&mut bb, &p.w.target("wb"));
    p.b.stop();
}

/// The owner hangs (SIGSTOP) while A waits on its flight: A's session to it is
/// lost once no `Load` came for `peer_stale` (floor 1 s here), and A's build succeeds while B
/// is still stopped, within the 30 s `peer_stale` ceiling (a control session's `Join` has no
/// timeout of its own: the bound is `peer_stale`'s alone).
#[test]
fn hung_owner_resolves_within_peer_stale() {
    let mut p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (ba, mut bb) = owner_b_with_a_waiting(&p, &shim);
    let hung = Instant::now();
    p.b.pause();
    let out = wait_by(ba, hung + PEER_STALE_CEILING);
    let took = hung.elapsed();
    let stopped = procs::paused(p.b.pid());
    p.b.resume();
    let out = out.unwrap_or_else(|| {
        panic!(
            "A's build unresolved {took:?} after B hung (`peer_stale` ceiling \
             {PEER_STALE_CEILING:?})\n--- a log\n{}",
            p.a.log()
        )
    });
    check(out, "build on A", &[&p.a]);
    assert!(stopped, "B answered: it was not stopped throughout");
    assert_eq!(run_bin(&p.w.target("wa"), "app"), APP_OUTPUT_V1);
    kill_build(&mut bb, &p.w.target("wb"));
    p.b.stop();
}

/// The owner's leader is demoted (its rustc stopped for `stopped_for`): the owner answers
/// A's wait with `Finished{holder: None}`, and A compiles the unit while B's leader is still
/// stopped.
#[test]
fn stalled_owner_flight_releases_remote_waiters() {
    let p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![
            ("MMRC_TEST_OWNER", "self"),
            ("MMRC_TEST_STOPPED_FOR_MS", "1000"),
            ("MMRC_TEST_LIVENESS_MS", "100"),
        ],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (ba, mut bb) = owner_b_with_a_waiting(&p, &shim);
    let leader = shim.parked().unwrap();
    assert!(procs::pause(leader));
    check(ba.wait(), "build on A", &[&p.a, &p.b]);
    assert!(procs::paused(leader), "B's leader went away or on");
    let sa = p.a.stats();
    assert_eq!(n(&sa, "remote_waits"), 1, "{sa}");
    let sb = p.b.stats();
    assert!(n(&sb, "leader_demotions") >= 1, "{sb}");
    procs::resume(leader);
    kill_build(&mut bb, &p.w.target("wb"));
}

/// While A's leader waits on B's flight, a build on A that follows that leader is told the
/// compile runs on B, never "on this machine" with the leader's CPU at 0 s.
#[test]
fn owner_wait_followers_name_the_owner() {
    let p = Pair::start_with(Setup {
        env_a: vec![
            ("MMRC_TEST_OWNER", "peer"),
            ("MMRC_TEST_NOTICE_FIRST_MS", "100"),
            ("MMRC_TEST_NOTICE_EVERY_MS", "600000"),
        ],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (ba, mut bb) = owner_b_with_a_waiting(&p, &shim);
    let before = p.a.stats();
    let (wf, tf) = p.checkout("wf");
    let follower = spawn(&mut p.a.cargo(&wf, &tf, &shim), "follower build on A");
    p.a.wait_for("the follower on A told it waits", || {
        let s = p.a.stats();
        harness::delta(&s, &before, "follows") >= 1 && n(&s, "notices") >= 2
    });
    shim.release();
    let out = follower.wait();
    let said: Vec<String> = harness::text(&out.stderr)
        .lines()
        .filter(|l| l.starts_with("mmrc: core_lib: waiting"))
        .map(str::to_string)
        .collect();
    check(out, "follower build on A", &[&p.a, &p.b]);
    assert!(!said.is_empty(), "the follower was told nothing");
    for l in &said {
        assert!(l.contains(" on b"), "{l}");
        assert!(!l.contains("this machine") && !l.contains("CPU"), "{l}");
    }
    check(ba.wait(), "build on A", &[&p.a, &p.b]);
    assert_eq!(run_bin(&tf, "app"), APP_OUTPUT_V1);
    kill_build(&mut bb, &p.w.target("wb"));
}

/// B owns `core_lib`; A leads it (`Joined{Lead}`, B holds a stand-in) and parks; B's own build
/// follows the stand-in. A dies: the stand-in is dropped, B's follower compiles it itself, and
/// B's build succeeds.
#[test]
fn lost_remote_leader_owner_followers_rerun() {
    let mut p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (wa, ta) = p.checkout("wa");
    let mut ba = spawn(&mut p.a.cargo(&wa, &ta, &shim), "build on A");
    p.a.wait_for("A's core_lib parked", || shim.parked().is_some());
    let before = p.b.stats();
    let (wb, tb) = p.checkout("wb");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, &shim), "build on B");
    p.b.wait_for("B follows A's stand-in", || {
        harness::delta(&p.b.stats(), &before, "follows") >= 1
    });
    p.a.kill();
    check(bb.wait(), "build on B", &[&p.b]);
    let sb = p.b.stats();
    assert!(
        harness::delta(&sb, &before, "reelections")
            + harness::delta(&sb, &before, "follower_reruns")
            >= 1,
        "B's follower compiled it itself: {sb}"
    );
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
    shim.kill_parked();
    kill_build(&mut ba, &ta);
    p.a.stop();
}

/// The case ending a hung peer's sessions exists for: B owns `core_lib`; A leads it
/// (B holds a stand-in for it) and parks; B's own build follows the stand-in. A hangs
/// (SIGSTOP): B's session to A gets no frame for its `peer_stale` (1 s floor here), so B ends
/// the sessions A opened to it, the stand-in is dropped, and B's build succeeds while A is
/// still stopped, well within the 30 s `peer_stale` ceiling. (Without it, the stand-in stayed
/// until B's writes to A backed up: about 10 minutes.)
#[test]
fn hung_requester_releases_owner_stand_in() {
    let mut p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (wa, ta) = p.checkout("wa");
    let mut ba = spawn(&mut p.a.cargo(&wa, &ta, &shim), "build on A");
    p.a.wait_for("A's core_lib parked", || shim.parked().is_some());
    let before = p.b.stats();
    let (wb, tb) = p.checkout("wb");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, &shim), "build on B");
    p.b.wait_for("B follows A's stand-in", || {
        harness::delta(&p.b.stats(), &before, "follows") >= 1
    });
    let hung = Instant::now();
    p.a.pause();
    let out = wait_by(bb, hung + PEER_STALE_CEILING);
    let took = hung.elapsed();
    let stopped = procs::paused(p.a.pid());
    p.a.resume();
    let out = out.unwrap_or_else(|| {
        panic!(
            "B's build unresolved {took:?} after A hung (`peer_stale` ceiling \
             {PEER_STALE_CEILING:?})\n--- b log\n{}",
            p.b.log()
        )
    });
    check(out, "build on B", &[&p.b]);
    assert!(stopped, "A answered: it was not stopped throughout");
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
    kill_build(&mut ba, &ta);
    p.a.stop();
}

/// `peers[0].session_losses` of `mmrc status --json` on `n`.
fn losses(n: &Node) -> u64 {
    n.peer()
        .and_then(|p| p["session_losses"].as_u64())
        .unwrap_or(0)
}

/// An EOF on our session to a peer (our link's connection cut, or the peer restarted) is no
/// sign the peer hung: the sessions it opened to us stay up. (Ending them would cascade: each
/// side's loss would end the other's sessions.)
#[test]
fn eof_from_peer_keeps_its_sessions_to_us() {
    // Only an EOF is to end a session here: a busy machine is silent for a second at times.
    const PATIENT: [(&str, &str); 1] = [("MMRC_TEST_PEER_STALE_MS", "10000")];
    // A reaches B through a proxy first (B's sessions to A go direct).
    let mut p = Pair::start_with(Setup {
        proxy: true,
        env_a: PATIENT.to_vec(),
        env_b: PATIENT.to_vec(),
        ..Setup::default()
    });
    let steady = |what: &str, p: &Pair| {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            assert!(
                p.b.connected(),
                "{what}: B's session to A went down: {:#?}\n--- b log\n{}",
                p.b.peer(),
                p.b.log()
            );
            assert_eq!(losses(&p.b), 0, "{what}: B lost its session to A");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // A's session to B ends with EOF, and A reconnects.
    let before = losses(&p.a);
    p.proxy.as_ref().unwrap().cut();
    p.a.wait_for("A lost its session to B", || losses(&p.a) > before);
    p.a.wait_for("A back with B", || p.a.connected());
    steady("A's connection was cut", &p);
    // B restarts: A's session to it ends with EOF; the new B's session to A stays up.
    p.b.stop();
    p.b = Node::start("b", &p.b.dir.clone(), &PATIENT);
    p.wait_connected();
    steady("B restarted", &p);
}

/// Disagreeing views: each daemon takes the other for every pre-key's owner, so every `Join`
/// is answered `NotOwner` and nothing is coordinated. A wait is one hop deep: both builds
/// finish.
#[test]
fn disagreeing_views_never_deadlock() {
    let p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "peer")],
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "none");
    let (wa, ta) = p.checkout("wa");
    let (wb, tb) = p.checkout("wb");
    let ba = spawn(&mut p.a.cargo(&wa, &ta, &shim), "build on A");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, &shim), "build on B");
    check(ba.wait(), "build on A", &[&p.a, &p.b]);
    check(bb.wait(), "build on B", &[&p.a, &p.b]);
    let (sa, sb) = (p.a.stats(), p.b.stats());
    assert_eq!(n(&sa, "remote_waits") + n(&sb, "remote_waits"), 0);
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// A peer that joins mid-build moves keys to itself: the cost is at most a duplicate compile,
/// and both builds succeed with plain cargo's output.
#[test]
fn peer_joining_mid_build_only_duplicates() {
    let mut p = Pair::start_with(Setup {
        no_b: true,
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "core_lib");
    let (wa, ta) = p.checkout("wa");
    let ba = spawn(&mut p.a.cargo(&wa, &ta, &shim), "build on A");
    p.a.wait_for("A's core_lib parked", || shim.parked().is_some());
    assert!(!p.a.connected(), "B is down");
    p.b = Node::start("b", &p.w.root.join("b"), &COMMON);
    p.wait_connected();
    let (wb, tb) = p.checkout("wb");
    let bb = spawn(&mut p.b.cargo(&wb, &tb, &shim), "build on B");
    // B's build may wait on A's parked flight (A owns some keys now): release it.
    std::thread::sleep(Duration::from_millis(500));
    shim.release();
    check(ba.wait(), "build on A", &[&p.a, &p.b]);
    check(bb.wait(), "build on B", &[&p.a, &p.b]);
    let (sa, sb) = (p.a.stats(), p.b.stats());
    assert!(
        compiles(&sa) + compiles(&sb) <= 2 * APP_UNITS,
        "A {sa}\nB {sb}"
    );
    assert_eq!(run_bin(&ta, "app"), APP_OUTPUT_V1);
    assert_eq!(run_bin(&tb, "app"), APP_OUTPUT_V1);
}

/// A one-crate workspace `<root>/<name>/<krate>`.
fn solo(root: &Path, name: &str, krate: &str) -> PathBuf {
    let ws = root.join(name).join(krate);
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{krate}\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = \
             false\n\n[lib]\ndoctest = false\n\n[workspace]\n\n[profile.dev]\nincremental = \
             false\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        format!("pub fn {krate}() -> u32 {{ 7 }}\n"),
    )
    .unwrap();
    ws
}

/// A remote waiter boosts the flight it waits on: B's one slot is held by a
/// parked leader; B's leaders `l1` then `l2` queue; A's `Join` for `l2`'s unit waits on it and
/// raises it, so `l2` is admitted before `l1`. (B never sends A a job: its queue stays its
/// own.)
#[test]
fn watched_flight_is_boosted() {
    let p = Pair::start_with(Setup {
        env_a: vec![("MMRC_TEST_OWNER", "peer")],
        env_b: vec![("MMRC_TEST_OWNER", "self")],
        cores_b: Some(1),
        b_alone: true,
        ..Setup::default()
    });
    let shim = Shim::new(&p.w.root, "parked");
    let build = |node: &Node, ws: &Path, what: &str| {
        let mut c = harness::cargo(ws, &ws.join("target"), &node.dir, &["build"]);
        c.env("RUSTC", &shim.path)
            .env("CARGO_HOME", node.cargo_home());
        spawn(&mut c, what)
    };
    let parked = build(&p.b, &solo(&p.w.root, "b", "parked"), "parked on B");
    p.b.wait_for("the parked leader holds B's slot", || {
        shim.parked().is_some()
    });
    let bdir = p.b.dir.clone();
    let waiting = |k: u64| {
        let dir = bdir.clone();
        move || status_json(&dir).is_some_and(|s| s["waiting"] == k)
    };
    let l1 = build(&p.b, &solo(&p.w.root, "b", "l1"), "l1 on B");
    p.b.wait_for("l1 queued", waiting(1));
    let l2 = build(&p.b, &solo(&p.w.root, "b", "l2"), "l2 on B");
    p.b.wait_for("l2 queued", waiting(2));
    let on_a = build(&p.a, &solo(&p.w.root, "a", "l2"), "l2 on A");
    p.a.wait_for("A waits on B's l2", || p.a.stat("remote_waits") >= 1);
    shim.release();
    for b in [parked, l1, l2, on_a] {
        let what = b.what.clone();
        check(b.wait(), &what, &[&p.a, &p.b]);
    }
    let order: Vec<String> = shim
        .compiles()
        .into_iter()
        .filter(|c| c == "l1" || c == "l2")
        .collect();
    assert_eq!(order.first().map(String::as_str), Some("l2"), "{order:?}");
}

/// A peer whose `Load`s arrive with jitter (up to 8 s, ramping up over its first 60
/// `Load`s: up to about 2 s in the 20 s watched) is not taken for hung. A's floor is 1.5 s,
/// under the jitter, so only the adaptation keeps the session up: it stays up
/// for the 20 s, and its effective `peer_stale` is above the floor (and at most the 30 s
/// ceiling). A control session's heartbeats stop after the peer's `stall` (3 s here, 60 s by
/// default): from then on only its `Load`s say it is alive. (With `peer_stale` pinned at the
/// floor, the session is lost within about 15 s.)
#[test]
fn jittery_load_does_not_flap() {
    let w = World::new();
    let (da, db) = (w.rf_dir("a"), w.rf_dir("b"));
    let (pa, pb) = (free_port(), free_port());
    Node::config(&da, 4, pa, "");
    Node::config(&db, 4, pb, "");
    Node::farm(&[(&da, "a", pa), (&db, "b", pb)]);
    let _b = Node::start(
        "b",
        &db,
        &[
            ("MMRC_TEST_LOAD_JITTER_MS", "8000"),
            ("MMRC_TEST_STALL_MS", "3000"),
            // Its `Load`s come every 500 ms though A builds nothing: enough to learn from.
            ("MMRC_TEST_PEER_STALE_MS", "2000"),
        ],
    );
    let a = Node::start("a", &da, &[("MMRC_TEST_PEER_STALE_MS", "1500")]);
    a.wait_for("A connected to B", || a.connected());
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        let p = a.peer().unwrap();
        assert_eq!(p["state"], "connected", "{p}");
        assert_eq!(p["session_losses"], 0, "{p}");
        std::thread::sleep(Duration::from_millis(500));
    }
    let p = a.peer().unwrap();
    let stale = p["peer_stale_ms"].as_u64().unwrap();
    assert!((1_501..=30_000).contains(&stale), "{p}");
}

/// Peer `b` (a daemon process, not yet started, with `b_toml`) and an in-process client's dir
/// (`a`), in one farm. B keeps no link to the client: it serves it only, so the client reaches B the
/// way the test arranges and no other.
fn b_and_client(w: &PeerWorld, b_toml: &str) -> (PathBuf, PathBuf) {
    let pb = w.peer("b", b_toml);
    let pc = w.peer("a", "");
    PeerWorld::one_farm(&[(&pc.join("state"), "a"), (&pb.join("state"), "b")]);
    disable(&pb.join("state"), &PeerWorld::key_of(&pc.join("state")));
    (pb, pc)
}

/// The in-process client in `pc`, reaching peer `pb` (started) at `via`, else where it
/// listens.
fn in_process_client(
    w: &PeerWorld,
    pc: &Path,
    pb: &Path,
    via: Option<SocketAddr>,
    tweak: impl FnOnce(&mut mmrc::daemon::server::Options),
) -> Arc<mmrc::daemon::state::State> {
    let at = via.unwrap_or_else(|| PeerWorld::address(&pb.join("state")));
    PeerWorld::introduce(&pc.join("state"), &PeerWorld::key_of(&pb.join("state")), at);
    let cfg: Config = toml::from_str("cores = 4\nmin_free_bytes = 0\n").unwrap();
    w.start_in_process(pc, cfg, |o| {
        o.peer_stale = Duration::from_secs(1);
        tweak(o);
    })
}

/// B's link drops and stays down (its connections cut) for a while under the grace (30 s by
/// default, longer here than any build takes): B stays a member meanwhile, so the keys it owns
/// stay its own (requests to it fail at once), and a build in the gap compiles here without
/// waiting. Every sample is taken while the link is held down, so the gap is always sampled.
#[test]
fn owner_set_has_30s_hysteresis() {
    const GRACE: Duration = Duration::from_secs(1800);
    assert_eq!(mmrc::daemon::server::MEMBER_GRACE, Duration::from_secs(30));
    let w = PeerWorld::new();
    let (pb, pc) = b_and_client(&w, "cores = 4\n");
    let _b = w.start_daemon(&pb, &[("MMRC_TEST_MEM", harness::PLENTY_OF_MEMORY)]);
    let proxy = Proxy::start(PeerWorld::address(&pb.join("state")));
    let a = in_process_client(&w, &pc, &pb, Some(proxy.at), |o| {
        o.peer_backoff = Duration::from_millis(200);
        o.peer_backoff_max = Duration::from_millis(400);
        o.member_grace = GRACE;
    });
    wait_until("A connected to B", || !a.peers.connected().is_empty());
    let b_node = a.peers.connected()[0].node();
    let theirs: Vec<[u8; 32]> = (0..400u32)
        .map(|i| *blake3::hash(&i.to_le_bytes()).as_bytes())
        .filter(|k| rendezvous(k, &[a.node, b_node]) == b_node)
        .collect();
    assert!(!theirs.is_empty());
    let owned_by_b = |a: &mmrc::daemon::state::State| {
        theirs.iter().all(|k| match a.peers.owner(k) {
            Owner::Peer(h) => h.node() == b_node,
            Owner::Down(h) => h == "b",
            Owner::Me => false,
        })
    };
    assert!(owned_by_b(&a));
    // From here the link can't come back until the proxy is mended.
    let killed = Instant::now();
    proxy.cut();
    wait_until("A's session to B lost", || a.peers.connected().is_empty());
    // In the gap, sampled: at once, all through a build, and after it.
    let in_gap = |a: &mmrc::daemon::state::State| {
        assert!(a.peers.connected().is_empty(), "the gap ended early");
        owned_by_b(a)
    };
    assert!(in_gap(&a), "a key of B's moved at once");
    let hw = World::new();
    let ws = hw.checkout("ws");
    let shim = Shim::new(&hw.root, "none");
    let samples = std::sync::atomic::AtomicU64::new(0);
    let done = std::sync::atomic::AtomicBool::new(false);
    let moved = std::thread::scope(|s| {
        let sampler = s.spawn(|| {
            let mut moved = false;
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                moved |= !in_gap(&a);
                samples.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(10));
            }
            moved
        });
        let gap = harness::run(
            harness::cargo(&ws, &hw.target("a"), &a.paths.dir, &["build", "-p", "app"])
                .env("RUSTC", &shim.path),
            "build in the gap",
        );
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        harness::check(gap, "build in the gap");
        sampler.join().unwrap()
    });
    assert!(!moved, "a key of B's moved during the build in the gap");
    assert!(samples.into_inner() > 0);
    assert!(in_gap(&a), "a key of B's moved after the build");
    assert!(
        killed.elapsed() < GRACE,
        "the gap outran the grace: {:?}",
        killed.elapsed()
    );
    proxy.mend();
    wait_until("A back with B", || !a.peers.connected().is_empty());
    assert!(owned_by_b(&a));
    let s = a.stats.snapshot();
    let v: Value = serde_json::to_value(&s).unwrap();
    assert_eq!(n(&v, "remote_waits"), 0, "{v}");
}

/// Waking (or a network change) retries a failing link now, whatever its backoff, and from its
/// first backoff again.
#[test]
fn wake_resets_backoff() {
    let w = PeerWorld::new();
    let (pb, pc) = b_and_client(&w, "cores = 4\n");
    let _b = w.start_daemon(&pb, &[("MMRC_TEST_MEM", harness::PLENTY_OF_MEMORY)]);
    let proxy = Proxy::start_cut(PeerWorld::address(&pb.join("state")));
    let a = in_process_client(&w, &pc, &pb, Some(proxy.at), |_| {});
    // 1 s, 2 s, 4 s: the fourth failure is followed by waits of 8 s and 16 s.
    wait_until("four failed connections", || proxy.refused() >= 4);
    let (refused, nudged) = (proxy.refused(), Instant::now());
    a.peers.nudge();
    // One now and one 1 s later.
    wait_until("two more after the nudge", || {
        proxy.refused() >= refused + 2
    });
    assert!(
        nudged.elapsed() < Duration::from_secs(12),
        "{:?}",
        nudged.elapsed()
    );
    proxy.mend();
    a.peers.nudge();
    wait_until("connected once mended", || !a.peers.connected().is_empty());
}

/// The ownership override, in process: `OwnerPick::Node` names a node.
#[test]
fn owner_override_names_a_node() {
    let w = PeerWorld::new();
    let (pb, pc) = b_and_client(&w, "cores = 2\n");
    let _b = w.start_daemon(&pb, &[("MMRC_TEST_MEM", harness::PLENTY_OF_MEMORY)]);
    let a = in_process_client(&w, &pc, &pb, None, |_| {});
    wait_until("A connected", || !a.peers.connected().is_empty());
    let b_node = a.peers.connected()[0].node();
    a.opts
        .hooks
        .set_owner(Arc::new(move |_| Some(OwnerPick::Node(b_node))));
    assert!(matches!(a.peers.owner(&[3; 32]), Owner::Peer(h) if h.node() == b_node));
}
