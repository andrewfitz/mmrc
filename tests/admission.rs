//! Admission and flight retirement against an in-process daemon: a follower's join
//! boosts its queued leader, and a flight is retired before its leader hears `IngestAck`,
//! so no request can follow a finished flight.

use crate::common;

use common::inproc::*;
use mmrc::daemon::hooks::HookPoint;
use mmrc::protocol::{ClientMsg, Request, ServerMsg};
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

impl Client {
    /// Skip heartbeats up to `Queued`.
    fn await_queued(&mut self) {
        loop {
            match self.recv() {
                ServerMsg::Heartbeat => continue,
                ServerMsg::Queued => return,
                m => panic!("expected Queued, got {m:?}"),
            }
        }
    }
}

/// A lib unit of crate `name` in target dir `t`.
fn crate_unit(h: &Harness, t: &Path, name: &str) -> Request {
    request(&h.ws, lib_args(t, name), env_for(t))
}

/// Wait until `cond` holds (the daemon acts on its own threads).
fn until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !cond() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn follower_join_boosts_queued_leader() {
    let h = Harness::start(cfg(1), |_| {});
    let (t0, t1, t2, tf) = (
        h.target("t0"),
        h.target("t1"),
        h.target("t2"),
        h.target("tf"),
    );
    let r0 = crate_unit(&h, &t0, "x0");
    let mut x0 = h.connect(r0.clone());
    assert_eq!(x0.recv_decision(), x0.run_local(true));
    let mut l1 = h.connect(crate_unit(&h, &t1, "x1"));
    l1.await_queued();
    let mut l2 = h.connect(crate_unit(&h, &t2, "x2"));
    l2.await_queued();
    // Another target dir's identical unit follows L2's flight.
    let mut f2 = h.connect(crate_unit(&h, &tf, "x2"));
    assert_eq!(f2.recv_decision(), ServerMsg::Follow);
    compile(&r0).finish(&mut x0, 0);
    assert_eq!(
        l2.recv_decision(),
        l2.run_local(true),
        "the boosted leader first"
    );
    assert_eq!(h.state.admission.waiting(), 1, "L1 still queued");
    // L2's wrapper goes away: its slot goes to L1 (released before its flight is abandoned);
    // its follower is re-elected leader, after L1.
    drop(l2);
    assert_eq!(l1.recv_decision(), l1.run_local(true));
    drop(l1);
    assert_eq!(f2.relay().end, Some(f2.run_local(true)));
    assert_eq!(h.stat("reelections"), 1);
}

/// By the time the leader's wrapper hears `IngestAck`, its flight is gone from the table.
#[test]
fn ingest_ack_implies_flight_retired() {
    let h = Harness::default();
    let t = h.target("tA");
    for i in 0..50 {
        let mut c = h.connect(unit(&h, &t));
        assert_eq!(c.recv_decision(), c.run_local(true), "iteration {i}");
        // A killed rustc: nothing to ingest, the flight is abandoned. This path is chosen so
        // every iteration leads anew (a stored Success would be a hit the next time).
        c.send(&ClientMsg::Exit {
            code: 137,
            max_rss: 0,
        });
        assert_eq!(c.recv_decision(), ServerMsg::IngestAck);
        assert_eq!(h.state.flights.list(), vec![], "iteration {i}");
    }
}

/// F1 (deterministic): while the leader's handler is held in `AfterRetire`, an identical request
/// finds the stored entry instead of following the finished flight. It would pass under the
/// old order too (the entry is stored before `AfterRetire`, and a request checks the store
/// before the flight table); `..._after_abandon_leads_not_follows` covers the ordering.
#[test]
fn request_during_retire_hook_hits_not_follows() {
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, gate) = mpsc::channel::<()>();
    let (entered_tx, gate) = (Mutex::new(entered_tx), Mutex::new(gate));
    let h = Harness::start(cfg(4), |o| {
        o.hooks.on(
            HookPoint::AfterRetire,
            Arc::new(move || {
                entered_tx.lock().unwrap().send(()).unwrap();
                let _ = gate.lock().unwrap().recv();
            }),
        );
    });
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let compiled = compile(&ra);
    if !compiled.stdout.is_empty() {
        c1.send(&ClientMsg::Stdout(compiled.stdout.clone()));
    }
    compiled.send_lines(&mut c1, 0..compiled.stderr_lines.len());
    c1.send(&ClientMsg::Exit {
        code: compiled.code,
        max_rss: 0,
    });
    entered.recv().unwrap();
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    assert_eq!(c2.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!((h.stat("hits"), h.stat("follows")), (1, 0));
    release.send(()).unwrap();
    assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
    until("the leader's handler is done", || {
        h.state.flights.list().is_empty()
    });
}

/// F1, where it shows: an abandoned flight stores nothing, so a request during its leader's
/// `AfterRetire` misses the store. The flight is already retired: it leads a new one instead of
/// following the finished flight (with the lease still held there, it would `Follow`).
#[test]
fn request_during_retire_hook_after_abandon_leads_not_follows() {
    let (entered_tx, entered) = mpsc::channel::<()>();
    let (release, gate) = mpsc::channel::<()>();
    let (entered_tx, gate) = (Mutex::new(entered_tx), Mutex::new(gate));
    let h = Harness::start(cfg(4), |o| {
        o.hooks.on(
            HookPoint::AfterRetire,
            Arc::new(move || {
                entered_tx.lock().unwrap().send(()).unwrap();
                let _ = gate.lock().unwrap().recv();
            }),
        );
    });
    let ta = h.target("tA");
    let mut c1 = h.connect(unit(&h, &ta));
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    // A killed rustc: the flight is abandoned.
    c1.send(&ClientMsg::Exit {
        code: 137,
        max_rss: 0,
    });
    entered.recv().unwrap();
    let mut c2 = h.connect(unit(&h, &ta));
    assert_eq!(c2.recv_decision(), c2.run_local(true));
    assert_eq!(h.stat("follows"), 0);
    drop(c2);
    release.send(()).unwrap();
    assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
}

/// A process standing for a leader's rustc: this test process's child (so the daemon believes
/// its `Started`), idle until killed.
struct FakeRustc(std::process::Child);

impl FakeRustc {
    fn start() -> FakeRustc {
        FakeRustc(common::harness::sleeper(120).spawn().unwrap())
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for FakeRustc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A leader whose rustc is stopped for `stopped_for` is demoted; its follower is
/// re-elected (told `RunLocal { cache: true }`), and its result is shared. The stopped leader
/// is left alone and finishes later: its result is stored, its old flight stays demoted.
/// Unix only: it stops a process with SIGSTOP; Windows has no stopped process state.
#[cfg(unix)]
#[test]
fn stopped_leader_demoted_and_follower_reelected() {
    let h = Harness::start(cfg(4), |o| {
        o.liveness_every = std::time::Duration::from_millis(20);
        o.stopped_for = std::time::Duration::from_millis(200);
    });
    let (ta, tb, tc) = (h.target("tA"), h.target("tB"), h.target("tC"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let rustc = FakeRustc::start();
    c1.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    let rb = unit(&h, &tb);
    let mut c2 = h.connect(rb.clone());
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    // Watched as its slot's rustc and as the flight's leader, and its wrapper with it.
    until("the leader watched", || h.state.liveness.watched() == 3);
    assert_eq!(
        unsafe { libc::kill(rustc.pid() as libc::pid_t, libc::SIGSTOP) },
        0
    );
    let r = c2.relay();
    assert_eq!(r.end, Some(c2.run_local(true)), "re-elected");
    // Compiling it itself now: `status` no longer shows it following the old leader.
    let builds = h.status().builds;
    assert!(builds.iter().all(|b| b.following.is_empty()), "{builds:?}");
    until("the demotion counted", || {
        h.stat("leader_demotions") == 1 && h.stats().leader_demotion_causes["stopped"] == 1
    });
    assert_eq!(h.stat("reelections"), 1);
    compile(&rb).finish(&mut c2, 0);
    let mut c3 = h.connect(unit(&h, &tc));
    assert_eq!(c3.recv_decision(), ServerMsg::Hit);
    // The stopped leader finishes after all: stored as usual, nothing published.
    compile(&ra).finish(&mut c1, 0);
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(h.state.liveness.watched(), 0, "its watch ended at its Exit");
    assert!(h.state.flights.list().is_empty());
}

/// A leader's `Started` is answered whether the daemon follows
/// that pid: its own child, yes; a process that is not, no (its wrapper then keeps rustc in
/// its own group).
#[test]
fn started_of_a_leader_is_answered() {
    let h = Harness::default();
    let mut c1 = h.connect(unit(&h, &h.target("tA")));
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let rustc = FakeRustc::start();
    c1.s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    c1.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    assert_eq!(c1.recv(), ServerMsg::Watching(true));
    // pid 1 is no child of this client: not believed.
    c1.send(&ClientMsg::Started {
        pid: 1,
        threaded: false,
    });
    assert_eq!(c1.recv(), ServerMsg::Watching(false));
    drop(rustc);
}

/// A re-elected leader that waits for a slot while its demoted leader goes on
/// and stores the unit takes that stored result once admitted, not a compile of its own.
#[test]
fn reelected_leader_takes_what_the_demoted_one_stored() {
    let h = Harness::start(cfg(1), |o| {
        o.liveness_every = std::time::Duration::from_millis(20);
        o.leader_stall = std::time::Duration::from_millis(300);
    });
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    // Its "rustc" (idle) makes no CPU progress: demoted, its slot (the only one) still held.
    let rustc = FakeRustc::start();
    c1.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    let mut c2 = h.connect(unit(&h, &tb));
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    // Re-elected, it queues: the demoted leader's slot is the only one.
    until("re-elected and queued", || {
        h.stat("reelections") == 1 && h.state.admission.waiting() == 1
    });
    // The demoted leader finishes after all: stored; its slot admits the new leader.
    compile(&ra).finish(&mut c1, 0);
    assert_eq!(c2.recv_decision(), ServerMsg::Hit);
    let r = c2.relay();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }), "{r:?}");
    assert!(rlib(&tb).is_file());
    assert_eq!(h.stat("follower_reruns"), 0);
    drop(rustc);
}

/// A leader whose rustc uses no CPU for `leader_stall` is demoted (`NoCpu`); a
/// committed follower given its rmeta stays with the re-elected leader's flight when that
/// rmeta is the same, and gets the artifact line once.
#[test]
fn no_cpu_leader_demoted_committed_follower_keeps_equal_rmeta() {
    let h = Harness::start(cfg(4), |o| {
        o.liveness_every = std::time::Duration::from_millis(20);
        o.leader_stall = std::time::Duration::from_millis(300);
    });
    let (ta, tb, tc) = (h.target("tA"), h.target("tB"), h.target("tC"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let rb = unit(&h, &tb);
    let mut c2 = h.connect(rb.clone());
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let rc = unit(&h, &tc);
    let mut c3 = h.connect(rc.clone());
    assert_eq!(c3.recv_decision(), ServerMsg::Follow);
    // The leader's rmeta reaches both followers; then its "rustc" (idle) stands still.
    let compiled = compile(&ra);
    let cut = compiled.after_rmeta();
    compiled.send_lines(&mut c1, 0..cut);
    let rustc = FakeRustc::start();
    c1.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    // One follower is re-elected (whichever joins again first); the other follows it.
    let (tx, rx) = mpsc::channel();
    for (c, req, t) in [(c2, rb, tb), (c3, rc, tc)] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut c = c;
            let r = c.relay();
            tx.send((c, r, req, t)).unwrap();
        });
    }
    let (mut lead, r, req, _) = rx.recv().unwrap();
    assert_eq!(r.end, Some(lead.run_local(true)), "{r:?}");
    // Counted once the followers were told.
    until("the demotion counted", || {
        h.stat("leader_demotions") == 1 && h.stats().leader_demotion_causes["no_cpu"] == 1
    });
    compile(&req).finish(&mut lead, 0);
    let (_, r, _, t) = rx.recv().unwrap();
    assert_eq!(r.end, Some(ServerMsg::Done { code: 0 }), "{r:?}");
    assert_eq!(count(&r.stderr, "\"emit\":\"metadata\""), 1, "{r:?}");
    assert!(rlib(&t).is_file());
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(h.stat("reelections"), 1);
    drop(rustc);
    compiled.finish(&mut c1, cut);
}

/// The re-election cap covers only no-CPU demotions. Two
/// leaders of a unit disconnect in turn (two re-elections); its third leader is stopped: it
/// is demoted all the same, and its follower is re-elected. Unix only: it stops a process
/// with SIGSTOP; Windows has no stopped process state.
#[cfg(unix)]
#[test]
fn stopped_leader_demoted_after_two_abandoned_reelections() {
    let h = Harness::start(cfg(4), |o| {
        o.liveness_every = std::time::Duration::from_millis(20);
        o.stopped_for = std::time::Duration::from_millis(200);
    });
    let (ta, tb, tc, td) = (
        h.target("tA"),
        h.target("tB"),
        h.target("tC"),
        h.target("tD"),
    );
    let mut lead = h.connect(unit(&h, &ta));
    assert_eq!(lead.recv_decision(), lead.run_local(true));
    for t in [&tb, &tc] {
        let mut next = h.connect(unit(&h, t));
        assert_eq!(next.recv_decision(), ServerMsg::Follow);
        drop(lead);
        let r = next.relay();
        assert_eq!(r.end, Some(next.run_local(true)), "re-elected");
        lead = next;
    }
    assert_eq!(h.stat("reelections"), 2);
    let rd = unit(&h, &td);
    let mut last = h.connect(rd.clone());
    assert_eq!(last.recv_decision(), ServerMsg::Follow);
    let rustc = FakeRustc::start();
    lead.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    // Watched as its slot's rustc and as the flight's leader, and its wrapper with it.
    until("the leader watched", || h.state.liveness.watched() == 3);
    assert_eq!(
        unsafe { libc::kill(rustc.pid() as libc::pid_t, libc::SIGSTOP) },
        0
    );
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let r = last.relay();
        tx.send((last, r)).unwrap();
    });
    let (mut last, r) = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the stopped third leader was never demoted");
    assert_eq!(r.end, Some(last.run_local(true)), "re-elected");
    until("the demotion counted", || {
        h.stat("leader_demotions") == 1 && h.stats().leader_demotion_causes["stopped"] == 1
    });
    assert_eq!(h.stat("reelections"), 3);
    compile(&rd).finish(&mut last, 0);
    assert!(rlib(&td).is_file());
    drop(rustc);
}

/// `queue_timeout` bounds a request's
/// whole wait from when it first waited, across following and re-election. A follower of a
/// queued leader that times out is re-elected into the same queue, and gives up by its own
/// deadline, not a fresh one. Requests past their deadline leave one per memory sample: a
/// short sample here, so the two leave together.
#[test]
fn reelected_follower_gives_up_by_its_own_deadline() {
    let timeout = std::time::Duration::from_millis(1500);
    let h = Harness::start(cfg(1), |o| {
        o.queue_timeout = timeout;
        o.mem_resample = std::time::Duration::from_millis(50);
    });
    let _held = h.state.admission.acquire(mmrc::daemon::slots::Kind::Local);
    let (ta, tb) = (h.target("tA"), h.target("tB"));
    let mut leader = h.connect(unit(&h, &ta));
    leader.await_queued();
    let started = Instant::now();
    let mut f = h.connect(unit(&h, &tb));
    assert_eq!(f.recv_decision(), ServerMsg::Follow);
    let queue_timeout = ServerMsg::GiveUp(mmrc::protocol::GiveUpReason::QueueTimeout);
    assert_eq!(leader.recv_decision(), queue_timeout);
    let end = loop {
        match f.recv() {
            ServerMsg::Heartbeat | ServerMsg::Queued => continue,
            m => break m,
        }
    };
    let waited = started.elapsed();
    assert_eq!(end, queue_timeout);
    assert_eq!(h.stat("reelections"), 1, "it was re-elected");
    assert!(
        waited < timeout + std::time::Duration::from_millis(700),
        "waited {waited:?}: a fresh deadline at its re-election"
    );
    until("it left the queue", || h.state.admission.waiting() == 0);
}

/// Only time spent queued counts against `queue_timeout`.
/// Two followers follow a leader that compiles (holding the one slot) for longer than the
/// timeout; it is then demoted (no CPU). The re-elected follower queues as usual (the demoted
/// leader still holds the slot) instead of going to the cap; when the slot frees it takes the
/// result the demoted leader stored, and the other follower gets it too: no
/// cap and no uncached compile of the unit.
#[test]
fn reelected_after_following_a_long_compile_queues_normally() {
    let timeout = std::time::Duration::from_millis(2000);
    let h = Harness::start(cfg(1), |o| {
        o.queue_timeout = timeout;
        o.liveness_every = std::time::Duration::from_millis(20);
        o.leader_stall = std::time::Duration::from_millis(2600);
    });
    let (ta, tb, tc) = (h.target("tA"), h.target("tB"), h.target("tC"));
    let ra = unit(&h, &ta);
    let mut c1 = h.connect(ra.clone());
    assert_eq!(c1.recv_decision(), c1.run_local(true));
    let rustc = FakeRustc::start();
    c1.send(&ClientMsg::Started {
        pid: rustc.pid(),
        threaded: false,
    });
    let (rb, rc) = (unit(&h, &tb), unit(&h, &tc));
    let mut c2 = h.connect(rb.clone());
    assert_eq!(c2.recv_decision(), ServerMsg::Follow);
    let mut c3 = h.connect(rc.clone());
    assert_eq!(c3.recv_decision(), ServerMsg::Follow);
    let before_uncached = h.stat("local_uncached");
    // The leader makes no CPU progress (an idle "rustc") for `leader_stall`, longer than the
    // queue timeout, and is demoted; one follower is re-elected, the other follows it.
    let (tx, rx) = mpsc::channel();
    for (c, req, t) in [(c2, rb, tb), (c3, rc, tc)] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut c = c;
            let mut seen = Vec::new();
            let end = loop {
                match c.recv() {
                    ServerMsg::Heartbeat | ServerMsg::Queued => continue,
                    ServerMsg::Stderr(b) => seen.extend(b),
                    ServerMsg::Stdout(_) => {}
                    m => break m,
                }
            };
            tx.send((c, end, seen, req, t)).unwrap();
        });
    }
    until("the leader demoted and a follower re-elected", || {
        h.stat("reelections") >= 1
    });
    assert_eq!(h.stats().leader_demotion_causes["no_cpu"], 1);
    // Queued (the demoted leader holds the slot), not sent to the cap: no answer yet (well
    // within its own queue budget).
    let early = rx.recv_timeout(std::time::Duration::from_millis(500));
    if let Ok((_, end, ..)) = &early {
        panic!("the re-elected follower was answered while the slot was held: {end:?}");
    }
    assert_eq!(
        h.state.admission.waiting(),
        1,
        "the re-elected follower queued"
    );
    // The demoted leader ends; its slot frees for the re-elected one.
    drop(rustc);
    compile(&ra).finish(&mut c1, 0);
    // The two answers come in either order.
    let mut ends: Vec<_> = (0..2)
        .map(|_| {
            rx.recv_timeout(std::time::Duration::from_secs(30))
                .expect("a follower got no answer")
        })
        .collect();
    ends.sort_by_key(|(_, end, ..)| *end != ServerMsg::Hit);
    let (_, end, seen, _, t) = ends.pop().unwrap();
    let (mut lead, lead_end, ..) = ends.pop().unwrap();
    // Queued, then admitted: it takes what the demoted leader stored meanwhile, not a
    // compile of its own.
    assert_eq!(lead_end, ServerMsg::Hit, "queued, then admitted");
    assert_eq!(lead.relay().end, Some(ServerMsg::Done { code: 0 }));
    assert_eq!(
        end,
        ServerMsg::Done { code: 0 },
        "the re-elected leader's result"
    );
    assert_eq!(count(&seen, "\"emit\":\"metadata\""), 1);
    assert!(rlib(&t).is_file());
    assert_eq!(h.stat("reelections"), 1);
    assert_eq!(h.stat("follower_reruns"), 0);
    assert_eq!(
        h.stat("local_uncached"),
        before_uncached,
        "nothing uncached"
    );
}

/// A rustc that crashed (an `Exit` with a negative code: a Windows NTSTATUS such as an access
/// violation) may have held codegen tokens, as one killed by a signal: the jobserver starts a
/// new epoch at once.
#[test]
fn crashed_rustc_rotates_the_jobserver() {
    for code in [128 + 9, 0xC000_0005_u32 as i32] {
        let h = Harness::default();
        let mut c1 = h.connect(unit(&h, &h.target("tA")));
        assert_eq!(c1.recv_decision(), c1.run_local(true));
        let rustc = FakeRustc::start();
        c1.s.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        c1.send(&ClientMsg::Started {
            pid: rustc.pid(),
            threaded: false,
        });
        assert_eq!(c1.recv(), ServerMsg::Watching(true));
        drop(rustc);
        c1.send(&ClientMsg::Exit { code, max_rss: 0 });
        assert_eq!(c1.recv_decision(), ServerMsg::IngestAck);
        assert_eq!(h.stats().rotations_on_death, 1, "exit code {code}");
    }
}
