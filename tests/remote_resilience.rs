//! A peer reached two ways, each through its own proxy: an in-process client daemon moves its
//! control session and its transfers off a way that goes dead at once, off one that goes slow
//! once its measures say so for a few checks, and stays on one with short periodic stalls.

use crate::common;

use common::loopback::{PEER_HOST, PeerWorld};
use mmrc::config::{Config, Paths};
use mmrc::daemon::server::{Daemon, Options};
use mmrc::daemon::state::State;
use mmrc::depinfo::DepInfo;
use mmrc::protocol::PathStatus;
use mmrc::remote::paths::PathKind;
use mmrc::remote::peers::PeerHandle;
use mmrc::store::{Entry, OutputRef, Store};
use mmrc::test_util::netem::Proxy;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Upper bound on anything whose timing the test does not assert.
const PATIENCE: Duration = Duration::from_secs(60);

/// The peer, the two proxies to it (`a` known to the client first), the client, and the
/// blobs it pulls.
struct TwoWays {
    a: Proxy,
    b: Proxy,
    client: Daemon,
    /// Pulls so far: each goes into a store of its own.
    pulls: AtomicU32,
    /// The blobs in the peer's store.
    blobs: Vec<([u8; 32], u64)>,
    /// Dropped last: it waits until nothing holds the client.
    w: PeerWorld,
}

impl TwoWays {
    /// [`TwoWays::with`] a `blob_size` blob of random bytes, both ways wired, `b` 5 ms
    /// longer a round trip (30 ms on Windows, whose timers are 16 ms apart).
    fn new(blob_size: usize) -> TwoWays {
        let mut data = vec![0u8; blob_size];
        getrandom::getrandom(&mut data).unwrap();
        let delay = Duration::from_micros(if cfg!(windows) { 15_000 } else { 2500 });
        TwoWays::with(
            vec![data],
            [PathKind::LocalWired; 2],
            |_, b| b.both(|p| p.delay = delay),
            |_, _| {},
        )
    }

    /// A peer serving 6 slots whose store holds `blobs`, reached through proxies `a` and `b`
    /// of `kinds` (set up by `ways` before the client starts, `b` known to it once its session is
    /// on `a`), each probed every second while
    /// the other carries the session; the client's options `tweak`ed.
    fn with(
        blobs: Vec<Vec<u8>>,
        kinds: [PathKind; 2],
        ways: impl FnOnce(&Proxy, &Proxy),
        tweak: impl FnOnce(&mut Options, [SocketAddr; 2]),
    ) -> TwoWays {
        let w = PeerWorld::new();
        let p = w.peer(PEER_HOST, "");
        w.pair(&p);
        let cfg = Config {
            cores: Some(8),
            serve_slots: Some(6),
            min_free_bytes: Some(0),
            ..Config::default()
        };
        let peer = w.start_in_process(&p, cfg, |_| {});
        let state = p.join("state");
        let at = PeerWorld::address(&state);
        let (a, b) = (Proxy::start(at), Proxy::start(at));
        ways(&a, &b);
        let key = PeerWorld::key_of(&state);
        PeerWorld::introduce(&w.client_dir(), &key, a.addr());
        let peer_store = peer.stores.store_at(&peer.opts.store_root).unwrap();
        let dir = w.root.path().join("blobs");
        let blobs = (blobs.iter())
            .map(|d| (put_entry(&peer_store, &dir, d), d.len() as u64))
            .collect();
        let (aa, ba) = (a.addr(), b.addr());
        let client = client(&w, |o| {
            o.hooks.set_path_kind(aa, kinds[0], false);
            o.hooks.set_path_kind(ba, kinds[1], false);
            o.path_probe_every = Duration::from_secs(1);
            // No listener: the peer never dials the client, so never names its own port.
            o.farm_port = None;
            tweak(o, [aa, ba]);
        });
        // The session is on `a` before `b` is known: on a busy machine `b` could win a dial.
        wait_for("the session on the first way", || {
            (client.state().peers.status().pop()?.paths.iter())
                .any(|p| p.active && p.at == aa.to_string())
                .then_some(())
        });
        PeerWorld::introduce_live(client.state(), &key, ba);
        TwoWays {
            w,
            a,
            b,
            client,
            pulls: AtomicU32::new(0),
            blobs,
        }
    }

    fn st(&self) -> &State {
        self.client.state()
    }

    /// The paths the client knows to the peer.
    fn paths(&self) -> Vec<PathStatus> {
        (self.st().peers.status().pop()).map_or_else(Vec::new, |s| s.paths)
    }

    /// The address the control session is on, once it is known.
    fn active(&self) -> Option<String> {
        self.paths().into_iter().find(|p| p.active).map(|p| p.at)
    }

    /// Wait until the control session is on `x`, and the other way has been timed, slower
    /// than `x` (a busy machine's first round trips may say otherwise).
    fn settle_on(&self, x: &Proxy, other: &Proxy) {
        let (x, other) = (x.addr().to_string(), other.addr().to_string());
        wait_for(&format!("the session on {x}"), || {
            (self.active()? == x).then_some(())
        });
        wait_for(&format!("{other} timed slower than {x}"), || {
            let paths = self.paths();
            let rtt = |at: &str| paths.iter().find(|p| p.at == at)?.rtt_p90_us;
            (rtt(&x)? < rtt(&other)?).then_some(())
        });
    }

    /// The total size of the blobs.
    fn size(&self) -> u64 {
        self.blobs.iter().map(|b| b.1).sum()
    }

    /// A new store for pulls.
    fn store(&self) -> Store {
        let n = self.pulls.fetch_add(1, Ordering::Relaxed);
        let dir = self.w.root.path().join(format!("client-store-{n}"));
        Store::open(&dir, u64::MAX).unwrap()
    }

    /// Pull the blobs into a new store.
    fn pull(&self) -> u64 {
        self.peer().pull(&self.blobs, &self.store()).unwrap()
    }

    /// The client's one connected peer, asked for the blobs' entries: it serves pulls of the
    /// blobs they name. One whose session ends as it is asked is asked again on its next.
    fn peer(&self) -> PeerHandle {
        wait_for("the blobs' entries", || {
            let h = connected(self.st());
            for (d, _) in &self.blobs {
                match h.get(d) {
                    Ok(e) => assert!(e.is_some()),
                    Err(_) => {
                        eprintln!("the session ended as it was asked: {:?}", self.paths());
                        return None;
                    }
                }
            }
            Some(h)
        })
    }
}

/// The client: an in-process daemon in the world's client dir with `tweak`ed options.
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

/// Put `data` into `store` as the output of an entry (so that eviction keeps it). Returns
/// its digest.
fn put_entry(store: &Store, dir: &Path, data: &[u8]) -> [u8; 32] {
    std::fs::create_dir_all(dir).unwrap();
    let src = dir.join(format!("blob-{}", data.len()));
    std::fs::write(&src, data).unwrap();
    let mut held = store.pending(&[]);
    let digest = held.put_blob(&src).unwrap();
    let entry = Entry {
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
    store.put(&digest, &entry).unwrap();
    drop(held);
    digest
}

/// Wait until `f` gives `Some` (within [`PATIENCE`]).
fn wait_for<T>(what: &str, f: impl Fn() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The client's one connected peer.
fn connected(st: &State) -> PeerHandle {
    wait_for("connected", || st.peers.connected().into_iter().next())
}

/// A build's units go ahead to the peers its own cargo sent jobs to, not to those of a cargo
/// that is gone, whose pid the OS may have given to it.
#[test]
fn nothing_goes_ahead_for_a_cargo_that_is_gone() {
    let w = PeerWorld::new();
    let p = w.peer(PEER_HOST, "");
    w.pair(&p);
    let cfg = Config {
        serve_slots: Some(2),
        min_free_bytes: Some(0),
        ..Config::default()
    };
    let peer = w.start_in_process(&p, cfg, |_| {});
    w.meet(&p);
    let there = peer.stores.store_at(&peer.opts.store_root).unwrap();
    let c = client(&w, |_| {});
    let st = c.state();
    let h = connected(st);
    let store = Arc::new(Store::open(&w.root.path().join("ahead"), u64::MAX).unwrap());
    let rlib = |n: usize| put_entry(&store, &w.root.path().join("built"), &vec![n as u8; n]);
    let mut cargo = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .unwrap();
    let pid = cargo.id();
    st.prefetch.working(pid, &h, true);
    let first = rlib(10_000);
    (st.prefetch).finished(pid, &store, &first, &Default::default());
    wait_for("the rlib there", || there.has_blob(&first).then_some(()));
    cargo.kill().unwrap();
    cargo.wait().unwrap();
    let second = rlib(20_000);
    (st.prefetch).finished(pid, &store, &second, &Default::default());
    std::thread::sleep(Duration::from_millis(500));
    assert!(!there.has_blob(&second));
}

/// A way that goes dead (a blackhole: nothing moves, nothing closes) while the other is up:
/// the control session is on the other within seconds, and transfers go over it.
#[test]
fn a_dead_way_moves_the_session_and_transfers_at_once() {
    let t = TwoWays::new(4 << 20);
    t.settle_on(&t.a, &t.b);
    let before = t.a.moved().1;
    assert_eq!(t.pull(), t.size());
    assert!(
        t.a.moved().1 - before >= t.size(),
        "the first pull goes the first way: {:#?}",
        t.paths()
    );
    t.a.both(|p| p.blackhole = true);
    let dead = Instant::now();
    let b = t.b.addr().to_string();
    wait_for("the session on the other way", || {
        (t.active()? == b).then_some(())
    });
    let took = dead.elapsed();
    assert!(took < Duration::from_secs(10), "moved after {took:?}");
    let before = t.b.moved().1;
    assert_eq!(t.pull(), t.size());
    assert!(
        t.b.moved().1 - before >= t.size(),
        "the pull goes the live way"
    );
    let a = t.a.addr().to_string();
    let dead_way = t.paths().into_iter().find(|p| p.at == a).unwrap();
    assert!(dead_way.degraded.is_some(), "{dead_way:?}");
}

/// A way whose rate drops from 1 Gb/s to 1 Mb/s keeps the session until a transfer measured
/// it slow; the next transfer takes the other way at once, and the session follows (its
/// round trips under the slow rate, or its scores at a few checks in a row, say so).
#[test]
fn a_slow_way_is_left_once_measured_slow_for_a_few_checks() {
    let t = TwoWays::new(5 << 18);
    for x in [&t.a, &t.b] {
        x.both(|p| p.rate = Some(1e9 / 8.0));
    }
    t.settle_on(&t.a, &t.b);
    let before = t.a.moved().1;
    assert_eq!(t.pull(), t.size());
    assert!(
        t.a.moved().1 - before >= t.size(),
        "the first pull goes the first way: {:#?}",
        t.paths()
    );
    t.a.both(|p| p.rate = Some(1e6 / 8.0));
    let started = Instant::now();
    assert_eq!(t.pull(), t.size());
    let slow = started.elapsed();
    assert!(
        slow > Duration::from_secs(8),
        "the pull went the slow way: {slow:?}"
    );
    let measured = Instant::now();
    assert_eq!(t.active(), Some(t.a.addr().to_string()), "no switch yet");
    let before = t.b.moved().1;
    assert_eq!(t.pull(), t.size());
    assert!(
        t.b.moved().1 - before >= t.size(),
        "the next pull goes the fast way: {:#?}",
        t.paths()
    );
    let b = t.b.addr().to_string();
    let deadline = Instant::now() + PATIENCE;
    while t.active() != Some(b.clone()) {
        assert!(Instant::now() < deadline, "never moved: {:#?}", t.paths());
        std::thread::sleep(Duration::from_millis(10));
    }
    let took = measured.elapsed();
    assert!(
        took < Duration::from_secs(30),
        "switched {took:?} after the measure"
    );
}

/// A way that stalls 300 ms at a time (a satellite handover does every 15 s; here every 4 s)
/// keeps the session through 8 stalls, the other way up and timed all along.
#[test]
fn periodic_short_stalls_never_move_the_session() {
    let t = TwoWays::new(1 << 20);
    t.settle_on(&t.a, &t.b);
    t.a.both(|p| p.periodic = Some((Duration::from_secs(4), Duration::from_millis(300))));
    let a = t.a.addr().to_string();
    let end = Instant::now() + Duration::from_secs(34);
    let mut pulls = 0;
    while Instant::now() < end {
        assert_eq!(t.active().as_deref(), Some(&*a), "{:?}", t.paths());
        if pulls < 12 {
            assert_eq!(t.pull(), t.size());
            pulls += 1;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let way = t.paths().into_iter().find(|p| p.at == a).unwrap();
    assert!(way.degraded.is_none(), "{way:?}");
}

/// Over ways of 100 ms a round trip, the daemon has job sessions open as it connects to the peer,
/// before any job, and as many as the peer's slots once a build starts; over metered ones, none.
#[test]
fn a_slow_peer_has_job_sessions_ready_before_the_first_job() {
    use mmrc::remote::transport::{AHEAD_SESSIONS, SLOW_DIAL};
    let slow = |metered: bool| {
        TwoWays::with(
            Vec::new(),
            [PathKind::Routed; 2],
            |a, b| {
                for x in [a, b] {
                    x.both(|p| p.delay = SLOW_DIAL);
                }
            },
            move |o, at| {
                for a in at {
                    o.hooks.set_path_kind(a, PathKind::Routed, metered);
                }
            },
        )
    };
    let t = slow(false);
    let h = connected(t.st());
    wait_for("sessions ready", || {
        (h.sessions_ready() == AHEAD_SESSIONS).then_some(())
    });
    t.st().peers.building();
    wait_for("a session per slot ready", || {
        (h.sessions_ready() == 6).then_some(())
    });
    drop(t);

    let t = slow(true);
    let h = connected(t.st());
    t.st().peers.building();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(h.sessions_ready(), 0);
}

/// A link class as the proxy plays it: its name, rate (bits per second, `None`: as fast as
/// it goes), round trip (ms), jitter each way (ms), stalls (probability per 64 KiB, and ms),
/// and the kind the client takes the path for.
type Class = (
    &'static str,
    Option<f64>,
    u64,
    u64,
    Option<(f64, u64)>,
    PathKind,
);

const CLASSES: &[Class] = &[
    ("cable", None, 0, 0, None, PathKind::Cable),
    ("1 Gb/s", Some(1e9), 1, 0, None, PathKind::LocalWired),
    ("300 Mb/s", Some(300e6), 3, 1, None, PathKind::LocalWiFi),
    (
        "relayed vpn",
        Some(30e6),
        120,
        10,
        Some((0.01, 200)),
        PathKind::VpnDerp,
    ),
    (
        "cellular",
        Some(20e6),
        60,
        15,
        Some((0.002, 300)),
        PathKind::Routed,
    ),
];

/// The files of directory `MMRC_MEASURE_DIR`, in name order, until `MMRC_MEASURE_MB`
/// (default 64) MB.
fn payload() -> Vec<Vec<u8>> {
    let dir = std::env::var_os("MMRC_MEASURE_DIR").expect("MMRC_MEASURE_DIR names a directory");
    let most: u64 = std::env::var("MMRC_MEASURE_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64)
        << 20;
    let mut names: Vec<_> = (std::fs::read_dir(dir).unwrap())
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    names.sort();
    let (mut v, mut total) = (Vec::new(), 0u64);
    for n in names {
        if total >= most {
            break;
        }
        let d = std::fs::read(n).unwrap();
        total += d.len() as u64;
        v.push(d);
    }
    v
}

/// What one pull moved: seconds, wire bytes from the peer, and the level asked for.
fn timed_pull(t: &TwoWays, store: &Store) -> (f64, u64, i8, Result<u64, String>) {
    let h = t.peer();
    let level = h.wire(None, 1).level;
    let before = t.a.moved().1;
    let started = Instant::now();
    let res = h.pull(&t.blobs, store).map_err(|e| e.to_string());
    let took = started.elapsed().as_secs_f64();
    (took, t.a.moved().1 - before, level, res)
}

/// `blobs`, each with its last byte flipped, put in a new store here and sent ahead to the
/// peer: seconds, wire bytes to the peer, and plaintext bytes sent.
fn timed_push(t: &TwoWays, blobs: &[Vec<u8>]) -> (f64, u64, u64) {
    let store = t.store();
    let dir = t.w.root.path().join("ahead");
    let ahead: Vec<([u8; 32], u64)> = (blobs.iter())
        .filter(|d| !d.is_empty())
        .map(|d| {
            let mut d = d.clone();
            *d.last_mut().unwrap() ^= 1;
            (put_entry(&store, &dir, &d), d.len() as u64)
        })
        .collect();
    let h = connected(t.st());
    let before = t.a.moved().0;
    let started = Instant::now();
    let sent = h.push(&ahead, &store, Duration::from_secs(30)).unwrap();
    (
        started.elapsed().as_secs_f64(),
        t.a.moved().0 - before,
        sent,
    )
}

/// Pulls of the payload through the proxy at each link class, raw and at the level picked
/// (after one pull measured the path), then a pull cut halfway and resumed, and a switch off
/// a dead path. Prints a table.
#[test]
#[ignore = "a measurement: run alone, in release, with MMRC_MEASURE_DIR set"]
fn measure_link_classes() {
    let blobs = payload();
    let only = std::env::var("MMRC_MEASURE_CLASS").ok();
    println!("class\twire level\tseconds\twire MB\tplain MB\tMB/s plain");
    for &(name, rate, rtt, jitter, stall, kind) in CLASSES {
        if only.as_deref().is_some_and(|o| o != name) {
            continue;
        }
        for raw in [true, false] {
            let plan = move |p: &mut mmrc::test_util::netem::Plan| {
                p.rate = rate.map(|r| r / 8.0);
                p.delay = Duration::from_millis(rtt / 2);
                p.jitter = Duration::from_millis(jitter);
                p.stall = stall.map(|(pr, ms)| (pr, Duration::from_millis(ms)));
            };
            let t = TwoWays::with(
                blobs.clone(),
                [kind, PathKind::Routed],
                |a, b| {
                    a.both(plan);
                    b.both(|p| p.blackhole = true);
                    b.refuse(true);
                },
                |o, _| {
                    if raw {
                        o.hooks.set_wire_level(0);
                    }
                },
            );
            wait_for("the session on the proxy", || {
                (t.active()? == t.a.addr().to_string()).then_some(())
            });
            // One pull measures the path; the next is the one timed.
            let _ = timed_pull(&t, &t.store());
            let (secs, wire, level, res) = timed_pull(&t, &t.store());
            let plain = res.unwrap();
            let enc = if raw {
                "raw".to_string()
            } else {
                format!("zstd {level}")
            };
            println!(
                "{name}\t{enc}\t{secs:.2}\t{:.1}\t{:.1}\t{:.1}",
                wire as f64 / 1e6,
                plain as f64 / 1e6,
                plain as f64 / 1e6 / secs
            );
            // The same payload (each blob a byte different) sent ahead to the peer.
            let (secs, wire, plain) = timed_push(&t, &blobs);
            println!(
                "{name}\tahead, {enc}\t{secs:.2}\t{:.1}\t{:.1}\t{:.1}",
                wire as f64 / 1e6,
                plain as f64 / 1e6,
                plain as f64 / 1e6 / secs.max(1e-9)
            );
        }
    }
    // `MMRC_MEASURE_CLASS=none`: only the cut and the switch.
    if only.as_deref().is_some_and(|o| o != "none") {
        return;
    }
    // A cut halfway through, at 300 Mb/s: the next pull moves the rest.
    let t = TwoWays::with(
        blobs.clone(),
        [PathKind::LocalWiFi, PathKind::Routed],
        |a, b| {
            a.both(|p| *p = mmrc::test_util::netem::Plan::link(300e6, Duration::from_millis(3)));
            b.both(|p| p.blackhole = true);
            b.refuse(true);
        },
        |o, _| {
            o.hooks.set_wire_level(0);
        },
    );
    wait_for("the session on the proxy", || {
        (t.active()? == t.a.addr().to_string()).then_some(())
    });
    let store = t.store();
    t.a.down(|p| p.cut_after = Some(t.size() / 2));
    let (s1, w1, _, r1) = timed_pull(&t, &store);
    // The next pull asks for what the store lacks: the blobs not received, the cut one from
    // its partial.
    let left: Vec<([u8; 32], u64)> = (t.blobs.iter())
        .filter(|(d, n)| !store.has_blob_sized(d, *n))
        .copied()
        .collect();
    let h = connected(t.st());
    let before = t.a.moved().1;
    let started = Instant::now();
    let r2 = h.pull(&left, &store).map_err(|e| e.to_string());
    let (s2, w2) = (started.elapsed().as_secs_f64(), t.a.moved().1 - before);
    println!(
        "cut at half, 300 Mb/s raw: first {s1:.2} s {:.1} MB ({}), then {s2:.2} s {:.1} MB ({}); \
         {:.2} x the payload in all",
        w1 as f64 / 1e6,
        r1.err().unwrap_or_else(|| "whole".into()),
        w2 as f64 / 1e6,
        r2.map_or_else(|e| e, |n| format!("{n} bytes")),
        (w1 + w2) as f64 / t.size() as f64
    );
    // A dead path with another up: the time to move, and a pull on the other after.
    let t = TwoWays::with(
        blobs,
        [PathKind::LocalWired, PathKind::LocalWired],
        |a, b| {
            a.both(|p| *p = mmrc::test_util::netem::Plan::link(1e9, Duration::from_millis(1)));
            b.both(|p| *p = mmrc::test_util::netem::Plan::link(1e9, Duration::from_millis(6)));
        },
        |_, _| {},
    );
    t.settle_on(&t.a, &t.b);
    t.a.both(|p| p.blackhole = true);
    let dead = Instant::now();
    let b = t.b.addr().to_string();
    wait_for("the session on the other way", || {
        (t.active()? == b).then_some(())
    });
    let moved = dead.elapsed().as_secs_f64();
    let started = Instant::now();
    let n = t.pull();
    println!(
        "path switch at 1 Gb/s: the session moved {moved:.2} s after the path died; a pull of \
         {:.1} MB then took {:.2} s on the other",
        n as f64 / 1e6,
        started.elapsed().as_secs_f64()
    );
}
