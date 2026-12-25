//! A machine's PIN end to end: in-process daemons of one farm over loopback; a member that
//! hasn't proved the PIN gets no work, lookups or requests served, tries are limited, and a
//! new PIN is proved again. A daemon whose loopback interface the test hook marks direct asks
//! it on its main listener and on that interface's own alike.

use crate::common;

use common::loopback::PeerWorld;
use mmrc::config::Paths;
use mmrc::daemon::server::Options;
use mmrc::daemon::state::State;
use mmrc::farm::membership::Membership;
use mmrc::farm::serve::control;
use mmrc::farm::{FarmControl, FarmControlReply};
use mmrc::net::identity::{Identity, node_of};
use mmrc::net::tls;
use mmrc::protocol::{
    Channel, ClientMsg, Hello, HelloReply, read_frame, read_hello_reply, write_frame, write_hello,
};
use mmrc::remote::proto::{PeerHello, PeerReply, Purpose};
use mmrc::remote::transport::{ConnectError, Link, LinkOpts, LinkTarget};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU16;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(60);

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

fn machine(w: &PeerWorld, name: &str) -> (PathBuf, Arc<State>) {
    let p = w.loner(name, "");
    let st = w.start_in_process(&p, mmrc::config::Config::default(), |_| {});
    (p, st)
}

fn done(r: FarmControlReply) -> String {
    match r {
        FarmControlReply::Done(t) => t,
        other => panic!("{other:?}"),
    }
}

fn refused(r: FarmControlReply) -> String {
    match r {
        FarmControlReply::Refused(t) => t,
        other => panic!("{other:?}"),
    }
}

/// Alpha and beta in one farm, each connected to the other.
fn farm(w: &PeerWorld) -> (Arc<State>, Arc<State>) {
    let (pa, a) = machine(w, "alpha");
    let (_pb, b) = machine(w, "beta");
    let t = done(control(&a, FarmControl::Invite));
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    let at = vec![PeerWorld::address(&Path::new(&pa).join("state")).to_string()];
    done(control(&b, FarmControl::Join { code, at }));
    state_of(&b, "alpha", "connected");
    state_of(&a, "beta", "connected");
    (a, b)
}

/// Wait until `st` shows peer `host` in a state starting with `want`.
fn state_of(st: &State, host: &str, want: &str) {
    wait_for(&format!("{host} {want}"), || {
        st.peers
            .status()
            .iter()
            .any(|s| s.host == host && s.state.starts_with(want))
            .then_some(())
    });
}

fn set_pin(st: &State, pin: &str) -> FarmControlReply {
    control(
        st,
        FarmControl::Pin {
            pin: Some(pin.into()),
        },
    )
}

fn enter(st: &State, machine: &str, pin: &str) -> FarmControlReply {
    control(
        st,
        FarmControl::PinEnter {
            machine: machine.into(),
            pin: pin.into(),
        },
    )
}

#[test]
fn a_pin_gates_a_member_until_it_proves_it() {
    let w = PeerWorld::new();
    let (a, b) = farm(&w);
    assert!(refused(set_pin(&a, "12345")).contains("6 or more digits"));
    assert!(done(set_pin(&a, "246810")).starts_with("PIN on"));
    // Beta sees alpha but sends it nothing.
    state_of(
        &b,
        "alpha",
        "PIN needed over local network: mmrc farm pin enter alpha",
    );
    assert!(b.peers.connected().is_empty());
    let e = refused(control(
        &b,
        FarmControl::Details {
            machine: "alpha".into(),
        },
    ));
    assert!(!e.is_empty());
    // Alpha still uses beta: the PIN is alpha's own.
    assert_eq!(a.peers.connected().len(), 1);
    // Wrong, then right.
    assert!(refused(enter(&b, "alpha", "135790")).ends_with("wrong PIN"));
    assert!(done(enter(&b, "alpha", "246810")).contains("takes this machine's work"));
    state_of(&b, "alpha", "connected");
    assert_eq!(b.peers.connected().len(), 1);
    // A new PIN is proved again.
    done(set_pin(&a, "97531086"));
    state_of(&b, "alpha", "PIN needed");
    done(enter(&b, "alpha", "97531086"));
    state_of(&b, "alpha", "connected");
    // Off: everyone.
    assert!(done(control(&a, FarmControl::Pin { pin: None })).starts_with("PIN off"));
    done(set_pin(&a, "11223344"));
    state_of(&b, "alpha", "PIN needed");
    done(control(&a, FarmControl::Pin { pin: None }));
    state_of(&b, "alpha", "connected");
}

/// A script gives the PIN once: only someone at a terminal, who types it blind, is asked again.
#[test]
fn a_pin_on_stdin_is_taken_once() {
    use std::io::Write;
    let w = PeerWorld::new();
    let (p, _st) = machine(&w, "alpha");
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_mmrc"));
    common::harness::scrub(&mut c);
    common::harness::test_home(&mut c, &p.join("home"));
    let mut child = c
        .args(["farm", "pin", "set"])
        .env("MMRC_DIR", p.join("state"))
        .current_dir(&p)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"246810\n").unwrap();
    drop(stdin);
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{o:?}");
    assert!(
        String::from_utf8_lossy(&o.stdout).starts_with("PIN on"),
        "{o:?}"
    );
}

#[test]
fn pin_tries_are_limited_per_machine() {
    let w = PeerWorld::new();
    let (a, b) = farm(&w);
    done(set_pin(&a, "246810"));
    state_of(&b, "alpha", "PIN needed");
    for _ in 0..5 {
        assert!(refused(enter(&b, "alpha", "000000")).ends_with("wrong PIN"));
    }
    let e = refused(enter(&b, "alpha", "246810"));
    assert!(
        e.contains("too many tries at this machine's PIN: wait 60 s"),
        "{e}"
    );
    assert!(refused(enter(&b, "alpha", "246810")).contains("too many tries"));
    // Its own PIN is for the others.
    assert!(refused(enter(&a, "alpha", "246810")).contains("that is this machine"));
}

/// The loopback interface's name, which the direct-interface hook marks direct.
const LOOPBACK: &str = if cfg!(target_os = "macos") {
    "lo0"
} else if cfg!(windows) {
    "Loopback Pseudo-Interface 1"
} else {
    "lo"
};

/// A link from the machine with state dir `from` (named `name`) to the daemon with state dir
/// `to`, which it knows only at `at`.
fn link_at(from: &Path, name: &str, to: &Path, at: SocketAddr) -> Arc<Link> {
    let key = PeerWorld::key_of(to);
    let m = Membership::open(from, Some(name)).unwrap();
    m.heard(&key, &[at]);
    let target = m.name_of(&key).expect("in one farm");
    let me = m.identity().clone();
    let paths = Paths {
        socket: from.join("daemon.sock"),
        config_file: from.join("none.toml"),
        dir: from.to_path_buf(),
    };
    let opts = LinkOpts::from_options(&Options::for_paths(&paths), Arc::new(AtomicU16::new(0)));
    Link::start(LinkTarget { key, name: target }, me, Arc::new(m), opts)
}

/// The port of the direct listener on interface `name` of the daemon with state dir `dir`.
fn direct_port(dir: &Path, name: &str) -> u16 {
    wait_for(&format!("a direct listener on {name}"), || {
        let t = std::fs::read_to_string(dir.join(mmrc::daemon::listen::DIRECT_PORTS_FILE)).ok()?;
        t.lines().find_map(|l| {
            let (n, p) = l.rsplit_once(' ')?;
            (n == name).then(|| p.trim().parse().ok()).flatten()
        })
    })
}

/// The first reply to a job session's hello from the machine with state dir `from` to `at`.
fn hello_at(from: &Path, at: SocketAddr) -> PeerReply {
    let me = Identity::load_or_create(from).unwrap();
    let (mut s, _) = tls::connect(at, &me, tls::Intent::Peer, PATIENCE).unwrap();
    s.sock.set_read_timeout(Some(PATIENCE)).unwrap();
    write_hello(&mut s, &Hello::ours(Channel::Peer)).unwrap();
    assert_eq!(
        read_hello_reply(&mut s, Channel::Peer).unwrap(),
        HelloReply::Accept
    );
    let hello = PeerHello {
        metered: false,
        version: env!("CARGO_PKG_VERSION").into(),
        node: node_of(&me.public()),
        purpose: Purpose::Job,
        port: 0,
        vpn: Default::default(),
        direct: Vec::new(),
    };
    write_frame(&mut s, &ClientMsg::Peer(hello)).unwrap();
    loop {
        match read_frame::<_, PeerReply>(&mut s).unwrap() {
            PeerReply::Heartbeat => {}
            r => return r,
        }
    }
}

/// `mmrc status --json` of the daemon of machine `p` (started by `start_daemon`).
fn status_of(p: &Path) -> Option<serde_json::Value> {
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_mmrc"));
    common::harness::scrub(&mut c);
    common::harness::test_home(&mut c, &p.join("home"));
    let o = c
        .args(["status", "--json"])
        .env("MMRC_DIR", p.join("state"))
        .current_dir(p)
        .output()
        .ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

/// Two daemons whose loopback interface the test hook marks direct: one dials the other's
/// direct listener through it, and is not asked the PIN there.
#[test]
fn a_member_over_the_cable_is_not_asked_the_pin() {
    let w = PeerWorld::new();
    let (alpha, cabled) = (w.loner("alpha", ""), w.loner("cabled", ""));
    let (ad, cd) = (alpha.join("state"), cabled.join("state"));
    PeerWorld::one_farm(&[(&ad, "alpha"), (&cd, "cabled")]);
    mmrc::farm::pin::Pin::open(&ad).set(Some("246810")).unwrap();
    let _a = w.start_daemon(&alpha, &[("MMRC_TEST_DIRECT_IFS", LOOPBACK)]);
    PeerWorld::introduce(&cd, &PeerWorld::key_of(&ad), PeerWorld::address(&ad));
    let _c = w.start_daemon(&cabled, &[("MMRC_TEST_DIRECT_IFS", LOOPBACK)]);
    let cable = format!(":{}", direct_port(&ad, LOOPBACK));
    wait_for("cabled reaches alpha over the cable, no PIN asked", || {
        let s = status_of(&cabled)?;
        let p = (s["peers"].as_array()?.iter()).find(|p| p["host"] == "alpha")?;
        let up = !p["state"].as_str()?.contains("PIN needed")
            && p["link"] == "direct"
            && p["connection"].as_str()?.contains(&cable);
        up.then_some(())
    });
}

/// The same member is asked the PIN on the main listener, even at the direct interface's
/// address, and is not on the direct interface's own listener; a machine outside the farm gets
/// no session on either.
#[test]
fn only_the_direct_listener_skips_the_pin() {
    let w = PeerWorld::new();
    let alpha = w.loner("alpha", "");
    let (main, cabled, stranger) = (
        w.root.path().join("main"),
        w.root.path().join("cabled"),
        w.root.path().join("stranger"),
    );
    let ad = alpha.join("state");
    PeerWorld::one_farm(&[(&ad, "alpha"), (&main, "main"), (&cabled, "cabled")]);
    mmrc::farm::pin::Pin::open(&ad).set(Some("246810")).unwrap();
    let _d = w.start_daemon(&alpha, &[("MMRC_TEST_DIRECT_IFS", LOOPBACK)]);
    let node = |d: &Path| node_of(&PeerWorld::key_of(d));
    // On the main listener, at the loopback interface's address: asked.
    let l = link_at(&main, "main", &ad, PeerWorld::address(&ad));
    match l.connect(Purpose::Job, node(&main), PATIENCE) {
        Err(ConnectError::Refused(r)) => assert!(r.to_string().contains("needs its PIN"), "{r}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("the main listener served a member that never proved the PIN"),
    }
    // On the direct listener: served.
    let at = SocketAddr::from(([127, 0, 0, 1], direct_port(&ad, LOOPBACK)));
    let l = link_at(&cabled, "cabled", &ad, at);
    if let Err(e) = l.connect(Purpose::Job, node(&cabled), PATIENCE) {
        panic!("the direct listener asked a member over the cable: {e}");
    }
    match hello_at(&cabled, at) {
        PeerReply::Welcome(_) => {}
        other => panic!("{other:?}"),
    }
    // The same member on the main listener: asked.
    match hello_at(&cabled, PeerWorld::address(&ad)) {
        PeerReply::Refuse(r) => assert!(r.to_string().contains("needs its PIN"), "{r}"),
        other => panic!("{other:?}"),
    }
    // A machine outside the farm, on the direct listener: no session.
    let me = Identity::load_or_create(&stranger).unwrap();
    let refused = match tls::connect(at, &me, tls::Intent::Peer, Duration::from_secs(5)) {
        Err(_) => true,
        Ok((mut s, _)) => {
            let mut b = [0u8; 1];
            !matches!(std::io::Read::read(&mut s, &mut b), Ok(n) if n > 0)
        }
    };
    assert!(refused, "a stranger was let in over the direct listener");
}
