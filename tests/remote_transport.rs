//! The peer transport end to end: a `Link` to a loopback peer daemon in one farm with the
//! client, sessions over the farm's TLS to its listener, and `serve_peer` behind it.

use crate::common;

use common::harness::BIN;
use common::loopback::{CLIENT_HOST, PeerWorld, Proxy, link_from};
use mmrc::config::Config;
use mmrc::daemon::hooks::HookPoint;
use mmrc::daemon::server::Options;
use mmrc::depinfo::DepInfo;
use mmrc::net::identity::node_of;
use mmrc::protocol::{ClientMsg, read_frame, server_hello, write_frame};
use mmrc::remote::paths::PathKind;
use mmrc::remote::proto::{
    BLOB_CHUNK, Enc, JobSpec, JoinRole, Load, PEER_MAX_FRAME, PEER_PROTOCOL, PeerMsg, PeerReply,
    Purpose, Refusal, Welcome, Wire,
};
use mmrc::remote::transport::{self, ConnectError, Link, LinkOpts, LinkState, PullError, Session};
use mmrc::store::{Entry, OutputRef, Store};
use mmrc::sys::net::{UnixListener, UnixStream};
use mmrc::test_util::netem;
use mmrc::toolchain::ToolchainId;
use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert.
const PATIENCE: Duration = Duration::from_secs(60);

/// A peer with `n` cores. Its store keeps what tests put whatever the host's free space
/// (`min_free_bytes = 0`: the 10 GiB floor would empty it on a full temp volume).
fn slots(n: usize) -> Config {
    Config {
        cores: Some(n),
        min_free_bytes: Some(0),
        ..Config::default()
    }
}

/// A peer with 8 cores that serves `n` of them to peers.
fn serving(n: u32) -> Config {
    Config {
        cores: Some(8),
        serve_slots: Some(n),
        ..slots(8)
    }
}

/// Peer dir `name` in one farm with the client (its daemon not started).
fn peer_dir(w: &PeerWorld, name: &str) -> PathBuf {
    let p = w.peer(name, "");
    w.pair(&p);
    p
}

/// A link from the world's client to the member with state dir `dir`, reached at `at`, with
/// `o`.
fn link_at(w: &PeerWorld, dir: &Path, at: SocketAddr, o: &Options) -> Arc<Link> {
    let m = mmrc::farm::membership::Membership::open(&w.client_dir(), Some(CLIENT_HOST)).unwrap();
    let key = PeerWorld::key_of(dir);
    m.set_local(|l| {
        l.addresses.clear();
    });
    m.heard(&key, &[at]);
    let name = m.name_of(&key).unwrap();
    let me = m.identity().clone();
    let opts = LinkOpts::from_options(o, Arc::new(std::sync::atomic::AtomicU16::new(0)));
    Link::start(
        mmrc::remote::transport::LinkTarget { key, name },
        me,
        Arc::new(m),
        opts,
    )
}
/// Wait until `pred` holds of `f`'s state (within [`PATIENCE`]), woken by each change (no
/// polling). `pred` may read more of `f` ([`Link::last_down`]): it changes with the state.
fn wait_state(f: &Link, pred: impl Fn(&LinkState) -> bool) -> LinkState {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let s = f.state();
        if pred(&s) {
            return s;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "link stuck in {s:?}");
        f.wait_change(&s, Some(left));
    }
}
fn connect(f: &Link, purpose: Purpose) -> (Session, Welcome) {
    f.connect(purpose, f.node(), PATIENCE)
        .unwrap_or_else(|e| panic!("connect {purpose:?}: {e}"))
}
/// The next frame that is not a `Load` or a heartbeat.
fn next_reply(s: &mut Session) -> PeerReply {
    loop {
        match s.recv(PATIENCE).unwrap() {
            PeerReply::Load(_) | PeerReply::Heartbeat => {}
            r => return r,
        }
    }
}

/// Put `data` into `store` as the output of an entry (keyed by `name`), the way ingest stores
/// it: the blob is held from before it is in place until its entry is. A blob no entry uses is
/// garbage to the store: the eviction pass it starts when it opens deletes such blobs, and it
/// would race a test that put bare blobs.
fn put(store: &Store, dir: &Path, name: &str, data: &[u8]) -> [u8; 32] {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), data).unwrap();
    let mut held = store.pending(&[]);
    let digest = held.put_blob(&dir.join(name)).unwrap();
    let entry = Entry {
        outputs: vec![OutputRef {
            path: format!("@MMRC_TARGET@/{name}"),
            digest,
            exec: false,
            size: data.len() as u64,
        }],
        stdout: vec![],
        stderr: vec![],
        manifest: DepInfo::default(),
        dir_bound: false,
        compile_ms: 0,
        prekey: None,
        unit: None,
        remote: false,
    };
    store
        .put(blake3::hash(name.as_bytes()).as_bytes(), &entry)
        .unwrap();
    drop(held);
    digest
}

#[test]
fn link_up_and_welcome() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (_s, welcome) = connect(&f, Purpose::Control);
    assert_eq!(f.state(), LinkState::Up);
    let key = PeerWorld::key_of(&p.join("state"));
    assert_eq!(welcome.node, node_of(&key));
    assert_eq!(welcome.slots, 3, "an idle peer offers its serve slots");
    assert_eq!(welcome.protocol, PEER_PROTOCOL);
    assert_eq!(welcome.version, env!("CARGO_PKG_VERSION"));
    assert!(welcome.host_triple.starts_with(std::env::consts::ARCH));
    assert_eq!(f.address(), Some(PeerWorld::address(&p.join("state"))));
    assert_eq!(f.node(), w.client_node());
}
/// A daemon run as its own process, with its own config, over a link.
#[test]
fn loopback_welcome_reports_peer() {
    let w = PeerWorld::new();
    let p = w.peer("peer-a", "cores = 8\nserve_slots = 3\nmin_free_bytes = 0\n");
    w.pair(&p);
    let mut d = w.start_daemon(&p, &[]);
    let f = w.link(&p);
    let (_s, welcome) = connect(&f, Purpose::Control);
    assert_eq!(welcome.slots, 3, "the peer's own config");
    assert_eq!(welcome.node, node_of(&PeerWorld::key_of(&p.join("state"))));
    let _ = d.kill();
    let _ = d.wait();
}
/// A machine removed from the farm loses the control session it had open: no more loads,
/// lookups or flights for it, whether or not it takes its removal.
#[test]
fn a_removed_members_open_control_session_ends() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let st = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    assert!(next_load(&mut s).is_some(), "the session is up");
    let client = PeerWorld::key_of(&w.client_dir());
    st.membership
        .add(mmrc::farm::members::Body::Remove { key: client })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while next_load(&mut s).is_some() {
        assert!(
            Instant::now() < deadline,
            "the removed member's session still gets loads"
        );
    }
}

/// The removed machine is told on the session it has: the machine that removed it may have none
/// of its own to it, and a new one is refused.
#[test]
fn a_removed_member_is_told_before_its_session_ends() {
    use mmrc::farm::members::Body;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let st = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    assert!(next_load(&mut s).is_some(), "the session is up");
    let key = PeerWorld::key_of(&w.client_dir());
    let removal = st.membership.add(Body::Remove { key }).unwrap();
    let mut told = false;
    loop {
        match s.recv(PATIENCE) {
            Ok(PeerReply::Records(r, secret)) => {
                assert!(secret.is_none(), "it gets no secret any more");
                told |= r.contains(&removal);
            }
            Ok(_) => {}
            Err(e) => {
                assert_ne!(e.kind(), ErrorKind::TimedOut, "{e}");
                break;
            }
        }
    }
    assert!(told, "the session ended without a word");
}

/// So does every other session it had open: work opened ahead of its request, pushes and pulls.
#[test]
fn a_removed_members_other_open_sessions_end() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let st = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let mut open: Vec<_> = [Purpose::Job, Purpose::Push, Purpose::Pull, Purpose::Install]
        .into_iter()
        .map(|p| (p, connect(&f, p).0))
        .collect();
    let client = PeerWorld::key_of(&w.client_dir());
    st.membership
        .add(mmrc::farm::members::Body::Remove { key: client })
        .unwrap();
    for (p, s) in &mut open {
        let began = Instant::now();
        let end = loop {
            match s.recv(PATIENCE) {
                Ok(PeerReply::Heartbeat) => {}
                r => break r,
            }
        };
        assert!(
            end.is_err() && began.elapsed() < PATIENCE / 2,
            "the removed member's {p:?} session goes on: {end:?}"
        );
    }
}

/// A member's own summary on its control session is taken only under its own node: it can't
/// stand in for another machine in the farm's view.
#[test]
fn a_members_summary_is_taken_only_as_its_own() {
    use mmrc::farm::Summary;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let st = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    let other = [9u8; 16];
    let said = |node, host: &str| PeerMsg::Alive {
        metered: false,
        building: true,
        seq: 0,
        held_us: 0,
        summary: Some(Box::new(Summary {
            node,
            host: host.into(),
            ..Summary::default()
        })),
        relayed: None,
    };
    s.send(&said(other, "spoofed")).unwrap();
    s.send(&said(w.client_node(), "client")).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while st.farm.name_of(&w.client_node()).is_none() {
        assert!(
            Instant::now() < deadline,
            "the client's own summary never came"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(st.farm.name_of(&other), None);
}

/// What a member relays is kept only for the farm's other members, each once: a made-up
/// machine it relays is never sighted.
#[test]
fn a_member_relays_only_other_members() {
    use mmrc::farm::Summary;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let st = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    let summary = |node, host: &str| Summary {
        node,
        host: host.into(),
        ..Summary::default()
    };
    let made_up = [9u8; 16];
    let peer = node_of(&PeerWorld::key_of(&p.join("state")));
    s.send(&PeerMsg::Alive {
        metered: false,
        building: true,
        seq: 0,
        held_us: 0,
        summary: Some(Box::new(summary(w.client_node(), "client"))),
        relayed: Some(vec![
            summary(made_up, "made-up"),
            summary(peer, "peer-a"),
            summary(peer, "peer-a again"),
        ]),
    })
    .unwrap();
    let deadline = Instant::now() + PATIENCE;
    while st.farm.name_of(&w.client_node()).is_none() {
        assert!(Instant::now() < deadline, "the client's summary never came");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!st.farm.sighted(&made_up));
    assert!(st.farm.sighted(&peer));
}

/// The next `Load` on control session `s`, `None` once the session ends.
fn next_load(s: &mut Session) -> Option<Load> {
    loop {
        match s.recv(PATIENCE) {
            Ok(PeerReply::Load(l)) => return Some(l),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

/// A burst of sessions at once (a client starting jobs on every slot), all over one link.
#[test]
fn many_sessions_one_link() {
    const N: usize = 64;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, slots(3), |_| {});
    let f = w.link(&p);
    wait_state(&f, |s| *s == LinkState::Up);
    let go = Arc::new(Barrier::new(N));
    let threads: Vec<_> = (0..N)
        .map(|_| {
            let (f, go) = (f.clone(), go.clone());
            std::thread::spawn(move || {
                go.wait();
                connect(&f, Purpose::Pull)
            })
        })
        .collect();
    let sessions: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(sessions.len(), N);
    assert!(sessions.iter().all(|(_, w)| w.node == state.node));
}
/// A link whose connections are cut goes down, and is up again once they are not.
#[test]
fn link_recovers_after_connections_cut() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let proxy = Proxy::start(PeerWorld::address(&p.join("state")));
    let mut o = w.client_options();
    o.peer_backoff = Duration::from_millis(50);
    o.peer_backoff_max = Duration::from_millis(200);
    let f = link_at(&w, &p.join("state"), proxy.at, &o);
    wait_state(&f, |s| *s == LinkState::Up);
    let (mut s, _) = connect(&f, Purpose::Control);
    let downs = |f: &Link| f.last_down().map_or(0, |(n, _)| n);
    let before = downs(&f);
    proxy.cut();
    // A load the peer sent before the cut may still come; then the session ends.
    while next_load(&mut s).is_some() {}
    assert!(f.connect(Purpose::Control, f.node(), PATIENCE).is_err());
    wait_state(&f, |s| matches!(s, LinkState::Down { .. }));
    proxy.mend();
    wait_state(&f, |s| *s == LinkState::Up);
    assert!(downs(&f) > before);
    connect(&f, Purpose::Control);
}
/// An address nothing listens on: the link is down, saying why.
#[test]
fn unreachable_member_reports_why() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let o = w.client_options();
    let f = link_at(&w, &p.join("state"), dead_address(), &o);
    let down = wait_state(&f, |s| matches!(s, LinkState::Down { .. }));
    let LinkState::Down { error } = down else {
        unreachable!()
    };
    assert!(error.contains("refused"), "{error}");
    match f.connect(Purpose::Control, f.node(), PATIENCE) {
        Err(ConnectError::Unavailable(m)) => assert!(m.contains("refused"), "{m}"),
        other => panic!("{other:?}"),
    }
}

/// A free port on 127.0.0.1 nothing listens on.
fn dead_address() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}
/// A nudge that lands while a connection attempt is still under way (before it fails and its
/// backoff starts) is not lost: the retry after that failure happens now, not after the
/// backoff. The nudge strictly precedes the failure here (the listener ends each connection
/// only once released).
#[test]
fn nudge_during_a_failing_attempt_retries_at_once() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let tries = Arc::new(Mutex::new(0usize));
    let (release, gate) = mpsc::channel::<()>();
    let t = tries.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { return };
            *t.lock().unwrap() += 1;
            if gate.recv().is_err() {
                return;
            }
            drop(c);
        }
    });
    let mut o = w.client_options();
    o.peer_backoff = PATIENCE;
    o.peer_backoff_max = PATIENCE;
    o.peer_connect = PATIENCE;
    let f = link_at(&w, &p.join("state"), at, &o);
    let runs = || *tries.lock().unwrap();
    let deadline = Instant::now() + PATIENCE;
    while runs() < 1 {
        assert!(Instant::now() < deadline, "never connected");
        std::thread::sleep(Duration::from_millis(5));
    }
    // The first attempt is under way (held by the listener): nudge, then let it fail.
    f.nudge();
    release.send(()).unwrap();
    let failed = Instant::now();
    while runs() < 2 {
        assert!(
            failed.elapsed() < PATIENCE / 2,
            "the nudge was lost: the retry waits out its backoff"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = release.send(());
    drop(f);
}
/// A member whose daemon is not running is unavailable at once, not after `peer_connect`.
#[test]
fn member_without_daemon_is_unavailable_at_once() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let o = w.client_options();
    let f = link_at(&w, &p.join("state"), dead_address(), &o);
    let start = Instant::now();
    match f.connect(Purpose::Control, f.node(), o.peer_connect) {
        Err(ConnectError::Unavailable(m)) => {
            assert!(m.contains("peer-a"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    assert!(
        start.elapsed() < o.peer_connect / 4,
        "{:?} of {:?}",
        start.elapsed(),
        o.peer_connect
    );
}
/// A TCP listener that accepts and never answers.
fn silent_listener() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = vec![];
        for c in l.incoming() {
            held.push(c);
        }
    });
    at
}
/// A frame past the peer frame limit ends the session it came on, unread.
#[test]
fn a_frame_past_the_peer_limit_ends_the_session() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Pull);
    let many = vec![[0xee; 32]; PEER_MAX_FRAME / 32 + 1];
    // Ended as the frame's length is read: its send may fail too.
    let many = many.into_iter().map(|d| (d, 0)).collect();
    if s.send(&PeerMsg::Pull {
        list: many,
        wire: Wire::default(),
    })
    .is_ok()
    {
        match s.recv(PATIENCE) {
            Err(_) => {}
            Ok(r) => panic!("the session went on: {r:?}"),
        }
    }
}

/// A TCP listener that takes one connection and never answers: how long that connection
/// stayed open is sent once the other side closes it.
fn closing_listener() -> (SocketAddr, mpsc::Receiver<Duration>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = l.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok((mut c, _)) = l.accept() else { return };
        let began = Instant::now();
        let mut buf = [0u8; 4096];
        while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
        let _ = tx.send(began.elapsed());
    });
    (at, rx)
}

/// A dial's attempt still in its handshake when another address proves the member ends with
/// the dial: its connection is closed then, not held to the dial's deadline.
#[test]
fn a_dials_losing_attempts_end_with_it() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let (silent, closed) = closing_listener();
    let mut o = w.client_options();
    o.peer_connect = PATIENCE;
    let dir = p.join("state");
    let m = mmrc::farm::membership::Membership::open(&w.client_dir(), Some(CLIENT_HOST)).unwrap();
    let key = PeerWorld::key_of(&dir);
    m.set_local(|l| l.addresses.clear());
    m.heard(&key, &[silent, PeerWorld::address(&dir)]);
    let name = m.name_of(&key).unwrap();
    let me = m.identity().clone();
    let f = Link::start(
        transport::LinkTarget { key, name },
        me,
        Arc::new(m),
        LinkOpts::from_options(&o, Arc::new(std::sync::atomic::AtomicU16::new(0))),
    );
    wait_state(&f, |s| *s == LinkState::Up);
    let held = closed
        .recv_timeout(Duration::from_secs(10))
        .expect("the losing attempt's connection stayed open");
    assert!(held < Duration::from_secs(5), "{held:?}");
}

/// A link to a peer in this process through two proxies, the first `delay`ed each way and
/// `dead` or not, the link knowing it first.
fn two_ways(w: &PeerWorld, delay: Duration, dead: bool) -> (Arc<Link>, [netem::Proxy; 2]) {
    two_ways_on(w, delay, dead, false)
}

/// [`two_ways`], the first `metered` or not.
fn two_ways_on(
    w: &PeerWorld,
    delay: Duration,
    dead: bool,
    metered: bool,
) -> (Arc<Link>, [netem::Proxy; 2]) {
    let p = peer_dir(w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let dir = p.join("state");
    let ways = [(); 2].map(|()| netem::Proxy::start(PeerWorld::address(&dir)));
    ways[0].both(|q| {
        q.delay = delay;
        q.blackhole = dead;
    });
    let m = mmrc::farm::membership::Membership::open(&w.client_dir(), Some(CLIENT_HOST)).unwrap();
    let key = PeerWorld::key_of(&dir);
    m.set_local(|l| l.addresses.clear());
    m.heard(&key, &ways.each_ref().map(netem::Proxy::addr));
    let name = m.name_of(&key).unwrap();
    let me = m.identity().clone();
    let o = w.client_options();
    (o.hooks).set_path_kind(ways[0].addr(), PathKind::LocalWiFi, metered);
    let l = Link::start(
        transport::LinkTarget { key, name },
        me,
        Arc::new(m),
        LinkOpts::from_options(&o, Arc::default()),
    );
    wait_state(&l, |s| *s == LinkState::Up);
    (l, ways)
}

/// An address another one beat in a dial is tried again on its own: slow to answer that once,
/// it counts as working; dead, it does not.
#[test]
fn an_address_beaten_in_a_dial_is_tried_again() {
    let w = PeerWorld::new();
    let slow = transport::STAGGER / 2;
    let (l, [_a, b]) = two_ways(&w, slow, false);
    assert_eq!(l.address(), Some(b.addr()), "the slow way takes longer");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !l.alternative(b.addr()) {
        assert!(Instant::now() < deadline, "the slow way never counts again");
        std::thread::sleep(Duration::from_millis(20));
    }

    let w = PeerWorld::new();
    let (l, [_a, b]) = two_ways(&w, Duration::ZERO, true);
    assert_eq!(l.address(), Some(b.addr()));
    std::thread::sleep(slow * 8);
    assert!(!l.alternative(b.addr()), "the dead way counts as working");
}

/// A metered way is not probed after another beat it in a dial, so it goes on counting as one
/// the sessions can move to: it may only have been slow.
#[test]
fn a_metered_way_beaten_in_a_dial_still_counts() {
    let w = PeerWorld::new();
    let (l, [_a, b]) = two_ways_on(&w, transport::STAGGER / 2, false, true);
    assert_eq!(l.address(), Some(b.addr()), "the slow way takes longer");
    assert!(l.alternative(b.addr()));
}

/// A dial gives a way the member was heard over just now longer than another before it tries the
/// next: slow to answer once, it keeps its sessions.
#[test]
fn a_way_the_member_is_heard_over_has_longer_to_answer() {
    let w = PeerWorld::new();
    let (l, ways) = two_ways(&w, Duration::ZERO, false);
    let at = l.address().unwrap();
    let way = ways.iter().find(|x| x.addr() == at).unwrap();
    way.both(|q| q.delay = transport::STAGGER / 2);
    l.observe_rtt(at, Duration::from_millis(1));
    assert_eq!(connect(&l, Purpose::Probe).0.at(), Some(at));
}

#[test]
fn timeouts_come_from_options() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let mut o = w.client_options();
    o.peer_connect = Duration::from_millis(300);
    let lo = LinkOpts::from_options(&o, Arc::new(std::sync::atomic::AtomicU16::new(0)));
    assert_eq!(lo.ready, o.peer_connect);
    assert_eq!(lo.backoff, o.peer_backoff);
    assert_eq!(lo.backoff_max, o.peer_backoff_max);

    // A member that never answers the TLS handshake: the link is down after `peer_connect`.
    let start = Instant::now();
    let f = link_at(&w, &p.join("state"), silent_listener(), &o);
    let down = wait_state(&f, |s| matches!(s, LinkState::Down { .. }));
    let took = start.elapsed();
    assert!(
        took >= o.peer_connect && took < Duration::from_secs(5),
        "{took:?}"
    );
    let LinkState::Down { error } = down else {
        unreachable!()
    };
    assert!(error.contains("peer-a"), "{error}");
}
/// A gate a hook waits at until the test opens it.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn wait(&self) {
        let mut g = self.open.lock().unwrap();
        while !*g {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

fn job_spec() -> JobSpec {
    JobSpec {
        toolchain: [1; 32],
        toolchain_id: ToolchainId {
            release: "1.100.1".into(),
            commit: "0".repeat(40),
            host: "aarch64-apple-darwin".into(),
        },
        clippy: false,
        args: vec![],
        cwd: "/w".into(),
        env: vec![],
        inputs: vec![],
        dirs: vec![],
        roots: vec![],
        links: false,
        link: None,
        link_tools: None,
        cross: None,
        wire: Default::default(),
        job: Default::default(),
        speculative: false,
        push: false,
        ahead: vec![],
        own_env: vec![],
        earlier: vec![],
        proofs: vec![],
    }
}

fn wait_count(state: &mmrc::daemon::state::State, n: u32) {
    use std::sync::atomic::Ordering;
    let deadline = Instant::now() + PATIENCE;
    while state.stats.served_jobs_running.load(Ordering::Relaxed) != n {
        assert!(Instant::now() < deadline, "served_jobs_running never {n}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Two in-process peers each run one parked job: each counts its own.
#[test]
fn served_jobs_running_is_a_stats_field() {
    let w = PeerWorld::new();
    let (entered_tx, entered) = mpsc::channel::<&'static str>();
    let mut peers = vec![];
    for name in ["peer-a", "peer-b"] {
        let p = peer_dir(&w, name);
        let gate = Arc::new(Gate::default());
        let (g, tx) = (gate.clone(), Mutex::new(entered_tx.clone()));
        let state = w.start_in_process(&p, slots(3), |o| {
            o.hooks.on(
                HookPoint::JobStarted,
                Arc::new(move || {
                    tx.lock().unwrap().send(name).unwrap();
                    g.wait();
                }),
            );
        });
        let link = w.link(&p);
        let (mut s, _) = connect(&link, Purpose::Job);
        s.send(&PeerMsg::Job(job_spec())).unwrap();
        peers.push((state, gate, s, link));
    }
    let mut seen = [entered.recv().unwrap(), entered.recv().unwrap()];
    seen.sort();
    assert_eq!(seen, ["peer-a", "peer-b"]);
    for (state, _, _, _) in &peers {
        wait_count(state, 1);
        assert_eq!(state.stats.snapshot().served_jobs_running, 1);
    }
    // The first one's job ends; the second's counter is its own.
    peers[0].1.open();
    wait_count(&peers[0].0, 0);
    wait_count(&peers[1].0, 1);
    peers[1].1.open();
    wait_count(&peers[1].0, 0);
}

#[test]
fn pull_missing_blob_is_typed_and_session_survives() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, slots(3), |_| {});
    let peer_store = state.stores.store_at(&state.opts.store_root).unwrap();
    let src = w.root.path().join("blobs");
    let present = put(&peer_store, &src, "a", b"present blob");
    let present2 = put(&peer_store, &src, "b", b"second present blob");
    let missing = [0xee; 32];

    let f = w.link(&p);
    state.granted.add(f.node(), [present, present2, missing]);
    let (mut s, _) = connect(&f, Purpose::Pull);
    let local = Store::open(&w.root.path().join("client/store"), u64::MAX).unwrap();
    let (present, present2) = (
        (present, b"present blob".len() as u64),
        (present2, b"second present blob".len() as u64),
    );
    match transport::pull(
        &mut s,
        &[present, (missing, 1)],
        &local,
        PATIENCE,
        Wire::default(),
    ) {
        Err(PullError::Missing(d)) => assert_eq!(d, missing),
        other => panic!("{other:?}"),
    }
    assert!(local.has_blob(&present.0));
    assert!(!local.has_blob(&missing));
    // A missing blob first: the rest still come.
    assert!(matches!(
        transport::pull(&mut s, &[(missing, 1), present2], &local, PATIENCE, Wire::default()),
        Err(PullError::Missing(d)) if d == missing
    ));
    assert!(local.has_blob(&present2.0));
    let other = Store::open(&w.root.path().join("client/store2"), u64::MAX).unwrap();
    let n = transport::pull(&mut s, &[present2], &other, PATIENCE, Wire::default()).unwrap();
    assert_eq!(n, b"second present blob".len() as u64);
    assert!(other.has_blob(&present2.0));
}

/// A peer that sends bytes which don't hash to the digest asked for: nothing is stored.
#[test]
fn pull_rejects_wrong_digest_bytes() {
    let w = PeerWorld::new();
    let sock = w.root.path().join("liar.sock");
    let l = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        assert_eq!(server_hello(&mut c).unwrap(), None);
        let ClientMsg::Peer(hello) = read_frame::<_, ClientMsg>(&mut c).unwrap() else {
            panic!("no PeerHello");
        };
        assert_eq!(hello.purpose, Purpose::Pull);
        let welcome = Welcome {
            metered: false,
            takes_commands: true,
            vpn: Default::default(),
            direct: Default::default(),
            protocol: PEER_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            node: [1; 16],
            host_triple: "x".into(),
            runs: Vec::new(),
            cores: 1,
            slots: 1,
            link: None,
            toolchains: vec![],
            developer_dir: None,
        };
        write_frame(&mut c, &PeerReply::Welcome(welcome)).unwrap();
        let PeerMsg::Pull { list, .. } = read_frame::<_, PeerMsg>(&mut c).unwrap() else {
            panic!("no Pull");
        };
        for (d, _) in list {
            let blob = PeerReply::Blob {
                digest: d,
                offset: 0,
                enc: Enc::Raw,
                data: b"not what was asked for".to_vec(),
                last: true,
            };
            write_frame(&mut c, &blob).unwrap();
        }
        let _ = read_frame::<_, PeerMsg>(&mut c);
    });
    let liar = w.relayed("liar", &sock);
    let link = link_from(&w.client_dir(), CLIENT_HOST, &liar);
    let (mut s, _) = connect(&link, Purpose::Pull);
    let store = Store::open(&w.root.path().join("client/store"), u64::MAX).unwrap();
    let want = *blake3::hash(b"the real blob").as_bytes();
    match transport::pull(&mut s, &[(want, 13)], &store, PATIENCE, Wire::default()) {
        Err(PullError::Io(e)) => assert_eq!(e.kind(), ErrorKind::InvalidData, "{e}"),
        other => panic!("{other:?}"),
    }
    assert!(!store.has_blob(&want));
}

#[test]
fn control_session_streams_load() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, serving(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    let every = state.opts.load_every;
    let mut load = |within: Duration| -> Load {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match s.recv(left) {
                Ok(PeerReply::Load(l)) => return l,
                Ok(PeerReply::Heartbeat) => {}
                other => panic!("no Load within {within:?}: {other:?}"),
            }
        }
    };
    let first = load(PATIENCE);
    assert_eq!(first.slots_total, 3);
    assert_eq!(first.slots_in_use, 0);
    assert_eq!(first.served_jobs_running, 0);
    // What a client could get now, and the memory a compile could be admitted into: nothing
    // runs here, so the reserve too.
    assert_eq!(first.free, 3);
    assert_eq!(first.queued, 0);
    assert_eq!(first.mem_headroom_mb, 1 << 20, "the test's 1 TiB free");
    for _ in 0..2 {
        load(2 * every);
    }
}

/// A peer whose own compiles hold every token, with more queued, advertises no capacity:
/// `free` counts its local use, and `queued` its local queue.
#[test]
fn load_counts_local_use_and_queue() {
    use mmrc::daemon::slots::Kind;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let cfg = Config {
        cores: Some(4),
        serve_slots: Some(4),
        ..slots(4)
    };
    let state = w.start_in_process(&p, cfg, |_| {});
    let held: Vec<_> = (0..4)
        .map(|_| state.admission.try_acquire(Kind::Local).unwrap())
        .collect();
    let queued: Vec<_> = (0..2)
        .map(|_| state.admission.ticket(Kind::Local))
        .collect();
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    let l = loop {
        match s.recv(PATIENCE) {
            Ok(PeerReply::Load(l)) => break l,
            Ok(PeerReply::Heartbeat) => {}
            other => panic!("no Load: {other:?}"),
        }
    };
    assert_eq!((l.free, l.queued), (0, 2), "{l:?}");
    assert_eq!((l.slots_total, l.slots_in_use), (4, 0), "{l:?}");
    drop((queued, held));
}

/// A peer whose store is in emergency stores nothing new, so it takes no job
/// (its results are stored there): it advertises no capacity.
#[test]
fn emergency_store_advertises_no_capacity() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, serving(3), |o| {
        o.hooks.set_free_bytes(Arc::new(|_| Some(1)));
    });
    let store = state.stores.store_at(&state.opts.store_root).unwrap();
    assert!(
        !state.stores.store_has_room(&store),
        "1 byte free: emergency"
    );
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    let l = loop {
        match s.recv(PATIENCE) {
            Ok(PeerReply::Load(l)) => break l,
            Ok(PeerReply::Heartbeat) => {}
            other => panic!("no Load: {other:?}"),
        }
    };
    assert_eq!(l.free, 0, "{l:?}");
}

/// The owner side: a peer with no peers of its own owns every pre-key, so a `Join` leads
/// (it holds a stand-in lease); `Release{stored: false}` abandons it, and the next `Join` leads
/// again. Requests keep being answered around them.
#[test]
fn coordination_join_leads_and_release_abandons() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    s.send(&PeerMsg::Lookup {
        id: 7,
        prekey: [1; 32],
    })
    .unwrap();
    assert_eq!(
        next_reply(&mut s),
        PeerReply::Manifests {
            id: 7,
            list: vec![]
        }
    );
    s.send(&PeerMsg::Join {
        id: 8,
        prekey: [1; 32],
        key: [2; 32],
    })
    .unwrap();
    assert_eq!(
        next_reply(&mut s),
        PeerReply::Joined {
            id: 8,
            role: JoinRole::Lead
        }
    );
    s.send(&PeerMsg::Release {
        id: 8,
        stored: false,
    })
    .unwrap();
    s.send(&PeerMsg::Join {
        id: 10,
        prekey: [1; 32],
        key: [2; 32],
    })
    .unwrap();
    assert_eq!(
        next_reply(&mut s),
        PeerReply::Joined {
            id: 10,
            role: JoinRole::Lead
        }
    );
    s.send(&PeerMsg::Get {
        id: 9,
        key: [2; 32],
    })
    .unwrap();
    assert_eq!(
        next_reply(&mut s),
        PeerReply::EntryReply { id: 9, entry: None }
    );
}

/// The next frame that is not a `Load` or a heartbeat, within `within`.
fn reply_within(s: &mut Session, within: Duration) -> PeerReply {
    let deadline = Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match s.recv(left) {
            Ok(PeerReply::Load(_) | PeerReply::Heartbeat) => {}
            Ok(r) => return r,
            Err(e) => panic!("no reply within {within:?}: {e}"),
        }
    }
}

/// `HasToolchain` is answered: a toolchain identity no candidate has is `have:
/// false`, without fingerprinting anything.
#[test]
fn has_toolchain_answered() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    s.send(&PeerMsg::HasToolchain {
        id: 3,
        fingerprint: [9; 32],
        toolchain: ToolchainId {
            release: "0.0.0-none".into(),
            commit: "0".repeat(40),
            host: "none".into(),
        },
    })
    .unwrap();
    assert_eq!(
        reply_within(&mut s, Duration::from_secs(10)),
        PeerReply::ToolchainAnswer {
            id: 3,
            have: false,
            link_tools: Vec::new(),
        }
    );
}

/// A frame a control session does not take gets a typed error, never silence, and the
/// session goes on.
#[test]
fn unexpected_control_message_answered_with_error() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let f = w.link(&p);
    let (mut s, _) = connect(&f, Purpose::Control);
    s.send(&PeerMsg::Cancel).unwrap();
    assert_eq!(
        reply_within(&mut s, Duration::from_secs(10)),
        PeerReply::Unexpected("Cancel".into())
    );
    s.send(&PeerMsg::Pull {
        list: vec![([1; 32], 0)],
        wire: Wire::default(),
    })
    .unwrap();
    assert_eq!(
        reply_within(&mut s, Duration::from_secs(10)),
        PeerReply::Unexpected("Pull".into())
    );
    s.send(&PeerMsg::Get {
        id: 4,
        key: [2; 32],
    })
    .unwrap();
    assert_eq!(
        reply_within(&mut s, Duration::from_secs(10)),
        PeerReply::EntryReply { id: 4, entry: None },
        "the session goes on"
    );
}

#[test]
fn blob_chunks_and_roundtrip() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, slots(3), |_| {});
    let peer_store = state.stores.store_at(&state.opts.store_root).unwrap();
    let src = w.root.path().join("blobs");
    let big_len = 2 * BLOB_CHUNK + 12345;
    let big_data: Vec<u8> = (0..big_len).map(|i| (i % 251) as u8).collect();
    let big = put(&peer_store, &src, "big", &big_data);
    let small = put(&peer_store, &src, "small", b"small blob");

    let f = w.link(&p);
    state.granted.add(f.node(), [big, small]);
    let (mut s, _) = connect(&f, Purpose::Pull);
    s.send(&PeerMsg::Pull {
        list: vec![(big, 0), (small, 0)],
        wire: Wire::default(),
    })
    .unwrap();
    let local = Store::open(&w.root.path().join("client/store"), u64::MAX).unwrap();
    let mut chunks: HashMap<_, usize> = HashMap::new();
    for want in [big, small] {
        let mut wr = local.blob_writer(want).unwrap();
        loop {
            match s.recv(PATIENCE).unwrap() {
                PeerReply::Blob {
                    digest,
                    offset,
                    enc,
                    data,
                    last,
                } => {
                    assert_eq!(enc, Enc::Raw);
                    assert_eq!(
                        offset as usize,
                        chunks.get(&digest).unwrap_or(&0) * BLOB_CHUNK
                    );
                    assert_eq!(digest, want, "blobs come in the order asked");
                    assert!(data.len() <= BLOB_CHUNK);
                    *chunks.entry(digest).or_default() += 1;
                    wr.write(&data).unwrap();
                    if last {
                        break;
                    }
                }
                PeerReply::Heartbeat => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        wr.finish().unwrap();
        assert!(local.has_blob(&want));
    }
    assert_eq!(
        chunks[&big], 3,
        "{big_len} bytes in chunks of at most {BLOB_CHUNK}"
    );
    assert_eq!(chunks[&small], 1);
    assert!(s.bytes().1 >= big_len as u64, "{:?}", s.bytes());
    assert!(s.bytes().0 > 0);

    // The client-side helper, on the same session: verified, into another store.
    let other = Store::open(&w.root.path().join("client/store2"), u64::MAX).unwrap();
    let n = transport::pull(
        &mut s,
        &[(small, 10), (big, big_len as u64)],
        &other,
        PATIENCE,
        Wire::default(),
    )
    .unwrap();
    assert_eq!(n, big_len as u64 + 10);
    let mut back = vec![];
    other
        .open_blob(&big)
        .unwrap()
        .read_to_end(&mut back)
        .unwrap();
    assert_eq!(back, big_data);
}

/// A peer daemon of another protocol answers the byte hello with its own: refused, typed.
/// (Reached through a relay: the TLS and the proof come before the byte hello.)
#[test]
fn protocol_mismatch_refused() {
    use mmrc::protocol::{Channel, Hello, read_hello, write_hello_reply};
    let w = PeerWorld::new();
    let sock = w.root.path().join("old.sock");
    let l = UnixListener::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let _ = read_hello(&mut c);
        let theirs = Hello {
            channel: Channel::Peer,
            protocol: 99,
            build: "b99".into(),
            wire: 0,
            time: 0,
        };
        let _ = write_hello_reply(&mut c, false, &theirs);
    });
    let old = w.relayed("old", &sock);
    let link = link_from(&w.client_dir(), CLIENT_HOST, &old);
    match link.connect(Purpose::Control, link.node(), PATIENCE) {
        Err(ConnectError::Refused(Refusal::Protocol { peer, .. })) => assert_eq!(peer, 99),
        other => panic!("{other:?}"),
    }
}

/// A session's farm requests run at most `SESSION_REQUESTS_MAX` at once: past that, each
/// is refused at once, and once one ends another is taken.
#[test]
fn a_sessions_farm_requests_are_bounded() {
    use mmrc::farm::serve::SESSION_REQUESTS_MAX;
    use mmrc::farm::{FarmReply, FarmRequest};
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let gate = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
    let g = gate.clone();
    let _state = w.start_in_process(&p, slots(3), move |o| {
        o.hooks.on(
            HookPoint::FarmRequest,
            Arc::new(move || {
                let (m, cv) = &*g;
                let mut st = m.lock().unwrap();
                st.0 += 1;
                cv.notify_all();
                while !st.1 {
                    st = cv.wait(st).unwrap();
                }
            }),
        );
    });
    let link = link_from(&w.client_dir(), CLIENT_HOST, &p.join("state"));
    let (mut s, _) = link
        .connect(Purpose::Control, link.node(), PATIENCE)
        .unwrap();
    let ask = |s: &mut Session, id: u64| {
        s.send(&PeerMsg::Farm {
            id,
            req: FarmRequest::Log { lines: 1 },
        })
        .unwrap();
    };
    for id in 0..SESSION_REQUESTS_MAX as u64 {
        ask(&mut s, id);
    }
    {
        let (m, cv) = &*gate;
        let mut st = m.lock().unwrap();
        while st.0 < SESSION_REQUESTS_MAX {
            st = cv.wait(st).unwrap();
        }
    }
    let farm_reply = |s: &mut Session| loop {
        if let PeerReply::Farm { id, reply } = s.recv(PATIENCE).unwrap() {
            return (id, reply);
        }
    };
    for id in 100..103 {
        ask(&mut s, id);
        match farm_reply(&mut s) {
            (got, FarmReply::Refused(why)) if got == id => {
                assert!(why.contains("under way"), "{why}")
            }
            other => panic!("{other:?}"),
        }
    }
    {
        let (m, cv) = &*gate;
        m.lock().unwrap().1 = true;
        cv.notify_all();
    }
    let mut answered: Vec<u64> = (0..SESSION_REQUESTS_MAX)
        .map(|_| match farm_reply(&mut s) {
            (id, FarmReply::Log(_)) => id,
            other => panic!("{other:?}"),
        })
        .collect();
    answered.sort();
    assert_eq!(
        answered,
        (0..SESSION_REQUESTS_MAX as u64).collect::<Vec<_>>()
    );
    ask(&mut s, 200);
    assert!(matches!(farm_reply(&mut s), (200, FarmReply::Log(_))));
}

/// A member that sends records whose signatures are not their authors' has its session ended.
#[test]
fn forged_records_end_the_session() {
    use mmrc::farm::members::{Body, Record};
    use mmrc::farm::membership::Membership;
    use mmrc::net::identity::Identity;
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let _state = w.start_in_process(&p, slots(3), |_| {});
    let link = link_from(&w.client_dir(), CLIENT_HOST, &p.join("state"));
    let (mut s, _) = link
        .connect(Purpose::Control, link.node(), PATIENCE)
        .unwrap();
    let me = Membership::open(&w.client_dir(), Some(CLIENT_HOST)).unwrap();
    let mut forged = Record::sign(&Identity::generate(), me.farm_id(), Vec::new(), Body::Left);
    forged.unsigned.author = me.key();
    s.send(&PeerMsg::Records(vec![forged], None)).unwrap();
    loop {
        match s.recv(PATIENCE) {
            Err(e) => {
                assert_ne!(e.kind(), ErrorKind::TimedOut, "{e}");
                break;
            }
            Ok(PeerReply::Load(_) | PeerReply::Heartbeat) => {}
            Ok(other) => panic!("{other:?}"),
        }
    }
}

/// The peer daemon's side: a peer hello of another protocol gets the daemon's hello back, the
/// connection closes and the mismatch is counted.
#[test]
fn peer_hello_mismatch_counted() {
    use mmrc::protocol::{Channel, Hello, HelloReply, read_hello_reply, write_hello};
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let state = w.start_in_process(&p, slots(3), |_| {});
    let mut s = UnixStream::connect(&state.paths.socket).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let theirs = Hello {
        channel: Channel::Peer,
        protocol: 99,
        build: "b99".into(),
        wire: 0,
        time: 0,
    };
    write_hello(&mut s, &theirs).unwrap();
    assert_eq!(
        read_hello_reply(&mut s, Channel::Peer).unwrap(),
        HelloReply::Mismatch(Hello::ours(Channel::Peer))
    );
    assert!(read_frame::<_, PeerReply>(&mut s).is_err(), "closed");
    assert_eq!(state.stats.snapshot().version_mismatch, 1);
}

#[test]
fn serve_peers_false_refuses() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let cfg = Config {
        serve_peers: Some(false),
        ..slots(3)
    };
    let _state = w.start_in_process(&p, cfg, |_| {});
    let f = w.link(&p);
    // The link itself works, but the peer refuses every session.
    match f.connect(Purpose::Job, f.node(), PATIENCE) {
        Err(ConnectError::Refused(r)) => assert_eq!(r, Refusal::Disabled),
        other => panic!("{other:?}"),
    }
}

/// A peer daemon that refuses (`serve_peers = false`) says so at once, not after the whole
/// `peer_connect` window.
#[test]
fn refusal_is_answered_at_once() {
    let w = PeerWorld::new();
    let p = peer_dir(&w, "peer-a");
    let cfg = Config {
        serve_peers: Some(false),
        ..slots(3)
    };
    let _state = w.start_in_process(&p, cfg, |_| {});
    let mut o = w.client_options();
    o.peer_connect = 2 * PATIENCE;
    let f = link_at(
        &w,
        &p.join("state"),
        PeerWorld::address(&p.join("state")),
        &o,
    );
    let start = Instant::now();
    match f.connect(Purpose::Job, f.node(), 2 * PATIENCE) {
        Err(ConnectError::Refused(r)) => assert_eq!(r, Refusal::Disabled),
        other => panic!("{other:?}"),
    }
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}
/// `mmrc serve` and `mmrc remote` are gone (usage, exit 2, not wrapper mode).
#[test]
fn serve_and_remote_are_gone() {
    let f = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut c = std::process::Command::new(BIN);
        common::harness::scrub(&mut c);
        let out = c
            .args(args)
            .env("MMRC_DIR", f.path())
            .env("HOME", f.path())
            .env("MMRC_AUTOSTART", "0")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for cmd in ["serve", "remote"] {
        let (code, err) = run(&[cmd]);
        assert_eq!(code, Some(2), "{err}");
        assert!(err.contains(&format!("unknown command \"{cmd}\"")), "{err}");
        assert!(err.contains("Building:"), "usage: {err}");
    }
}
