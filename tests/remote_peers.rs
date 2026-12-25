//! The peers registry end to end: an in-process client `Daemon` in one farm with a loopback
//! peer (named `peer`), reached over the farm's TLS.

use crate::common;

use common::loopback::{PEER_HOST, PeerWorld, Proxy, disable};
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::{Daemon, Options};
use mmrc::daemon::slots::{Admission, Kind};
use mmrc::daemon::state::State;
use mmrc::depinfo::DepInfo;
use mmrc::farm::members::Body;
use mmrc::hashcache::hex;
use mmrc::net::identity::node_of;
use mmrc::protocol::{ClientMsg, read_frame, server_hello, write_frame};
use mmrc::remote::peers::{Ahead, Lost, Owner, PeerHandle, SyncFail, ToolchainState};
use mmrc::remote::proto::{Load, NodeId, PEER_PROTOCOL, PeerMsg, PeerReply, Purpose, Welcome};
use mmrc::remote::transport::{Link, PullError};
use mmrc::remote::xfer;
use mmrc::store::{Entry, OutputRef, Store};
use mmrc::sys::net::{UnixListener, UnixStream};
use mmrc::toolchain::{Toolchain, ToolchainCache};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert.
const PATIENCE: Duration = Duration::from_secs(60);

/// A peer config: 8 cores, `n` of them served to peers. Its store keeps what tests put
/// whatever the host's free space (`min_free_bytes = 0`: the 10 GiB floor would empty it on a
/// full temp volume).
fn serving(n: u32) -> Config {
    Config {
        cores: Some(8),
        serve_slots: Some(n),
        min_free_bytes: Some(0),
        ..Config::default()
    }
}

fn peer_state(p: &Path) -> PathBuf {
    p.join("state")
}

/// The client: an in-process daemon in the world's client dir with `tweak`ed options, in the
/// farm and knowing the addresses the test arranged before. Dropping it stops its links.
fn client(w: &PeerWorld, tweak: impl FnOnce(&mut Options)) -> Daemon {
    let dir = w.client_dir();
    let paths = Paths {
        socket: dir.join("daemon.sock"),
        config_file: dir.join("none.toml"),
        dir,
    };
    let mut opts = w.client_options();
    tweak(&mut opts);
    let mut cfg = Config {
        cores: Some(4),
        ..Config::default()
    };
    common::inproc::isolate(&mut cfg, &paths);
    w.hold(Daemon::new(&paths, cfg, opts))
}

/// Peer `PEER_HOST` in-process with `cfg`, in one farm with the client, which knows where it
/// listens. Returns its dir and state.
fn served_peer(w: &PeerWorld, cfg: Config) -> (PathBuf, Arc<State>) {
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    let peer = w.start_in_process(&p, cfg, |_| {});
    w.meet(&p);
    (p, peer)
}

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

/// The client's one connected peer, once its control session is up.
fn connected(st: &State) -> PeerHandle {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(h) = st.peers.connected().into_iter().next() {
            return h;
        }
        assert!(
            Instant::now() < deadline,
            "never connected: {:?}",
            st.peers.status()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Put `data` into `store` as the output of an entry under `key` (a blob no entry uses is
/// garbage to the store's eviction pass), held from before it is in place until its entry is,
/// as ingest stores it. Returns the blob's digest and the entry.
fn put_entry(
    store: &Store,
    dir: &Path,
    key: &[u8; 32],
    data: &[u8],
    tweak: impl FnOnce(&mut Entry),
) -> ([u8; 32], Entry) {
    std::fs::create_dir_all(dir).unwrap();
    let src = dir.join(hex(key));
    std::fs::write(&src, data).unwrap();
    let mut held = store.pending(&[]);
    let digest = held.put_blob(&src).unwrap();
    let mut entry = Entry {
        outputs: vec![OutputRef {
            path: "@MMRC_TARGET@/debug/deps/libx.rlib".into(),
            digest,
            exec: false,
            size: data.len() as u64,
        }],
        stdout: vec![],
        stderr: vec![],
        manifest: DepInfo::default(),
        dir_bound: false,
        compile_ms: 1,
        prekey: None,
        unit: None,
        remote: false,
    };
    tweak(&mut entry);
    store.put(key, &entry).unwrap();
    drop(held);
    (digest, entry)
}

#[test]
fn member_connects_and_reports_load() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let c = client(&w, |_| {});
    let st = c.state();
    let started = Instant::now();
    let row = wait_for("connected with a Load", || {
        let s = st.peers.status().pop()?;
        (s.state == "connected" && s.load_age_ms.is_some()).then_some(s)
    });
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(row.host, PEER_HOST);
    assert_eq!(row.slots_total, 3, "serve slots, not the peer's 8 cores");
    assert_eq!(row.slots_in_use, 0);
    assert_eq!(row.node.as_deref(), Some(&*hex16(&peer.node)));
    assert_eq!(row.build.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(row.toolchain, "not checked yet");
    let h = connected(st);
    assert_eq!(h.node(), peer.node);
    assert_eq!(h.welcome().slots, 3);
    assert!(h.load().is_some());
}

fn hex16(n: &[u8; 16]) -> String {
    n.iter().map(|b| format!("{b:02x}")).collect()
}

/// A free port on 127.0.0.1 nothing listens on.
fn dead_address() -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

#[test]
fn unreachable_member_reports_why() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    PeerWorld::introduce(
        &w.client_dir(),
        &PeerWorld::key_of(&peer_state(&p)),
        dead_address(),
    );
    let c = client(&w, |_| {});
    let state = wait_for("unreachable", || {
        let s = c.state().peers.status().pop()?.state;
        s.starts_with("unreachable").then_some(s)
    });
    assert!(state.contains("refused"), "{state}");
    assert!(c.state().peers.connected().is_empty());
}

#[test]
fn member_without_address_says_so() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    let c = client(&w, |_| {});
    let state = wait_for("unreachable", || {
        let s = c.state().peers.status().pop()?.state;
        s.starts_with("unreachable").then_some(s)
    });
    assert!(state.contains("no address is known for peer"), "{state}");
}

#[test]
fn pull_roundtrip() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let src = w.root.path().join("blobs");
    let (a, _) = put_entry(&peer_store, &src, &[1; 32], b"first blob", |_| {});
    let (b, _) = put_entry(&peer_store, &src, &[2; 32], &[7u8; 100_000], |_| {});
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    // A blob's digest alone gets neither the blob nor whether it is there.
    for blob in [(a, 10), ([0xee; 32], 10)] {
        match h.pull(&[blob], &local) {
            Err(PullError::Missing(d)) => assert_eq!(d, blob.0),
            other => panic!("{other:?}"),
        }
    }
    for key in [[1; 32], [2; 32]] {
        h.get(&key).unwrap().expect("its entry");
    }
    let n = h.pull(&[(a, 10), (b, 100_000)], &local).unwrap();
    assert_eq!(n, 10 + 100_000);
    assert!(local.has_blob(&a) && local.has_blob(&b));
    let row = c.state().peers.status().pop().unwrap();
    // The blobs crossed compressed: fewer bytes on the wire than their plaintext.
    assert_eq!(row.plain_received, n, "{row:?}");
    assert!(row.bytes_received > 0 && row.bytes_received < n, "{row:?}");
    assert!(row.bytes_sent > 0, "{row:?}");
}

#[test]
fn lookup_and_get_serve_the_peer_store() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let prekey = [5u8; 32];
    let manifest = DepInfo {
        files: vec![PathBuf::from("@MMRC_SRC@/src/lib.rs")],
        env: vec![],
    };
    let src = w.root.path().join("blobs");
    let (key, bound) = ([6u8; 32], [8u8; 32]);
    let (_, entry) = put_entry(&store, &src, &key, b"rlib bytes", |e| {
        e.prekey = Some(prekey);
        e.manifest = manifest.clone();
    });
    // After its entry: a manifest no entry leads from is the eviction pass's to delete.
    store.add_manifest(&prekey, &manifest).unwrap();
    put_entry(&store, &src, &bound, b"bound rlib", |e| e.dir_bound = true);

    let c = client(&w, |_| {});
    let h = connected(c.state());
    assert_eq!(h.lookup(&prekey).unwrap(), vec![manifest]);
    assert_eq!(h.get(&key).unwrap(), Some(entry));
    assert_eq!(h.get(&bound).unwrap(), None, "dir-bound");
    let s = peer.stats.snapshot();
    assert_eq!(s.served_lookups, 1);
    assert_eq!(s.served_hits, 1);
}

/// [`client`] with its config `tweak`ed.
fn client_with(w: &PeerWorld, tweak: impl FnOnce(&mut Config)) -> Daemon {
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
    tweak(&mut cfg);
    common::inproc::isolate(&mut cfg, &paths);
    w.hold(Daemon::new(&paths, cfg, w.client_options()))
}

/// The client's store for pushes, with two blobs (as two entries' outputs): returns it and
/// the blobs, each a digest and its size.
fn pushable(w: &PeerWorld) -> (Store, Vec<([u8; 32], u64)>) {
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    let src = w.root.path().join("client-blobs");
    let (a, _) = put_entry(&local, &src, &[1; 32], &[3u8; 50_000], |_| {});
    let (b, _) = put_entry(&local, &src, &[2; 32], &[4u8; 70_000], |_| {});
    (local, vec![(a, 50_000), (b, 70_000)])
}

/// A blob pushed as the file whose earlier version the peer got goes against that version,
/// proved held here: a small part of its bytes cross, and the peer stores it whole.
#[test]
fn pushes_go_against_the_version_the_peer_holds() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    let src = w.root.path().join("client-blobs");
    std::fs::create_dir_all(&src).unwrap();
    let mut v1 = vec![0u8; 2 << 20];
    blake3::Hasher::new()
        .update(b"pushed")
        .finalize_xof()
        .fill(&mut v1);
    let mut v2 = v1.clone();
    v2[1 << 20..(1 << 20) + 64].fill(7);
    let put = |name: &str, b: &[u8]| {
        let f = src.join(name);
        std::fs::write(&f, b).unwrap();
        local.pending(&[]).put_blob(&f).unwrap()
    };
    let (d1, d2) = (put("v1", &v1), put("v2", &v2));
    let n = v1.len() as u64;
    let c = client(&w, |o| {
        o.hooks.set_wire_level(3);
    });
    let h = connected(c.state());
    let path = Some("/w/t/debug/deps/libbig-1.rlib".to_string());
    let mut s = None;
    let none = Duration::ZERO;
    let pushed = h.push_on(&mut s, &[Ahead::Blob(d1, n, path.clone())], &local, none);
    assert_eq!(pushed.unwrap(), n);
    let before = s.as_ref().unwrap().bytes().0;
    let pushed = h.push_on(&mut s, &[Ahead::Blob(d2, n, path)], &local, none);
    assert_eq!(pushed.unwrap(), n);
    let sent = s.as_ref().unwrap().bytes().0 - before;
    h.end_push(s);
    assert!(sent < 64 << 10, "{sent} bytes for a blob of {n}");
    assert!(peer_store.has_blob_sized(&d1, n) && peer_store.has_blob_sized(&d2, n));
}

/// An rlib pushed after its rmeta goes without it, both only files here: little more than the
/// rlib's other member crosses, and the peer stores it whole.
#[test]
fn a_pushed_rlib_goes_without_an_rmeta_that_is_only_a_file() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    let deps = w.root.path().join("deps");
    std::fs::create_dir_all(&deps).unwrap();
    let mut rmeta = vec![0u8; 1 << 20];
    (blake3::Hasher::new().update(b"rmeta").finalize_xof()).fill(&mut rmeta);
    rmeta[..4].copy_from_slice(b"rust");
    let mut rlib = b"!<arch>\n".to_vec();
    for (name, data) in [("lib.rmeta/", &rmeta[..]), ("a.o/", &[5u8; 1000])] {
        let len = data.len();
        rlib.extend(format!("{name:<16}{:<12}{:<6}{:<6}{:<8}{len:<10}`\n", 0, 0, 0, 644).bytes());
        rlib.extend(data);
    }
    let files = [deps.join("libbig-1.rmeta"), deps.join("libbig-1.rlib")];
    std::fs::write(&files[0], &rmeta).unwrap();
    std::fs::write(&files[1], &rlib).unwrap();
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let mut s = None;
    let push = |s: &mut Option<_>, f: &std::path::Path| {
        h.push_on(s, &[Ahead::File(f.to_path_buf())], &local, Duration::ZERO)
            .unwrap()
    };
    assert_eq!(push(&mut s, &files[0]), rmeta.len() as u64);
    let before = s.as_ref().unwrap().bytes().0;
    push(&mut s, &files[1]);
    let sent = s.as_ref().unwrap().bytes().0 - before;
    h.end_push(s);
    assert!(
        sent < 64 << 10,
        "{sent} bytes for an rlib of {}",
        rlib.len()
    );
    let d = *blake3::hash(&rlib).as_bytes();
    assert!(peer_store.has_blob_sized(&d, rlib.len() as u64));
}

#[test]
fn push_sends_only_what_the_peer_lacks() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let (local, blobs) = pushable(&w);
    put_entry(
        &peer_store,
        &w.root.path().join("blobs"),
        &[1; 32],
        &[3u8; 50_000],
        |_| {},
    );
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let sent = h.push(&blobs, &local, Duration::from_secs(30)).unwrap();
    assert_eq!(sent, 70_000, "the blob the peer had stays here");
    assert!(peer_store.has_blob_sized(&blobs[1].0, blobs[1].1));
    assert_eq!(peer.stats.snapshot().received_ahead, 70_000);
    assert_eq!(c.state().stats.snapshot().sent_ahead, 70_000);
    // Again: the peer has both.
    assert_eq!(h.push(&blobs, &local, Duration::from_secs(30)).unwrap(), 0);
}

/// A push waits while a job's inputs have the uplink, and goes once they are sent; the link
/// still busy when its time is up, it sends nothing.
#[test]
fn push_waits_while_jobs_send_inputs() {
    use mmrc::remote::uplink::{Sending, Worth};
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let (local, blobs) = pushable(&w);
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let job = Sending::enter(&h.uplink(), Worth::default(), 1 << 20, 0.0, h.node());
    let short = Duration::from_millis(100);
    assert_eq!(h.push(&blobs, &local, short).unwrap(), 0);
    let (h2, b2) = (h.clone(), blobs.clone());
    let pushing = std::thread::spawn(move || h2.push(&b2, &local, Duration::from_secs(30)));
    std::thread::sleep(Duration::from_secs(1));
    assert!(!pushing.is_finished(), "a job sends inputs: the push waits");
    assert!(!peer_store.has_blob(&blobs[0].0));
    let freed = Instant::now();
    drop(job);
    assert_eq!(pushing.join().unwrap().unwrap(), 120_000);
    assert!(
        freed.elapsed() < Duration::from_secs(5),
        "{:?}",
        freed.elapsed()
    );
    assert!(blobs.iter().all(|(d, n)| peer_store.has_blob_sized(d, *n)));
}

/// Many blobs go in one offer: one frame asks the peer for all of them.
#[test]
fn a_push_offers_many_blobs_at_once() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    let dir = w.root.path().join("built");
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<Ahead> = (0..40u8)
        .map(|i| {
            let f = dir.join(format!("lib{i}.rmeta"));
            std::fs::write(&f, vec![i; 1000 + usize::from(i)]).unwrap();
            Ahead::File(f)
        })
        .collect();
    let mut s = None;
    // Opened first: its frames count apart.
    h.push_on(&mut s, &[], &local, Duration::ZERO).unwrap();
    let opened = s.as_ref().unwrap().bytes().1;
    let sent = h.push_on(&mut s, &files, &local, Duration::ZERO).unwrap();
    let received = s.as_ref().unwrap().bytes().1 - opened;
    // One `Need` of 40 digests, not 40 of one with a frame's head and tag each.
    assert!(received < 40 * 48, "{received}");
    assert_eq!(sent, (0..40).map(|i| 1000 + i).sum::<u64>());
    // Known there now: not even offered.
    let before = s.as_ref().unwrap().bytes();
    let again = h.push_on(&mut s, &files, &local, Duration::ZERO).unwrap();
    assert_eq!((again, s.as_ref().unwrap().bytes()), (0, before));
    // It stored what came before it closes.
    h.end_push(s);
    for i in 0..40u8 {
        let d = *blake3::hash(&vec![i; 1000 + usize::from(i)]).as_bytes();
        assert!(peer_store.has_blob_sized(&d, 1000 + u64::from(i)));
    }
}

/// Blobs a peer takes none of (more than it lets a client ship, a full store) are not taken for
/// held there: they are offered again, and what it does take goes on over the same session.
#[test]
fn a_refused_offer_leaves_its_blobs_unheld() {
    let w = PeerWorld::new();
    let cfg = Config {
        remote_max_ship_mb: Some(1),
        ..serving(3)
    };
    let (_p, peer) = served_peer(&w, cfg);
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let local = Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap();
    let dir = w.root.path().join("built");
    std::fs::create_dir_all(&dir).unwrap();
    let file = |name: &str, n: usize| {
        let (f, data) = (dir.join(name), vec![n as u8; n]);
        std::fs::write(&f, &data).unwrap();
        (Ahead::File(f), *blake3::hash(&data).as_bytes(), n as u64)
    };
    let (big, big_digest, big_len) = file("libbig.rmeta", (2 << 20) + 3);
    let (small, small_digest, small_len) = file("libsmall.rmeta", 1007);
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let mut s = None;
    let mut push = |a: &Ahead| {
        let sent = h.push_on(&mut s, std::slice::from_ref(a), &local, Duration::ZERO);
        (sent.unwrap(), s.as_ref().expect("still open").bytes().0)
    };
    let (sent, wire) = push(&big);
    assert_eq!(sent, 0);
    assert!(!peer_store.has_blob(&big_digest));
    assert!(!h.holds().has(&big_digest), "taken for held there");
    let (sent, again) = push(&big);
    assert!(sent == 0 && again > wire, "not offered again");
    assert_eq!(push(&small).0, small_len);
    assert!(h.holds().has(&small_digest) && !h.holds().has(&big_digest));
    h.end_push(s);
    assert!(peer_store.has_blob_sized(&small_digest, small_len));
    assert!(!peer_store.has_blob_sized(&big_digest, big_len));
}

/// Metered: transfers favour bytes (level 9 at a metered link's bandwidth, and above the level
/// an unmetered link of the same bandwidth gets), `Load`s come every 5 s, the planner sends no
/// probe, and a 100 MB job is expected to finish there well after a 10 s compile here.
#[test]
fn a_metered_link_spends_few_bytes() {
    let w = PeerWorld::new();
    let (_p, _peer) = served_peer(&w, serving(3));
    let c = client_with(&w, |cfg| cfg.metered = Some(mmrc::config::Metered::Yes));
    let h = wait_for("the session metered", || {
        let h = c.state().peers.connected().into_iter().next()?;
        h.metered().then_some(h)
    });
    let p = h.policy(None, 4, 4);
    assert!(p.metered);
    let level = h.wire(None, 4).level;
    let unmetered = xfer::Policy {
        metered: false,
        ..p
    };
    assert!(level >= xfer::choose_level(&unmetered, xfer::Profile::Binary));
    let cellular = xfer::Policy {
        bandwidth: 2.5e6,
        ..p
    };
    assert_eq!(xfer::choose_level(&cellular, xfer::Profile::Binary), 9);
    assert!(!h.try_probe(), "no probe over a metered link");
    let next = |after: Instant| {
        wait_for("a Load", || {
            let (_, at) = h.load()?;
            (at > after).then_some(at)
        })
    };
    let first = next(h.load().unwrap().1);
    let second = next(first);
    let every = second - first;
    assert!(every >= Duration::from_millis(4500), "{every:?}");
    h.record_overhead(Duration::from_millis(200));
    let here = Duration::from_secs(10);
    let there = h.finish(here, Some(100_000_000)).unwrap();
    assert!(there > here + Duration::from_secs(45), "{there:?}");
}

#[test]
fn push_sends_nothing_over_a_metered_way() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let (local, blobs) = pushable(&w);
    let c = client_with(&w, |cfg| cfg.metered = Some(mmrc::config::Metered::Yes));
    let h = wait_for("the session metered", || {
        let h = c.state().peers.connected().into_iter().next()?;
        h.metered().then_some(h)
    });
    assert!(!h.speculation_allowed());
    assert_eq!(h.push(&blobs, &local, Duration::from_secs(30)).unwrap(), 0);
    assert!(!peer_store.has_blob(&blobs[0].0));
    // The registry sends nothing ahead either.
    let key = [1u8; 32];
    c.state().prefetch.working(1, &h, true);
    c.state()
        .prefetch
        .finished(1, &Arc::new(local), &key, &Default::default());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(peer.stats.snapshot().received_ahead, 0);
}

#[test]
fn finished_units_go_ahead_to_peers_working_in_the_build() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let local = Arc::new(Store::open(&w.root.path().join("client-store"), u64::MAX).unwrap());
    let src = w.root.path().join("client-blobs");
    let rmeta = |e: &mut Entry| e.outputs[0].path = "@MMRC_TARGET@/debug/deps/libx.rmeta".into();
    let (meta, _) = put_entry(&local, &src, &[1; 32], &[5u8; 30_000], rmeta);
    let (rlib, _) = put_entry(&local, &src, &[2; 32], &[6u8; 40_000], |_| {});
    let c = client(&w, |_| {});
    let h = connected(c.state());
    let st = c.state();
    // A build that runs: what waits for one that ended is dropped.
    let build = std::process::id();
    // Another build's peer gets nothing.
    st.prefetch.working(build, &h, false);
    st.prefetch
        .finished(8, &local, &[1; 32], &Default::default());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!peer_store.has_blob(&meta));
    // The rmeta goes ahead; the rlib only once the peer links units of the build.
    st.prefetch
        .finished(build, &local, &[1; 32], &Default::default());
    wait_for("the rmeta there", || {
        peer_store.has_blob(&meta).then_some(())
    });
    st.prefetch
        .finished(build, &local, &[2; 32], &Default::default());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!peer_store.has_blob(&rlib));
    st.prefetch.working(build, &h, true);
    st.prefetch
        .finished(build, &local, &[2; 32], &Default::default());
    wait_for("the rlib there", || {
        peer_store.has_blob(&rlib).then_some(())
    });
    // An rmeta rustc just wrote goes ahead from its file, before the unit finishes.
    let written = w.root.path().join("libwritten.rmeta");
    std::fs::write(&written, [9u8; 20_000]).unwrap();
    let digest = *blake3::hash(&[9u8; 20_000]).as_bytes();
    st.prefetch.rmeta_written(build, &local, &written);
    wait_for("the written rmeta there", || {
        peer_store.has_blob_sized(&digest, 20_000).then_some(())
    });
}

/// A peer the test serves itself, reached through a relay.
struct Hung {
    /// Every connection it took.
    conns: Arc<Mutex<Vec<UnixStream>>>,
}

impl Hung {
    /// End every session it serves.
    fn cut(&self) {
        for c in self.conns.lock().unwrap().drain(..) {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// A peer that welcomes every connection (as its own node) and never answers a request. It
/// pushes a `Load` every 50 ms until the first request, then one more right after it, then
/// nothing: the connection stays open.
fn hung_peer(w: &PeerWorld) -> Hung {
    hung_peer_with(w, None, u32::MAX)
}

/// [`hung_peer`], welcoming as `node` when given, and at most `sessions` client control
/// sessions: a later one gets EOF before `Welcome`, so the view stays down after the hung
/// session is lost.
fn hung_peer_with(w: &PeerWorld, node: Option<NodeId>, sessions: u32) -> Hung {
    let dir = w.root.path().join(PEER_HOST).join("state");
    std::fs::create_dir_all(&dir).unwrap();
    let node = node.unwrap_or_else(|| node_of(&PeerWorld::key_of(&dir)));
    let sock = w.root.path().join("hung.sock");
    let l = UnixListener::bind(&sock).unwrap();
    let welcomed = Arc::new(AtomicU32::new(0));
    let conns = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let all = conns.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(c) = c else { return };
            all.lock().unwrap().push(c.try_clone().unwrap());
            let welcomed = welcomed.clone();
            std::thread::spawn(move || hang(c, node, &welcomed, sessions));
        }
    });
    w.relayed(PEER_HOST, &sock);
    Hung { conns }
}

fn hang(mut c: UnixStream, node: [u8; 16], welcomed: &AtomicU32, sessions: u32) {
    if server_hello(&mut c).is_err() {
        return;
    }
    let Ok(ClientMsg::Peer(hello)) = read_frame::<_, ClientMsg>(&mut c) else {
        return;
    };
    if hello.purpose == Purpose::Control && welcomed.fetch_add(1, Ordering::SeqCst) >= sessions {
        return;
    }
    let welcome = Welcome {
        metered: false,
        takes_commands: true,
        vpn: Default::default(),
        direct: Default::default(),
        protocol: PEER_PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        node,
        host_triple: "x".into(),
        runs: Vec::new(),
        cores: 8,
        slots: 3,
        link: None,
        toolchains: vec![],
        developer_dir: None,
    };
    if write_frame(&mut c, &PeerReply::Welcome(welcome)).is_err() {
        return;
    }
    let asked = Arc::new(AtomicBool::new(false));
    let load = PeerReply::Load(Load {
        slots_total: 3,
        slots_in_use: 0,
        queued: 0,
        served_jobs_running: 0,
        free: 3,
        mem_headroom_mb: 1 << 20,
        ..Load::default()
    });
    let (mut out, flag, l) = (c.try_clone().unwrap(), asked.clone(), load.clone());
    std::thread::spawn(move || {
        while !flag.load(Ordering::SeqCst) {
            if write_frame(&mut out, &l).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let mut out = c.try_clone().unwrap();
    while let Ok(m) = read_frame::<_, PeerMsg>(&mut c) {
        // The client answers each `Load` with `Alive`: that is no request.
        if !matches!(m, PeerMsg::Alive { .. }) && !asked.swap(true, Ordering::SeqCst) {
            let _ = write_frame(&mut out, &load);
        }
    }
}

/// Ask `h` a `Lookup` on a thread of its own; its result arrives on the channel.
fn pending_lookup(h: &PeerHandle) -> mpsc::Receiver<Result<Vec<DepInfo>, Lost>> {
    let (tx, rx) = mpsc::channel();
    let h = h.clone();
    std::thread::spawn(move || {
        let _ = tx.send(h.lookup(&[1; 32]));
    });
    rx
}

#[test]
fn pending_requests_fail_when_session_lost() {
    let w = PeerWorld::new();
    let hung = hung_peer(&w);
    let c = client(&w, |o| {
        // Only the session's end fails the request here, not its silence.
        o.peer_stale = PATIENCE;
    });
    let h = connected(c.state());
    let rx = pending_lookup(&h);
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "pending until the session ends"
    );
    hung.cut();
    assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), Err(Lost));
    assert_eq!(h.request(|id| PeerMsg::Get { id, key: [1; 32] }), Err(Lost));
}

#[test]
fn silent_session_lost_after_peer_stale() {
    let w = PeerWorld::new();
    // One session, and a session lost to silence is retried after `peer_backoff`: the view
    // stays down while the test looks at it.
    let _hung = hung_peer_with(&w, None, 1);
    let stale = Duration::from_millis(300);
    let c = client(&w, |o| {
        o.peer_stale = stale;
        o.peer_backoff = PATIENCE;
        // Its keys come home at once (the grace is `owner_set_has_30s_hysteresis`'s).
        o.member_grace = Duration::ZERO;
    });
    let st = c.state();
    // Silence counts from the session's last frame, heard while connecting.
    let asked = Instant::now();
    let h = connected(st);
    let rx = pending_lookup(&h);
    assert_eq!(rx.recv_timeout(PATIENCE).unwrap(), Err(Lost));
    let took = asked.elapsed();
    assert!(took >= stale, "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    // The request fails a moment before the session is taken down.
    let deadline = Instant::now() + PATIENCE;
    while !st.peers.connected().is_empty() {
        assert!(Instant::now() < deadline, "the lost session still counts");
        std::thread::sleep(Duration::from_millis(1));
    }
    for i in 0..200u32 {
        let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
        assert!(matches!(st.peers.owner(&prekey), Owner::Me));
    }
}

/// A peer whose `Welcome` names another node than its member's key is no peer: it never counts
/// as connected and never owns a key.
#[test]
fn welcome_as_another_node_is_not_a_peer() {
    let w = PeerWorld::new();
    let _hung = hung_peer_with(&w, Some([5; 16]), u32::MAX);
    let c = client(&w, |_| {});
    let st = c.state();
    let row = wait_for("incompatible", || {
        let s = st.peers.status().pop()?;
        s.state.starts_with("incompatible").then_some(s)
    });
    assert!(row.state.contains("not as this member's node"), "{row:?}");
    assert!(st.peers.connected().is_empty());
    for i in 0..100u32 {
        let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
        assert!(matches!(st.peers.owner(&prekey), Owner::Me));
    }
}

/// A record added on the client reaches the peer it holds a session with, though the peer
/// never dials the client, and the peer's records reach the client: both end with the same.
#[test]
fn records_reach_a_peer_holding_others() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    disable(&peer_state(&p), &PeerWorld::key_of(&w.client_dir()));
    let peer = w.start_in_process(&p, serving(3), |_| {});
    w.meet(&p);
    let c = client(&w, |_| {});
    let st = c.state();
    connected(st);
    let before = st.membership.digest();
    st.membership
        .add(Body::Name {
            name: "renamed".into(),
        })
        .unwrap();
    // (The peer may hold it already: a record goes out as it is signed.)
    assert_ne!(st.membership.digest(), before);
    wait_for("the peer holds the client's records", || {
        (peer.membership.digest() == st.membership.digest()).then_some(())
    });
    assert_eq!(
        peer.membership.name_of(&st.membership.key()).as_deref(),
        Some("renamed")
    );
}

/// A member disabled here is dropped and comes back when enabled; a removed member is dropped.
#[test]
fn membership_changes_add_and_drop_peers() {
    let w = PeerWorld::new();
    let (p, _peer) = served_peer(&w, serving(3));
    let c = client(&w, |_| {});
    let st = c.state();
    connected(st);
    let key = PeerWorld::key_of(&peer_state(&p));
    let id = hex(&key);
    st.membership.set_local(|l| {
        l.disabled.insert(id.clone());
    });
    wait_for("dropped when disabled", || {
        st.peers.status().is_empty().then_some(())
    });
    assert!(st.peers.connected().is_empty());
    st.membership.set_local(|l| {
        l.disabled.remove(&id);
    });
    connected(st);
    st.membership.add(Body::Remove { key }).unwrap();
    wait_for("dropped when removed", || {
        st.peers.status().is_empty().then_some(())
    });
    assert!(st.peers.connected().is_empty());
}

#[test]
fn capacity_wakes_registered_waker() {
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(1));
    let full = peer.admission.try_acquire(Kind::Remote).unwrap();
    // Another machine's job waits there: no place for one more.
    let waits = peer.peer_waits.enter([9; 16]);
    let c = client(&w, |_| {});
    let st = c.state();
    wait_for("a full Load", || {
        let s = st.peers.status().pop()?;
        (s.load_age_ms.is_some() && s.slots_in_use == 1).then_some(())
    });
    // A local compile waiting for a slot, to be woken when the peer has room.
    let adm = Admission::new(1, 0, None);
    let _busy = adm.try_acquire(Kind::Local).unwrap();
    let ticket = adm.ticket(Kind::Local);
    st.peers.on_capacity(ticket.waker());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let checks = AtomicU32::new(0);
        // The first check is the up-front one; the next follows a wake.
        let woken = ticket.wait(&|| checks.fetch_add(1, Ordering::SeqCst) >= 1);
        let _ = tx.send(woken.is_none());
    });
    let every = peer.opts.load_every;
    assert!(
        rx.recv_timeout(3 * every).is_err(),
        "not woken while the peer is full"
    );
    drop((full, waits));
    assert_eq!(
        rx.recv_timeout(PATIENCE),
        Ok(true),
        "woken, gave up waiting"
    );
}

// --- Toolchain state: the peer runs as its own process with an empty HOMEBREW_PREFIX and
// RUSTUP_HOME, so it lacks the local toolchain; the fake syncer records its calls. ---

#[derive(Clone)]
enum Sync {
    /// Link `<RUSTUP_HOME>/toolchains/<release>-<host>` to the local sysroot.
    Link,
    Fail(String),
    Nothing,
    /// `Link`, once the gate opens (a sync held under way).
    Gated(Arc<Gate>),
}

/// Holds a gated sync until `open`.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    cv: std::sync::Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.cv.wait(open).unwrap();
        }
    }
}

struct Fake {
    rustup_home: PathBuf,
    calls: usize,
    sync: Sync,
}

/// The fake syncers' state, by the peer's key (tests run in parallel).
static FAKES: Mutex<Option<HashMap<String, Fake>>> = Mutex::new(None);

fn fake_syncer(link: &Link, _node: NodeId, tc: &Toolchain) -> Result<(), SyncFail> {
    let peer = hex(&link.target().key);
    let gate = {
        let mut g = FAKES.lock().unwrap();
        let f = g.as_mut().unwrap().get_mut(&peer).expect("registered");
        f.calls += 1;
        match &f.sync {
            Sync::Gated(gate) => Some(gate.clone()),
            _ => None,
        }
    };
    if let Some(gate) = gate {
        gate.wait();
    }
    let g = FAKES.lock().unwrap();
    let f = &g.as_ref().unwrap()[&peer];
    match &f.sync {
        Sync::Link | Sync::Gated(_) => {
            let tcs = f.rustup_home.join("toolchains");
            std::fs::create_dir_all(&tcs).unwrap();
            let name = format!("{}-{}", tc.release, tc.host);
            mmrc::sys::fs::symlink(&tc.sysroot, tcs.join(name)).unwrap();
            Ok(())
        }
        Sync::Fail(text) => Err(SyncFail::Fix(text.clone())),
        Sync::Nothing => Ok(()),
    }
}

fn syncer_calls(peer: &str) -> usize {
    let g = FAKES.lock().unwrap();
    g.as_ref().unwrap()[peer].calls
}

/// The real rustc on PATH, as its sysroot's `bin/rustc` (not a rustup proxy).
fn real_rustc() -> PathBuf {
    let out = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let sysroot = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());
    std::fs::canonicalize(sysroot.join("bin").join(mmrc::sys::fs::exe_name("rustc"))).unwrap()
}

/// The local toolchain, fingerprinted as a peer fingerprints its candidates.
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

/// A toolchain world: a peer process without the local toolchain (its rustup home is
/// `rustup`, set up by `prepare`), and a client with the fake syncer `sync`.
struct TcWorld {
    /// The peer's dir, Homebrew prefix and rustup home.
    p: PathBuf,
    brew: PathBuf,
    rustup: PathBuf,
    peer: mmrc::spawn::LongChild,
    /// The peer's key, in hex.
    key: String,
    client: Daemon,
    /// Dropped last: it waits until nothing holds the client.
    w: PeerWorld,
}

impl TcWorld {
    fn start_peer(w: &PeerWorld, p: &Path, brew: &Path, rustup: &Path) -> mmrc::spawn::LongChild {
        w.start_daemon(
            p,
            &[
                ("HOMEBREW_PREFIX", brew.to_str().unwrap()),
                ("RUSTUP_HOME", rustup.to_str().unwrap()),
            ],
        )
    }

    /// Restart the peer daemon (same state dir, so the same key): the client's control
    /// session ends and a new one starts.
    fn restart_peer(&mut self) {
        let _ = self.peer.kill();
        let _ = self.peer.wait();
        let state = peer_state(&self.p);
        let _ = std::fs::remove_file(state.join("daemon.sock"));
        let _ = std::fs::remove_file(state.join("farm-port"));
        self.peer = TcWorld::start_peer(&self.w, &self.p, &self.brew, &self.rustup);
        PeerWorld::introduce_peer(self.client.state(), &self.p);
    }

    /// Install `tc` in the peer's rustup home, as an exact rustup toolchain.
    fn install(&self, tc: &Toolchain) -> PathBuf {
        let dir = self.rustup.join("toolchains");
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join(format!("{}-{}", tc.release, tc.host));
        mmrc::sys::fs::symlink(&tc.sysroot, &link).unwrap();
        link
    }
}

impl Drop for TcWorld {
    fn drop(&mut self) {
        let _ = self.peer.kill();
        let _ = self.peer.wait();
    }
}

fn tc_world(sync: Sync, prepare: impl FnOnce(&Path)) -> TcWorld {
    let w = PeerWorld::new();
    let p = w.peer(
        PEER_HOST,
        "cores = 8\nserve_slots = 3\nmin_free_bytes = 0\n",
    );
    w.pair(&p);
    let (brew, rustup) = (p.join("brew"), p.join("rustup"));
    std::fs::create_dir_all(&brew).unwrap();
    std::fs::create_dir_all(&rustup).unwrap();
    prepare(&rustup);
    let peer = TcWorld::start_peer(&w, &p, &brew, &rustup);
    w.meet(&p);
    let key = hex(&PeerWorld::key_of(&peer_state(&p)));
    FAKES.lock().unwrap().get_or_insert_default().insert(
        key.clone(),
        Fake {
            rustup_home: rustup.clone(),
            calls: 0,
            sync,
        },
    );
    let client = client(&w, |o| {
        // A restarted peer is reconnected to promptly.
        o.peer_backoff = Duration::from_millis(50);
        o.peer_backoff_max = Duration::from_millis(200);
    });
    client.state().peers.set_syncer(fake_syncer);
    TcWorld {
        w,
        p,
        brew,
        rustup,
        peer,
        key,
        client,
    }
}

/// `ensure_toolchain` once it no longer says `Checking` or `Syncing`.
fn settled(h: &PeerHandle, tc: &Arc<Toolchain>) -> ToolchainState {
    wait_for("toolchain state settles", || match h.ensure_toolchain(tc) {
        ToolchainState::Checking | ToolchainState::Syncing => None,
        s => Some(s),
    })
}

#[test]
fn mismatch_syncs_once_then_ready() {
    let t = tc_world(Sync::Link, |_| {});
    let tc = local_toolchain();
    let h = connected(t.client.state());
    assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
    let second = h.ensure_toolchain(&tc);
    assert!(
        matches!(second, ToolchainState::Checking | ToolchainState::Syncing),
        "{second:?}"
    );
    assert_eq!(settled(&h, &tc), ToolchainState::Ready);
    assert_eq!(syncer_calls(&t.key), 1);
    assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready);
    assert_eq!(syncer_calls(&t.key), 1);
    assert_eq!(t.client.state().peers.status()[0].toolchain, "ready");
    let _ = &t.w;
}

/// The real install request: a peer with `accept_toolchain_installs = false` says so, and its
/// answer reaches the status.
#[test]
fn peer_refusing_installs_reports_why() {
    let w = PeerWorld::new();
    let p = w.peer(
        PEER_HOST,
        "cores = 8
serve_slots = 3
min_free_bytes = 0
accept_toolchain_installs = false
",
    );
    w.pair(&p);
    let (brew, rustup) = (p.join("brew"), p.join("rustup"));
    std::fs::create_dir_all(&brew).unwrap();
    std::fs::create_dir_all(&rustup).unwrap();
    let mut peer = TcWorld::start_peer(&w, &p, &brew, &rustup);
    w.meet(&p);
    let c = client(&w, |_| {});
    let tc = local_toolchain();
    let h = connected(c.state());
    match (settled(&h, &tc), mmrc::toolchain::LocalOnly::of(&tc)) {
        (ToolchainState::Unavailable(why), None) => {
            assert!(why.contains("accept_toolchain_installs = false"), "{why}");
        }
        (ToolchainState::LocalOnly(l), Some(want)) => assert_eq!(l, want),
        (s, l) => panic!("{s:?} for a local toolchain {l:?}"),
    }
    drop(c);
    let _ = peer.kill();
    let _ = peer.wait();
}

#[test]
fn sync_error_text_reaches_status() {
    let fix = "install it on peer";
    let t = tc_world(Sync::Fail(fix.into()), |_| {});
    let tc = local_toolchain();
    let h = connected(t.client.state());
    assert_eq!(settled(&h, &tc), ToolchainState::Unavailable(fix.into()));
    assert_eq!(t.client.state().peers.status()[0].toolchain, fix);
    assert_eq!(syncer_calls(&t.key), 1);
}

/// The peer's only candidate has the local `-vV` identity but is another build (a cloned
/// sysroot with a marker file): it answers `have: false`, and a sync that installs nothing
/// leaves it unavailable.
#[test]
fn matching_id_checked_lazily() {
    let rustc = real_rustc();
    let vv = std::process::Command::new(&rustc)
        .arg("-vV")
        .output()
        .unwrap()
        .stdout;
    let vv = String::from_utf8(vv).unwrap();
    let tc = local_toolchain();
    let host = tc.host.clone();
    let t = tc_world(Sync::Nothing, |rustup| {
        let clone = rustup.join("toolchains/clone");
        std::fs::create_dir_all(clone.join("bin")).unwrap();
        let lib = clone.join("lib/rustlib").join(&host).join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::write(lib.join("marker"), "another build").unwrap();
        #[cfg(unix)]
        {
            let lines: Vec<String> = vv.lines().map(|l| format!("'{l}'")).collect();
            common::loopback::write_script(
                &clone.join("bin/rustc"),
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = -vV ]; then\n printf '%s\\n' {}\nelse\n echo '{}'\nfi\n",
                    lines.join(" "),
                    clone.display()
                ),
            );
        }
        #[cfg(windows)]
        common::program::build(
            &[("VV", &vv.replace("\r\n", "\n")), ("SYSROOT", &clone)],
            "fn main() {
    let vv = std::env::args().nth(1).as_deref() == Some(\"-vV\");
    print!(\"{}\", if vv { VV.into() } else { format!(\"{SYSROOT}\\n\") });
}",
            &clone.join("bin/rustc.exe"),
        );
    });
    let h = connected(t.client.state());
    let lists = h.toolchains();
    assert_eq!(lists.len(), 1, "{lists:?}");
    assert_eq!(lists[0].id, tc.id(), "the local -vV identity");
    let want = format!(
        "synced, but peer still lacks toolchain {}",
        &hex(&tc.fingerprint)[..12]
    );
    assert_eq!(settled(&h, &tc), ToolchainState::Unavailable(want));
    assert_eq!(syncer_calls(&t.key), 1);
}

/// Toolchain answers last one control session: after the user installs the toolchain
/// on the peer as the fix says, the next session asks again and the peer is used, without a
/// daemon restart here.
#[test]
fn fixed_peer_used_again_on_next_session() {
    let mut t = tc_world(Sync::Nothing, |_| {});
    let tc = local_toolchain();
    let h = connected(t.client.state());
    assert!(matches!(settled(&h, &tc), ToolchainState::Unavailable(_)));
    t.install(&tc);
    assert!(
        matches!(h.ensure_toolchain(&tc), ToolchainState::Unavailable(_)),
        "kept for the session"
    );
    t.restart_peer();
    wait_for("ready on the new session", || {
        (h.ensure_toolchain(&tc) == ToolchainState::Ready).then_some(())
    });
    assert_eq!(syncer_calls(&t.key), 1, "synced once, on the first session");
}

/// A `Ready` does not outlive its session: a peer restarted without the toolchain is asked
/// again and is no longer used.
#[test]
fn stale_ready_dropped_after_peer_restart() {
    let tc = local_toolchain();
    let mut t = tc_world(Sync::Nothing, |_| {});
    let link = t.install(&tc);
    let h = connected(t.client.state());
    assert_eq!(settled(&h, &tc), ToolchainState::Ready);
    // A link to a directory: a file on Unix, a directory on Windows.
    std::fs::remove_file(&link)
        .or_else(|_| std::fs::remove_dir(&link))
        .unwrap();
    t.restart_peer();
    wait_for("unavailable on the new session", || {
        matches!(h.ensure_toolchain(&tc), ToolchainState::Unavailable(_)).then_some(())
    });
}

/// A sync held under way.
fn gated_world() -> (TcWorld, Arc<Gate>, Arc<Toolchain>, PeerHandle) {
    let gate = Arc::new(Gate::default());
    let t = tc_world(Sync::Gated(gate.clone()), |_| {});
    let tc = local_toolchain();
    let h = connected(t.client.state());
    assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
    wait_for("the sync starts", || {
        (h.ensure_toolchain(&tc) == ToolchainState::Syncing).then_some(())
    });
    (t, gate, tc, h)
}

/// A reload during a sync keeps it: no check concludes "still lacks" while it runs,
/// and its answer is kept once it ends.
#[test]
fn reload_during_sync_then_ready() {
    let (t, gate, tc, h) = gated_world();
    let st = t.client.state();
    st.peers.reload(&st.cfg());
    let during = wait_for("a state after the reload", || {
        match h.ensure_toolchain(&tc) {
            ToolchainState::Checking => None,
            s => Some(s),
        }
    });
    assert_eq!(during, ToolchainState::Syncing);
    gate.open();
    assert_eq!(settled(&h, &tc), ToolchainState::Ready);
    assert_eq!(syncer_calls(&t.key), 1);
}

/// A new control session during a sync: its check waits for the sync, never
/// concluding "still lacks", and takes the sync's answer.
#[test]
fn new_session_during_sync_waits_then_ready() {
    let (mut t, gate, tc, h) = gated_world();
    t.restart_peer();
    // The old session's `Syncing` stays until the new session starts and forgets it.
    wait_for("the new session checks again", || {
        (h.ensure_toolchain(&tc) == ToolchainState::Checking).then_some(())
    });
    let during = wait_for("a state on the new session", || {
        match h.ensure_toolchain(&tc) {
            ToolchainState::Checking => None,
            s => Some(s),
        }
    });
    assert_eq!(during, ToolchainState::Syncing);
    gate.open();
    assert_eq!(settled(&h, &tc), ToolchainState::Ready);
    assert_eq!(syncer_calls(&t.key), 1);
}

/// The control thread follows the link: while the peer can't be reached it waits on the link's
/// state, and once the link is back up the session is re-established at once, not after a
/// backoff of its own.
#[test]
fn control_session_follows_link_back_up() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    // The peer never dials the client, so the client learns no direct address of it.
    disable(&peer_state(&p), &PeerWorld::key_of(&w.client_dir()));
    let _peer = w.start_in_process(&p, serving(3), |_| {});
    let proxy = Proxy::start(PeerWorld::address(&peer_state(&p)));
    PeerWorld::introduce(
        &w.client_dir(),
        &PeerWorld::key_of(&peer_state(&p)),
        proxy.at,
    );
    let c = client(&w, |o| {
        o.peer_backoff = Duration::from_millis(100);
        o.peer_backoff_max = Duration::from_millis(400);
    });
    let st = c.state();
    connected(st);
    proxy.cut();
    wait_for("the link down", || {
        let s = st.peers.status().pop()?;
        s.connection.starts_with("down").then_some(())
    });
    assert!(st.peers.connected().is_empty());
    proxy.mend();
    wait_for("the link back up", || {
        let s = st.peers.status().pop()?;
        s.connection.starts_with("up").then_some(())
    });
    let back = Instant::now();
    connected(st);
    assert!(
        back.elapsed() < Duration::from_secs(10),
        "reconnected {:?} after the link came back",
        back.elapsed()
    );
}

/// A reload asks the peer again: a peer fixed while its session stays up is used, with no
/// session restart.
#[test]
fn reload_asks_toolchain_again() {
    let t = tc_world(Sync::Nothing, |_| {});
    let tc = local_toolchain();
    let st = t.client.state();
    let h = connected(st);
    assert!(matches!(settled(&h, &tc), ToolchainState::Unavailable(_)));
    t.install(&tc);
    assert!(matches!(
        h.ensure_toolchain(&tc),
        ToolchainState::Unavailable(_)
    ));
    st.peers.reload(&st.cfg());
    assert_eq!(settled(&h, &tc), ToolchainState::Ready);
    let now = st.peers.connected();
    assert_eq!(now.len(), 1);
    assert_eq!(now[0].node(), h.node(), "the same peer");
    assert_eq!(syncer_calls(&t.key), 1);
}

/// Cargo's jobs count the serve slots a peer's latest `Load` offers and a third more, and only
/// while its `Load`s keep coming.
#[test]
fn cargo_jobs_follow_the_peers_live_slots() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    let _peer = w.start_in_process(&p, serving(3), |o| {
        o.load_every = Duration::from_secs(3600);
    });
    w.meet(&p);
    let c = client_with(&w, |_| {});
    let st = c.state();
    let local = st.slots_summary().0;
    wait_for("the peer's slots counted", || {
        (mmrc::daemon::server::farm_jobs(st) == local + 3 + 1).then_some(())
    });
    wait_for("its slots dropped once its Loads stopped", || {
        (mmrc::daemon::server::farm_jobs(st) == local).then_some(())
    });
}

/// A build script's run of a registry package with target dir `<root>/<t>`: its `OUT_DIR`
/// made (empty), the package under `<root>/cargo-home`, the script binary `<root>/script`.
fn script_run(root: &Path, t: &str) -> (mmrc::protocol::ScriptRun, PathBuf) {
    let target = root.join(t);
    let out = target.join("debug/build/p/0123/out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(target.join("CACHEDIR.TAG"), b"").unwrap();
    let home = root.join("cargo-home");
    let pkg = home.join("registry/src/index-0123456789abcdef/p-1.0.0");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::write(pkg.join("build.rs"), "fn main() {}\n").unwrap();
    std::fs::write(root.join("script"), b"a build script binary").unwrap();
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let env = [
        ("HOME", s(root)),
        ("CARGO_HOME", s(&home)),
        ("CARGO_MANIFEST_DIR", s(&pkg)),
        ("OUT_DIR", s(&out)),
        ("CARGO_PKG_NAME", "p".to_string()),
        ("CARGO_PKG_VERSION", "1.0.0".to_string()),
        ("TARGET", "aarch64-apple-darwin".to_string()),
        ("PATH", std::env::var("PATH").unwrap_or_default()),
    ]
    .map(|(k, v)| (k.to_string(), v))
    .to_vec();
    let run = mmrc::protocol::ScriptRun {
        script: s(&root.join("script")),
        cwd: s(&pkg),
        env,
    };
    (run, out)
}

/// What the run of [`script_run`] writes in `out`, and prints.
fn script_writes(out: &Path) -> Vec<u8> {
    std::fs::write(
        out.join("gen.rs"),
        format!("pub const OUT: &str = \"{}\";\n", out.display()),
    )
    .unwrap();
    std::fs::create_dir_all(out.join("lib")).unwrap();
    std::fs::write(out.join("lib/libx.a"), [0u8, 1, 2, 3]).unwrap();
    format!(
        "cargo:rerun-if-changed=build.rs\ncargo:rustc-link-search=native={}/lib\n",
        out.display()
    )
    .into_bytes()
}

/// A build script's run verified on the peer (two runs in different target dirs) is restored
/// here from the peer's store, with this target dir's paths; then it is in this machine's
/// store too.
#[test]
fn script_run_restored_from_a_peer() {
    use mmrc::daemon::scripts::{Looked, lookup, store};
    let w = PeerWorld::new();
    let (_p, peer) = served_peer(&w, serving(3));
    let c = client_with(&w, |cfg| cfg.min_free_bytes = Some(0));
    connected(c.state());
    let root = w.root.path().join("scripts");
    for t in ["a", "b"] {
        let (run, out) = script_run(&root, t);
        assert_eq!(lookup(&peer, &run, &|| {}), Looked::Miss { store: true });
        let stdout = script_writes(&out);
        store(&peer, &run, &stdout, 1000, true, &|| {});
    }
    assert_eq!(peer.stats.snapshot().script_verified, 1);
    let (run, out) = script_run(&root, "c");
    let want = format!(
        "cargo:rerun-if-changed=build.rs\ncargo:rustc-link-search=native={}/lib\n",
        out.display()
    );
    assert_eq!(
        lookup(c.state(), &run, &|| {}),
        Looked::Hit {
            stdout: want.into_bytes(),
            remote: true
        }
    );
    assert_eq!(
        std::fs::read_to_string(out.join("gen.rs")).unwrap(),
        format!("pub const OUT: &str = \"{}\";\n", out.display())
    );
    assert_eq!(
        std::fs::read(out.join("lib/libx.a")).unwrap(),
        [0u8, 1, 2, 3]
    );
    let (run, out) = script_run(&root, "d");
    let want = format!(
        "cargo:rerun-if-changed=build.rs\ncargo:rustc-link-search=native={}/lib\n",
        out.display()
    );
    assert_eq!(
        lookup(c.state(), &run, &|| {}),
        Looked::Hit {
            stdout: want.into_bytes(),
            remote: false
        }
    );
    assert!(out.join("gen.rs").is_file());
    let s = c.state().stats.snapshot();
    assert_eq!((s.script_remote_hits, s.script_hits), (1, 1));
}
