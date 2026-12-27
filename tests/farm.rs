//! The farm monitor end to end: in-process daemons in one farm, each claiming its own host
//! name and host triple (a mixed macOS/Linux farm on one machine).
//! Summaries both ways, relays, details, every action, view-only rules, an older peer's stub,
//! privacy, the upgrade's wiring with an injected runner (never a real `cargo install`), and
//! the 50-machine operator's bandwidth.

use crate::common;

use common::loopback::{PeerWorld, disable, plenty_of_memory};
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::{Daemon, Options};
use mmrc::daemon::state::State;
use mmrc::farm::book::{FarmView, Link, Row};
use mmrc::farm::serve::control;
use mmrc::farm::upgrade::Target;
use mmrc::farm::{Action, FarmControl, FarmControlReply, arch_text};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert (relays come every 5 s).
const PATIENCE: Duration = Duration::from_secs(60);

const MAC: &str = "aarch64-apple-darwin";
const LINUX: &str = "x86_64-unknown-linux-gnu";

fn wait_for<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A peer's config file: 4 cores, 2 served, a store that keeps what it gets on a full temp
/// volume.
fn peer_toml(extra: &str) -> String {
    format!("cores = 4\nserve_slots = 2\nmin_free_bytes = 0\n{extra}\n")
}
/// Peer dir `name` (member `name`), its daemon not started.
fn peer_dir(w: &PeerWorld, name: &str, extra: &str) -> PathBuf {
    w.peer(name, &peer_toml(extra))
}

/// Start the peer in dir `p` in process, as machine `host` of `triple`.
fn run_peer(
    w: &PeerWorld,
    p: &Path,
    host: &str,
    triple: &str,
    tweak: impl FnOnce(&mut Options),
) -> Arc<State> {
    let text = std::fs::read_to_string(common::harness::config_in(&p.join("home"))).unwrap();
    let cfg: Config = toml::from_str(&text).unwrap();
    let (host, triple) = (host.to_string(), triple.to_string());
    w.start_in_process(p, cfg, move |o| {
        o.hooks.set_host(&host);
        o.hooks.set_host_triple(&triple);
        tweak(o);
    })
}
/// The viewer dir `<root>/<dir>` and peer dirs `peers` made one farm (each a member by its
/// dir's name). The peers keep no link to the viewer: it is their client only.
fn farm(w: &PeerWorld, dir: &str, peers: &[&Path]) -> PathBuf {
    let v = w.root.path().join(dir);
    let mut all: Vec<(PathBuf, String)> = vec![(v.clone(), dir.to_string())];
    for p in peers {
        let name = p.file_name().unwrap().to_str().unwrap().to_string();
        all.push((p.join("state"), name));
    }
    let named: Vec<(&Path, &str)> = all.iter().map(|(d, n)| (d.as_path(), n.as_str())).collect();
    PeerWorld::one_farm(&named);
    let vk = PeerWorld::key_of(&v);
    for p in peers {
        disable(&p.join("state"), &vk);
    }
    v
}
/// The viewer daemon in `<root>/<dir>` (made by [`farm`]), machine `host` of `triple`,
/// linking to `peers`: each a started peer's dir, or a dead address, and whether it sends
/// work there.
fn viewer(
    w: &PeerWorld,
    dir: &str,
    host: &str,
    triple: &str,
    peers: &[(&Path, bool)],
    tweak: impl FnOnce(&mut Options),
) -> Daemon {
    let dir = w.root.path().join(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (p, send) in peers {
        let state = p.join("state");
        let key = PeerWorld::key_of(&state);
        let at = if state.join("daemon.sock").exists() {
            PeerWorld::address(&state)
        } else {
            dead_address()
        };
        PeerWorld::introduce(&dir, &key, at);
        if !send {
            let m = mmrc::farm::membership::Membership::open(&dir, None).unwrap();
            let id: String = key.iter().map(|b| format!("{b:02x}")).collect();
            m.set_local(|l| {
                l.send_off.insert(id);
            });
        }
    }
    let paths = Paths {
        socket: dir.join("daemon.sock"),
        config_file: dir.join("none.toml"),
        dir,
    };
    let mut o = Options::for_paths(&paths);
    o.test_mem = Some(plenty_of_memory());
    o.farm_port = Some(0);
    o.hooks.set_host(host);
    o.hooks.set_host_triple(triple);
    tweak(&mut o);
    let mut cfg = Config {
        cores: Some(4),
        ..Config::default()
    };
    common::inproc::isolate(&mut cfg, &paths);
    w.hold(Daemon::new(&paths, cfg, o))
}

/// A free port on 127.0.0.1 nothing listens on.
fn dead_address() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}
fn view(st: &State) -> FarmView {
    match control(st, FarmControl::View) {
        FarmControlReply::View(v) => *v,
        other => panic!("{other:?}"),
    }
}

fn row(v: &FarmView, name: &str) -> Option<Row> {
    v.rows.iter().find(|r| r.name == name).cloned()
}

/// `name`'s row once it has a live summary (`link`).
fn live_row(st: &State, name: &str, link: Link) -> Row {
    wait_for(&format!("{name} as {link:?}"), || {
        row(&view(st), name).filter(|r| r.link == link && !r.summary.version.is_empty())
    })
}

fn act(st: &State, machine: &str, action: Action) -> FarmControlReply {
    control(
        st,
        FarmControl::Act {
            machine: machine.into(),
            action,
            from: mmrc::farm::asker("the farm test"),
        },
    )
}

fn done(r: FarmControlReply) -> String {
    match r {
        FarmControlReply::Done(t) => t,
        other => panic!("not done: {other:?}"),
    }
}

fn refused(r: FarmControlReply) -> String {
    match r {
        FarmControlReply::Refused(t) => t,
        other => panic!("not refused: {other:?}"),
    }
}

/// An upgrade runner that records what it is asked: the target says it runs an older
/// mmrc until it is upgraded, then the viewer's build. With `hold` set, asking the target
/// waits until it is cleared (an upgrade under way).
struct FakeRunner {
    here: String,
    calls: Mutex<Vec<String>>,
    hold: std::sync::atomic::AtomicBool,
}

impl FakeRunner {
    fn new(here: &str) -> FakeRunner {
        FakeRunner {
            here: here.into(),
            calls: Mutex::new(Vec::new()),
            hold: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn log(&self, t: &Target, step: &str, input: bool) {
        self.calls.lock().unwrap().push(format!(
            "{}:{step}{}",
            t.host,
            if input { "<" } else { "" }
        ));
    }
}

impl mmrc::farm::upgrade::Runner for FakeRunner {
    fn facts(&self, t: Option<&Target>) -> Result<(String, u32), String> {
        Ok(match t {
            None => (
                self.here.clone(),
                if self.here.starts_with("Darwin") {
                    15
                } else {
                    0
                },
            ),
            Some(t) if t.host.starts_with("mac") => ("Darwin arm64".into(), 15),
            Some(_) => ("Linux x86_64".into(), 0),
        })
    }
    fn login_env(&self, _: &Target) -> Result<mmrc::farm::upgrade::LoginEnv, String> {
        Ok(mmrc::farm::upgrade::LoginEnv::default())
    }
    fn run(
        &self,
        t: &Target,
        what: &str,
        words: &[&str],
        _env: &mmrc::farm::upgrade::Env,
        input: Option<std::fs::File>,
    ) -> Result<String, String> {
        let line = words.join(" ");
        let step = if line.contains("--path") {
            "source"
        } else if words[0] == "tar" {
            "unpack"
        } else if what == "asking its mmrc version" {
            "probe"
        } else if what == "asking its mmrc config" {
            "config"
        } else if line.contains("--version") {
            "version"
        } else if line.contains("service refresh") {
            "refresh"
        } else if line.contains("setup") {
            "setup"
        } else {
            "other"
        };
        self.log(t, step, input.is_some());
        match step {
            "probe" => {
                while self.hold.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(format!(
                    "mmrc 0.0.1 (b-old)\npeer protocol {}\n",
                    mmrc::remote::proto::PEER_PROTOCOL - 1
                ))
            }
            "config" => Ok("{\"config\": {\"remote_admin\": true}}".into()),
            _ => Ok(format!("mmrc 1.0.0 ({})", mmrc::build())),
        }
    }
    fn service(&self, _: &Target) -> Result<String, String> {
        Ok(String::new())
    }
    fn place(&self, t: &Target, _: &str, _: std::fs::File) -> Result<PathBuf, String> {
        self.log(t, "copy", true);
        Ok(PathBuf::from(&t.bin).with_file_name("mmrc.new.fake"))
    }
    fn swap(&self, t: &Target, _: &Path) -> Result<(), String> {
        self.log(t, "swap", false);
        Ok(())
    }
    fn discard(&self, t: &Target, _: &Path) {
        self.log(t, "discard", false);
    }
    fn bin(&self) -> Option<String> {
        Some("/home/t/.cargo/bin/mmrc".into())
    }
    fn own_binary(&self) -> Result<std::fs::File, String> {
        std::fs::File::open(std::env::current_exe().unwrap()).map_err(|e| e.to_string())
    }
    fn source_tar(&self) -> Result<std::fs::File, String> {
        std::fs::File::open(std::env::current_exe().unwrap()).map_err(|e| e.to_string())
    }
}

/// Ruling 9's mixed farm, from a viewer of either OS: an operator machine with two
/// manage-only peers, one reporting Linux, one macOS. Summaries go both ways with
/// the triple and ARCH; details, log and doctor round-trip; every action round-trips on both;
/// the upgrade picks the binary copy for the same platform and the source elsewhere.
#[test]
fn mixed_farm_round_trips_from_either_os() {
    for (viewer_triple, here) in [(MAC, "Darwin arm64"), (LINUX, "Linux x86_64")] {
        let w = PeerWorld::new();
        let lp = peer_dir(&w, "linux", "");
        let mp = peer_dir(&w, "mac", "labels = [\"desk\"]");
        farm(&w, "ops", &[&lp, &mp]);
        let runner = Arc::new(FakeRunner::new(here));
        let (r1, r2) = (runner.clone(), runner.clone());
        let linux = run_peer(&w, &lp, "linux", LINUX, move |o| {
            o.hooks.set_upgrade_runner(r1);
        });
        let mac = run_peer(&w, &mp, "mac", MAC, move |o| {
            o.hooks.set_upgrade_runner(r2);
        });
        let v = viewer(
            &w,
            "ops",
            "ops",
            viewer_triple,
            &[(&lp, false), (&mp, false)],
            |_| {},
        );
        let st = v.state();
        // Manage-only peers take no work, but have sessions.
        let lrow = live_row(st, "linux", Link::Peer);
        let mrow = live_row(st, "mac", Link::Peer);
        assert!(
            st.peers.connected().is_empty(),
            "send = false: no work goes there"
        );
        assert_eq!(st.peers.sessions().len(), 2);
        assert_eq!(lrow.summary.host_triple, LINUX);
        assert_eq!(arch_text(&lrow.summary.host_triple), "x86_64 Linux");
        assert_eq!(arch_text(&mrow.summary.host_triple), "arm64 macOS");
        assert_eq!(mrow.summary.labels, ["desk"]);
        assert!(lrow.manageable && mrow.manageable);
        let me = row(&view(st), "ops").unwrap();
        assert_eq!(me.link, Link::Me);
        assert_eq!(me.summary.host_triple, viewer_triple);
        // Optional figures are present or a dash, on both OSes; slots are the machine's own
        // compile slots (its `cores`).
        assert_eq!(lrow.summary.slots_total, 4);
        assert!(
            lrow.summary
                .cpu_cores
                .as_ref()
                .is_none_or(|c| !c.is_empty())
        );
        // The other way: each peer sees the viewer as its client (its `Alive`s).
        for p in [&linux, &mac] {
            let c = live_row(p, "ops", Link::Client);
            assert_eq!(c.summary.host_triple, viewer_triple);
            assert!(!c.manageable, "a client is view-only from the server");
        }
        let json = mmrc::farm::view::view_json(&view(st)).to_string();
        assert!(json.contains("\"arch\":\"x86_64 Linux\""), "{json}");
        for (name, peer) in [("linux", &linux), ("mac", &mac)] {
            match control(
                st,
                FarmControl::Details {
                    machine: name.into(),
                },
            ) {
                FarmControlReply::Details(_) => {}
                other => panic!("{other:?}"),
            }
            assert!(matches!(
                control(
                    st,
                    FarmControl::Log {
                        machine: name.into(),
                        lines: 10
                    }
                ),
                FarmControlReply::Log(_)
            ));
            let e = refused(control(
                st,
                FarmControl::Doctor {
                    machine: name.into(),
                },
            ));
            assert!(e.contains("inside another program"), "{e}");
            // Serve off: no capacity shown, who set it shown; then on again.
            done(act(st, name, Action::Serve(false)));
            assert!(!peer.farm.serving(peer));
            let r = wait_for("serve off seen", || {
                row(&view(st), name).filter(|r| r.state == "serve off")
            });
            assert_eq!(r.summary.serve.by.as_deref(), Some("ops"));
            done(act(st, name, Action::Serve(true)));
            done(act(st, name, Action::Send(false)));
            assert!(!peer.peers.sending());
            done(act(st, name, Action::Send(true)));
            let e = refused(act(st, name, Action::Cancel(999)));
            assert!(e.contains("no job 999"), "{e}");
            let t = done(act(
                st,
                name,
                Action::Slots {
                    cores: Some(3),
                    serve_slots: Some(1),
                },
            ));
            assert!(t.contains("reloaded"), "{t}");
            // Where its files are stays there.
            let home = w.root.path().display().to_string();
            assert!(!t.contains(&home), "{t}");
            assert_eq!(peer.cfg().cores(), 3);
            assert_eq!(peer.cfg().serve_slots(), 1);
            // The peer's link to the viewer: on, then off again.
            let ops: String = st
                .membership
                .key()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            done(act(
                st,
                name,
                Action::Peer {
                    host: "ops".into(),
                    enabled: true,
                },
            ));
            assert!(!peer.membership.local().disabled.contains(&ops));
            done(act(
                st,
                name,
                Action::Peer {
                    host: "ops".into(),
                    enabled: false,
                },
            ));
            assert!(peer.membership.local().disabled.contains(&ops));
            done(act(st, name, Action::Reload));
            done(act(st, name, Action::Tidy));
            assert!(done(act(st, name, Action::ClearCache)).contains("cache cleared"));
        }
        // Upgrade: the same platform gets the binary, the other one the source.
        for name in ["linux", "mac"] {
            done(control(
                st,
                FarmControl::Upgrade {
                    machine: name.into(),
                },
            ));
            wait_for("upgraded", || {
                row(&view(st), name).filter(|r| r.state.starts_with("upgraded"))
            });
        }
        let calls = runner.calls.lock().unwrap().clone();
        let mac_viewer = viewer_triple == MAC;
        assert_eq!(
            calls.contains(&"mac:copy<".to_string()),
            mac_viewer,
            "{calls:?}"
        );
        assert_eq!(
            calls.contains(&"linux:unpack<".to_string())
                && calls.contains(&"linux:source".to_string()),
            mac_viewer,
            "{calls:?}"
        );
        assert_eq!(
            calls.contains(&"linux:copy<".to_string()),
            !mac_viewer,
            "{calls:?}"
        );
        assert_eq!(
            calls.contains(&"mac:source".to_string()),
            !mac_viewer,
            "{calls:?}"
        );
        // Only mmrc's own pieces are refreshed; setup never runs there.
        assert!(calls.contains(&"linux:refresh".to_string()), "{calls:?}");
        assert!(!calls.iter().any(|c| c.ends_with(":setup")), "{calls:?}");
        // Restart, last: a daemon inside another program is not stopped; any other, one
        // started by hand too, is answered, then replaced.
        let e = refused(act(st, "linux", Action::Restart));
        assert!(e.contains("inside another program"), "{e}");
        assert!(linux.farm.serving(&linux), "still up");
        let _ = linux.started_by.set(mmrc::protocol::StartedBy::Foreground);
        let _ = mac.started_by.set(mmrc::protocol::StartedBy::Launchd);
        for name in ["linux", "mac"] {
            let t = done(act(st, name, Action::Restart));
            assert!(t.contains("restarting"), "{t}");
        }
        // In a test the daemons live in this process: the drain ends their serve loop, so
        // their sockets take no new connection (a real daemon exits, and its service starts
        // it again on the next one).
        for p in [&lp, &mp] {
            let sock = p.join("state/daemon.sock");
            wait_for("the restarted peer stops accepting", || {
                mmrc::sys::net::UnixStream::connect(&sock)
                    .is_err()
                    .then_some(())
            });
        }
        drop(v);
    }
}

/// One hop of relay: two viewers of one hub see each other through it, once, view-only;
/// the hub's own row is never duplicated.
#[test]
fn relayed_machines_show_once_and_view_only() {
    let w = PeerWorld::new();
    let hp = peer_dir(&w, "hub", "");
    let (d1, d2) = (w.root.path().join("one"), w.root.path().join("two"));
    PeerWorld::one_farm(&[(&d1, "one"), (&hp.join("state"), "hub"), (&d2, "two")]);
    let (k1, k2) = (PeerWorld::key_of(&d1), PeerWorld::key_of(&d2));
    // The hub is their server only, and one and two never link to each other: each sees the
    // other through the hub only.
    disable(&hp.join("state"), &k1);
    disable(&hp.join("state"), &k2);
    disable(&d1, &k2);
    disable(&d2, &k1);
    let hub = run_peer(&w, &hp, "hub", LINUX, |_| {});
    let one = viewer(&w, "one", "one", MAC, &[(&hp, true)], |_| {});
    let two = viewer(&w, "two", "two", LINUX, &[(&hp, true)], |_| {});
    live_row(hub.as_ref(), "one", Link::Client);
    live_row(hub.as_ref(), "two", Link::Client);
    let r = wait_for("two through the hub", || {
        row(&view(one.state()), "two").filter(|r| matches!(r.link, Link::Via(_)))
    });
    assert_eq!(r.link, Link::Via("hub".into()));
    assert!(!r.manageable);
    assert_eq!(arch_text(&r.summary.host_triple), "x86_64 Linux");
    assert_eq!(
        r.summary.cpu_cores, None,
        "relayed rows carry no per-core figures"
    );
    let v = view(one.state());
    for name in ["one", "two", "hub"] {
        assert_eq!(
            v.rows.iter().filter(|r| r.name == name).count(),
            1,
            "{name} once: {v:?}"
        );
    }
    let e = refused(act(one.state(), "two", Action::Serve(false)));
    assert!(e.contains("relayed by hub: view-only"), "{e}");
    let e = refused(control(
        one.state(),
        FarmControl::Upgrade {
            machine: "two".into(),
        },
    ));
    assert!(e.contains("relayed by hub: view-only"), "{e}");
    let up = FarmControl::Upgrade {
        machine: "one".into(),
    };
    let e = refused(control(hub.as_ref(), up));
    assert!(e.contains("not this machine to it: view-only"), "{e}");
    live_row(two.state(), "one", Link::Via("hub".into()));
}

/// `remote_admin = false` makes a machine view-only from elsewhere; an older peer is a stub
/// row that can be upgraded; nothing a session carries names a full path.
#[test]
fn view_only_old_peers_and_privacy() {
    let w = PeerWorld::new();
    let sp = peer_dir(&w, "team", "remote_admin = false");
    let op = peer_dir(&w, "old", "");
    farm(&w, "ops", &[&sp, &op]);
    let _shared = run_peer(&w, &sp, "team", LINUX, |_| {});
    let _old = run_peer(&w, &op, "old", MAC, |o| {
        o.hooks
            .set_peer_protocol(mmrc::remote::proto::PEER_PROTOCOL - 1);
    });
    let v = viewer(&w, "ops", "ops", MAC, &[(&sp, false), (&op, false)], |_| {});
    let st = v.state();
    let r = live_row(st, "team", Link::Peer);
    assert!(!r.manageable);
    let e = refused(act(st, "team", Action::Serve(false)));
    assert!(
        e.contains("view-only") && e.contains("remote_admin = false"),
        "{e}"
    );
    let details = match control(
        st,
        FarmControl::Details {
            machine: "team".into(),
        },
    ) {
        FarmControlReply::Details(d) => d,
        other => panic!("{other:?}"),
    };
    let stub = wait_for("the old peer's stub", || {
        row(&view(st), "old").filter(|r| r.link == Link::Stub && r.state.contains("older"))
    });
    assert_eq!(stub.state, "older mmrc");
    assert!(stub.manageable, "an older peer can be upgraded from here");
    assert_eq!(stub.summary.problems[0].code, "old_protocol");
    // Privacy: no full path of any machine in the view or the details.
    let text = format!(
        "{}{}",
        mmrc::farm::view::view_json(&view(st)),
        serde_json::to_string(&details).unwrap()
    );
    let root = w.root.path().to_str().unwrap().to_string();
    let root_real = w.root.path().canonicalize().unwrap();
    for p in [root.as_str(), root_real.to_str().unwrap()] {
        assert!(!text.contains(p), "a path crossed: {p} in {text}");
    }
    let home = std::env::var("HOME").unwrap_or_default();
    if home.len() > 1 {
        assert!(!text.contains(&home), "the home dir crossed: {text}");
    }
}

/// A peer refused for a NEWER peer protocol is no upgrade candidate: its
/// stub says this machine is the older one, is not manageable, and an upgrade of it is
/// refused before anything runs on it (never a downgrade).
#[test]
fn newer_peer_is_never_offered_an_upgrade() {
    let w = PeerWorld::new();
    let np = peer_dir(&w, "newer", "");
    farm(&w, "ops", &[&np]);
    let runner = Arc::new(FakeRunner::new("Darwin arm64"));
    let r2 = runner.clone();
    let _newer = run_peer(&w, &np, "newer", MAC, move |o| {
        o.hooks
            .set_peer_protocol(mmrc::remote::proto::PEER_PROTOCOL + 1);
        o.hooks.set_upgrade_runner(r2);
    });
    let v = viewer(&w, "ops", "ops", MAC, &[(&np, false)], |_| {});
    let st = v.state();
    let stub = wait_for("the newer peer's stub", || {
        row(&view(st), "newer").filter(|r| r.link == Link::Stub && r.state.contains("newer"))
    });
    assert!(!stub.manageable, "a newer peer is not upgraded from here");
    // What a build is told: the peer, and that this machine is the one to upgrade.
    assert_eq!(
        st.peers.refused(),
        vec![("newer".to_string(), mmrc::protocol::Age::Newer)]
    );
    assert_eq!(stub.summary.problems[0].code, "new_protocol");
    assert!(
        !stub.summary.problems[0].fix.contains("farm upgrade"),
        "{:?}",
        stub.summary.problems
    );
    assert!(
        stub.summary.version.is_empty(),
        "its old Welcome's version is not shown"
    );
    let e = refused(control(
        st,
        FarmControl::Upgrade {
            machine: "newer".into(),
        },
    ));
    assert!(e.contains("never a downgrade"), "{e}");
    assert!(runner.calls.lock().unwrap().is_empty());
}

/// A peer that accepts this machine but runs an older build of the same protocol and wire is
/// upgraded to this build once its session is up, as an older protocol is on a refusal; a
/// peer of a later build, or of this one, is not.
#[test]
fn an_accepted_peer_of_an_older_build_is_upgraded() {
    let w = PeerWorld::new();
    let op = peer_dir(&w, "mac-old", "");
    let np = peer_dir(&w, "mac-new", "");
    farm(&w, "ops", &[&op, &np]);
    let runner = Arc::new(FakeRunner::new("Darwin arm64"));
    let (r1, r2) = (runner.clone(), runner.clone());
    let _old = run_peer(&w, &op, "mac-old", MAC, move |o| {
        o.hooks.set_build_time(mmrc::build_time() - 1);
        o.hooks.set_upgrade_runner(r1);
    });
    let _new = run_peer(&w, &np, "mac-new", MAC, move |o| {
        o.hooks.set_build_time(mmrc::build_time() + 1);
        o.hooks.set_upgrade_runner(r2);
    });
    let v = viewer(&w, "ops", "ops", MAC, &[(&op, false), (&np, false)], |_| {});
    let st = v.state();
    live_row(st, "mac-old", Link::Peer);
    live_row(st, "mac-new", Link::Peer);
    let calls = || runner.calls.lock().unwrap().clone();
    wait_for("the older peer upgraded", || {
        calls()
            .contains(&"mac-old:version".to_string())
            .then_some(())
    });
    let all = calls();
    assert!(all.contains(&"mac-old:copy<".to_string()), "{all:?}");
    assert!(!all.iter().any(|c| c.starts_with("mac-new:")), "{all:?}");
}

/// A machine upgrades itself, one upgrade at a time; one whose daemon is down can't be asked,
/// and its row says so.
#[test]
fn upgrades_run_once_at_a_time_and_need_the_machine_up() {
    let w = PeerWorld::new();
    let up_dir = peer_dir(&w, "mac-up", "");
    let gone = peer_dir(&w, "down", "");
    farm(&w, "ops", &[&up_dir, &gone]);
    let runner = Arc::new(FakeRunner::new("Darwin arm64"));
    let r2 = runner.clone();
    let _up = run_peer(&w, &up_dir, "mac-up", MAC, move |o| {
        o.hooks.set_upgrade_runner(r2);
    });
    let v = viewer(
        &w,
        "ops",
        "ops",
        MAC,
        &[(&up_dir, false), (&gone, false)],
        |_| {},
    );
    let st = v.state();
    live_row(st, "mac-up", Link::Peer);
    let stub = wait_for("the down peer's stub", || {
        row(&view(st), "down").filter(|r| r.link == Link::Stub)
    });
    assert!(stub.manageable, "a down peer is no view-only one: {stub:?}");
    let up = |machine: &str| {
        control(
            st,
            FarmControl::Upgrade {
                machine: machine.into(),
            },
        )
    };
    done(up("down"));
    let r = wait_for("the down peer's upgrade failed", || {
        row(&view(st), "down").filter(|r| r.state.starts_with("upgrade failed"))
    });
    assert!(r.state.contains("did not answer"), "{}", r.state);
    runner.hold.store(true, std::sync::atomic::Ordering::SeqCst);
    done(up("mac-up"));
    let e = refused(up("mac-up"));
    assert!(e.contains("being upgraded already"), "{e}");
    runner
        .hold
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let r = wait_for("upgraded", || {
        row(&view(st), "mac-up").filter(|r| r.state.starts_with("upgraded"))
    });
    assert_eq!(r.state, "upgraded");
    let probes = runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.ends_with(":probe"))
        .count();
    assert_eq!(probes, 1, "one upgrade ran");
    assert!(
        runner
            .calls
            .lock()
            .unwrap()
            .contains(&"mac-up:copy<".to_string()),
        "{:?}",
        runner.calls.lock().unwrap()
    );
    // Ended: another may start.
    done(up("mac-up"));
}

/// Whether this Mac lets a process have few threads (2,048 on GitHub's; the machines of a farm
/// all in one process take four times that). It then runs a smaller farm.
fn few_threads() -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.num_taskthreads"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .is_some_and(|most: u32| most < 10_000)
}

/// Ruling 3 at scale: one operator machine with 50 manage-only peers, and 25 more entries for
/// machines that are off (their problems ride every `Alive`). Each session (a
/// `Load` and an `Alive` per 500 ms, relays at most every 5 s) stays under 10 KB/s, and every
/// machine is in the view.
#[test]
fn fifty_manage_only_peers_stay_under_budget() {
    let _ = mmrc::daemon::server::raise_nofile_limit();
    // On few cores the daemons of 50 take the time of the tests beside this one.
    let small = std::thread::available_parallelism().is_ok_and(|n| n.get() < 8);
    let (n, off) = if small || few_threads() {
        (15, 5)
    } else {
        (50, 25)
    };
    let w = PeerWorld::new();
    let mut dirs = Vec::new();
    for i in 0..off {
        dirs.push(peer_dir(&w, &format!("off-{i:02}"), ""));
    }
    for i in 0..n {
        dirs.push(peer_dir(&w, &format!("p{i:02}"), ""));
    }
    let all: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    farm(&w, "ops", &all);
    let mut peers = Vec::new();
    for (i, p) in dirs[off..].iter().enumerate() {
        let triple = if i % 2 == 0 { LINUX } else { MAC };
        let name = p.file_name().unwrap().to_str().unwrap();
        peers.push(run_peer(&w, p, name, triple, |_| {}));
    }
    let links: Vec<(&Path, bool)> = all.iter().map(|p| (*p, false)).collect();
    let v = viewer(&w, "ops", "ops", MAC, &links, |_| {});
    let st = v.state();
    wait_for("all the machines live", || {
        let v = view(st);
        let live = v
            .rows
            .iter()
            .filter(|r| r.link == Link::Peer && !r.summary.version.is_empty())
            .count();
        (live == n).then_some(())
    });
    // The machines that are off are in the operator's summary, which every `Alive` carries.
    wait_for("the operator's unreachable problem", || {
        row(&view(&peers[0]), "ops").filter(|r| {
            r.summary
                .problems
                .iter()
                .filter(|p| p.code == "unreachable")
                .count()
                > 0
        })
    });
    // Each peer sees the operator, 49 others through it (one hop), and the members that are
    // off.
    let pv = wait_for("a peer sees the farm through the operator", || {
        let v = view(&peers[0]);
        let via = v
            .rows
            .iter()
            .filter(|r| matches!(r.link, Link::Via(_)))
            .count();
        (v.rows.len() == n + 1 + off && via == n - 1).then_some(v)
    });
    assert_eq!(
        pv.rows
            .iter()
            .filter(|r| matches!(r.link, Link::Via(_)))
            .count(),
        n - 1
    );
    let count = |i: usize| st.opts.hooks.counted(&format!("farm_bytes:p{i:02}"));
    let before: Vec<u64> = (0..n).map(count).collect();
    let started = Instant::now();
    std::thread::sleep(Duration::from_secs(12));
    let secs = started.elapsed().as_secs_f64();
    let mut worst = 0f64;
    for (i, b) in before.iter().enumerate() {
        let rate = (count(i) - b) as f64 / secs;
        worst = worst.max(rate);
    }
    eprintln!("farm scale: worst session {worst:.0} B/s over {secs:.1} s ({n} peers)");
    assert!(worst > 0.0, "the sessions carried summaries");
    assert!(worst < 10_000.0, "a session carried {worst:.0} B/s");
}

/// A machine whose own member does not answer sends no path, in its summary's problems or its
/// details' network states.
#[test]
fn failing_peers_send_no_path() {
    let w = PeerWorld::new();
    let hp = peer_dir(&w, "hub", "");
    let gone = peer_dir(&w, "gone", "");
    farm(&w, "ops", &[&hp, &gone]);
    PeerWorld::introduce(
        &hp.join("state"),
        &PeerWorld::key_of(&gone.join("state")),
        dead_address(),
    );
    let _hub = run_peer(&w, &hp, "hub", LINUX, |_| {});
    let v = viewer(&w, "ops", "ops", MAC, &[(&hp, false)], |_| {});
    let st = v.state();
    // The problem and the member's network state, read until both say unreachable.
    let (hub, details) = wait_for("the hub's unreachable problem and state", || {
        let hub = row(&view(st), "hub").filter(|r| {
            r.summary
                .problems
                .iter()
                .any(|p| p.code == "unreachable" && p.text.contains("gone"))
        })?;
        let details = match control(
            st,
            FarmControl::Details {
                machine: "hub".into(),
            },
        ) {
            FarmControlReply::Details(d) => d,
            other => panic!("{other:?}"),
        };
        let net = details
            .network
            .iter()
            .find(|n| n.machine == "gone")
            .expect("the hub's member");
        net.state
            .starts_with("unreachable")
            .then_some((hub, details))
    });
    let text = format!(
        "{}{}",
        serde_json::to_string(&hub.summary).unwrap(),
        serde_json::to_string(&details).unwrap(),
    );
    let root = w.root.path().to_str().unwrap().to_string();
    let root_real = w.root.path().canonicalize().unwrap();
    for p in [root.as_str(), root_real.to_str().unwrap()] {
        assert!(!text.contains(p), "a path crossed: {p} in {text}");
    }
}
