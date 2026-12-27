//! Machines nearby, end to end: in-process daemons sharing a directory that stands in for
//! Bonjour, on a network whose gateway each is told. Members find each other by their farm
//! tags; strangers raise the network question; a fresh machine joins a farm on a network an
//! admin marked private, and nowhere else.

use crate::common;

use common::loopback::PeerWorld;
use mmrc::daemon::state::State;
use mmrc::farm::members::{How, Role};
use mmrc::farm::serve::control;
use mmrc::farm::{FarmControl, FarmControlReply};
use mmrc::net::netid::{self, Gateway, Network};
use mmrc::net::netif::IfAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(60);
const HOME_GATEWAY: &str = "1a:2b:3c:4d:5e:6f";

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

/// The network every machine of a test is on: loopback's addresses, through `en0`, behind a
/// gateway with hardware address `gateway`.
fn network(gateway: &str) -> Vec<Network> {
    netid::of(
        &[IfAddr {
            name: "en0".into(),
            addr: "127.0.0.1".parse().unwrap(),
            prefix: 8,
            loopback: false,
            direct: false,
            index: 0,
            vpn: None,
        }],
        &[Gateway {
            iface: "en0".into(),
            mac: gateway.into(),
        }],
    )
}

/// A machine alone in a farm of its own, announcing itself in `bonjour`, its daemon in this
/// process; `stationary` says whether it has no battery.
fn machine(
    w: &PeerWorld,
    name: &str,
    bonjour: &Path,
    gateway: &str,
    stationary: bool,
) -> (PathBuf, Arc<State>) {
    let p = w.loner(name, "");
    let nets = network(gateway);
    let st = w.start_in_process(&p, mmrc::config::Config::default(), |o| {
        o.hooks
            .set_bonjour(bonjour)
            .set_networks(nets)
            .set_stationary(stationary);
    });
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

fn offers(st: &State) -> Vec<mmrc::farm::nearby::Offer> {
    match control(st, FarmControl::Offers) {
        FarmControlReply::Offers(o) => o,
        other => panic!("{other:?}"),
    }
}

fn notes(st: &State) -> Vec<String> {
    (mmrc::farm::nearby::notes(st).iter())
        .map(ToString::to_string)
        .collect()
}

/// `st` sees `n` machines of other farms nearby.
fn sees_strangers(st: &State, n: usize) {
    let want = format!(
        "{n} mmrc machine{} of another farm nearby",
        if n == 1 { "" } else { "s" }
    );
    wait_for(&want, || {
        notes(st).iter().any(|l| l.starts_with(&want)).then_some(())
    });
}

/// Join `b` to `a`'s farm with a code.
fn code_join(a: &State, pa: &Path, b: &State) {
    let t = done(control(a, FarmControl::Invite));
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    let at = vec![PeerWorld::address(&pa.join("state")).to_string()];
    done(control(b, FarmControl::Join { code, at }));
}

fn mark_private(st: &State) -> String {
    done(control(
        st,
        FarmControl::Network {
            private: true,
            id: None,
        },
    ))
}

#[test]
fn members_find_each_other_by_their_tags() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (pa, a) = machine(&w, "alpha", &bonjour, HOME_GATEWAY, true);
    let (pb, b) = machine(&w, "beta", &bonjour, HOME_GATEWAY, true);
    code_join(&a, &pa, &b);
    let b_key = b.membership.key();
    let b_at = PeerWorld::address(&pb.join("state"));
    // Both carry the farm's secret; alpha forgets where beta is.
    wait_for("beta holds the farm's secret", || {
        (b.membership.secret() == a.membership.secret() && b.membership.secret().is_some())
            .then_some(())
    });
    a.membership.set_local(|l| {
        l.addresses.clear();
    });
    assert!(a.membership.addresses_of(&b_key).is_empty());
    // Beta's announcement carries the farm's tag: alpha asks it who it is.
    wait_for("alpha finds beta's listening address", || {
        a.membership
            .addresses_of(&b_key)
            .contains(&b_at)
            .then_some(())
    });
    // Members are no strangers: no question, no hint, once alpha has seen beta's tagged
    // announcement (beta's hello as a peer can give alpha its address first, while alpha
    // still holds beta's announcement from before the join).
    wait_for("no question or hint about a member", || {
        notes(&a).is_empty().then_some(())
    });
}

#[test]
fn strangers_raise_the_network_question_once() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (_pa, a) = machine(&w, "alpha", &bonjour, HOME_GATEWAY, true);
    let (_pb, b) = machine(&w, "beta", &bonjour, HOME_GATEWAY, true);
    sees_strangers(&a, 1);
    let q = notes(&a)
        .into_iter()
        .find(|l| l.starts_with("network "))
        .expect("the question");
    assert_eq!(
        q,
        "network en0 (gateway 1a:2b:…): 1 mmrc machine here. Is it private? Use mmrc farm network private|not-private"
    );
    // Two farms on one network never merge, and neither learns the other's key.
    assert_ne!(a.membership.farm_id(), b.membership.farm_id());
    assert!(a.membership.local().addresses.is_empty());
    assert!(b.membership.local().addresses.is_empty());
    // Answered: the question goes.
    let t = done(control(
        &a,
        FarmControl::Network {
            private: false,
            id: None,
        },
    ));
    assert!(t.contains("not private"), "{t}");
    assert!(
        notes(&a).iter().all(|l| !l.starts_with("network ")),
        "{:?}",
        notes(&a)
    );
    let rows = match control(&a, FarmControl::Networks) {
        FarmControlReply::Networks(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, "not private");
    assert_eq!(rows[0].here.as_deref(), Some("en0 (gateway 1a:2b:…)"));
    assert!(!rows[0].private_now);
}

#[test]
fn a_fresh_machine_joins_a_private_network_farm_without_a_code() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (_pa, a) = machine(&w, "alpha", &bonjour, HOME_GATEWAY, true);
    let (_pb, b) = machine(&w, "beta", &bonjour, HOME_GATEWAY, false);
    sees_strangers(&b, 1);
    let t = mark_private(&a);
    assert!(t.contains("is private"), "{t}");
    let id = network(HOME_GATEWAY)[0].id.clone();
    let o = wait_for("alpha offers to take beta", || offers(&b).pop());
    assert_eq!(o.names, ["alpha"]);
    assert_eq!(o.admin_key, a.membership.key());
    assert_eq!(o.network, id);
    let t = done(control(&b, FarmControl::JoinNearby { farm: None }));
    assert!(t.contains("joined the farm through alpha"), "{t}");
    assert_eq!(a.membership.farm_id(), b.membership.farm_id());
    let m = &a.membership.view().members[&b.membership.key()];
    assert_eq!(m.role, Role::Worker);
    assert_eq!(m.how, Some(How::PrivateNetwork(id.clone())));
    wait_for("beta connected to alpha", || {
        b.peers
            .status()
            .iter()
            .any(|s| s.host == "alpha" && s.state == "connected")
            .then_some(())
    });
    // Shown until acknowledged.
    wait_for("beta's name reaches alpha", || {
        a.membership
            .name_of(&b.membership.key())
            .filter(|n| n == "beta")
    });
    let joined = format!("joined on network {id} (private network)");
    assert!(
        notes(&a)
            .iter()
            .any(|l| l.starts_with("beta (") && l.contains(&joined)),
        "{:?}",
        notes(&a)
    );
    // The command to run names it by its code: its name is its own choice.
    let code = mmrc::net::identity::fingerprint(&b.membership.key());
    let run = format!("mmrc farm remove {code} to remove");
    assert!(notes(&a).iter().any(|l| l.ends_with(&run)), "{run}");
    assert!(done(control(&a, FarmControl::Ack)).contains("acknowledged 1"));
    assert!(notes(&a).iter().all(|l| !l.contains(&joined)));
    // A worker marks nothing.
    let e = refused(control(
        &b,
        FarmControl::Network {
            private: false,
            id: Some(id.clone()),
        },
    ));
    assert!(e.contains("only an admin"), "{e}");
    // Removed, it is not let in again for being on the network, which the removal names.
    let t = done(control(
        &a,
        FarmControl::Remove {
            machine: "beta".into(),
        },
    ));
    let end = format!("mmrc farm network not-private --id {id}");
    assert!(t.contains(&end), "{t}");
    wait_for("beta learns it was removed", || {
        (b.membership.farm_id() != a.membership.farm_id()).then_some(())
    });
    let e = refused(control(&b, FarmControl::JoinNearby { farm: None }));
    assert!(!a.membership.view().is_member(&b.membership.key()), "{e}");
}

/// Machines nearby that never answer don't keep the ones that do from being found, nor the
/// answer from coming; a network the farm doesn't know can't be marked.
#[test]
fn silent_machines_nearby_do_not_hold_up_an_offer() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (_pa, a) = machine(&w, "zulu", &bonjour, HOME_GATEWAY, true);
    let (_pb, b) = machine(&w, "beta", &bonjour, HOME_GATEWAY, false);
    sees_strangers(&b, 1);
    let e = refused(control(
        &a,
        FarmControl::Network {
            private: true,
            id: Some("feedfeedfeed".into()),
        },
    ));
    assert!(e.contains("knows no network"), "{e}");
    mark_private(&a);
    // Listening, never answering, and listed before the one that does.
    let silent: Vec<_> = (0..20)
        .map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap())
        .collect();
    let real = (std::fs::read_dir(&bonjour).unwrap().flatten())
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .find(|t| t.contains(&PeerWorld::address(&w.root.path().join("zulu/state")).to_string()))
        .unwrap();
    let (_, props) = real.split_once('\n').unwrap();
    for (i, l) in silent.iter().enumerate() {
        let text = format!("{}\n{props}", l.local_addr().unwrap());
        std::fs::write(bonjour.join(format!("!silent-{i:02}")), text).unwrap();
    }
    sees_strangers(&b, 21);
    let began = Instant::now();
    let found = offers(&b);
    let took = began.elapsed();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(took < Duration::from_secs(30), "{took:?}");
    // Joining takes the offer found, and asks no one again.
    let began = Instant::now();
    done(control(&b, FarmControl::JoinNearby { farm: None }));
    assert!(began.elapsed() < took, "{:?}", began.elapsed());
}

#[test]
fn no_offer_where_the_network_is_not_private_for_the_admin() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    // A laptop admin alone on a network it marked private: at a café, a router with its home
    // router's address is all it would see.
    let (_pa, a) = machine(&w, "laptop", &bonjour, HOME_GATEWAY, false);
    let (_pb, b) = machine(&w, "stranger", &bonjour, HOME_GATEWAY, true);
    sees_strangers(&b, 1);
    // Unmarked.
    assert!(offers(&b).is_empty());
    let e = refused(control(&b, FarmControl::JoinNearby { farm: None }));
    assert!(e.starts_with("no farm on this network offers"), "{e}");
    // Marked, but nothing vouches for it here.
    mark_private(&a);
    std::thread::sleep(Duration::from_millis(300));
    assert!(offers(&b).is_empty());
    // Stationary, it counts: the offer appears.
    a.opts.hooks.set_stationary(true);
    wait_for("the stationary admin offers", || offers(&b).pop());
    // Behind a shared (VRRP) gateway, never.
    let vrrp = network("00:00:5e:00:01:07");
    a.opts.hooks.set_networks(vrrp.clone());
    b.opts.hooks.set_networks(vrrp.clone());
    assert!(offers(&b).is_empty());
    let e = refused(control(
        &a,
        FarmControl::Network {
            private: true,
            id: Some(vrrp[0].id.clone()),
        },
    ));
    assert!(e.contains("can never be private"), "{e}");
    assert!(
        notes(&a).iter().all(|l| !l.starts_with("network ")),
        "no question for a network that can never be private: {:?}",
        notes(&a)
    );
}

#[test]
fn a_laptop_counts_a_network_private_while_the_admin_that_marked_it_is_there() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (pa, a) = machine(&w, "laptop", &bonjour, HOME_GATEWAY, false);
    let (_pm, m) = machine(&w, "other-laptop", &bonjour, HOME_GATEWAY, false);
    code_join(&a, &pa, &m);
    let (_pb, b) = machine(&w, "newcomer", &bonjour, HOME_GATEWAY, true);
    sees_strangers(&b, 2);
    // The other laptop marks it; the first counts it private while that one is connected.
    mark_private(&m);
    wait_for("the mark reaches the laptop", || {
        a.membership
            .view()
            .networks
            .values()
            .any(|p| *p)
            .then_some(())
    });
    let o = wait_for("an offer through a vouched network", || offers(&b).pop());
    let mut names = o.names.clone();
    names.sort();
    assert_eq!(names, ["laptop", "other-laptop"]);
}

/// The loopback interface's name, which the direct-interface hook marks direct.
const LOOPBACK: &str = if cfg!(target_os = "macos") {
    "lo0"
} else {
    "lo"
};

/// Ask the daemon of machine dir `p` `c`.
fn ask(p: &Path, c: mmrc::protocol::Control) -> mmrc::protocol::ControlReply {
    mmrc::protocol::control(&p.join("state/daemon.sock"), c, PATIENCE).unwrap()
}

fn farm_ask(p: &Path, c: FarmControl) -> FarmControlReply {
    match ask(p, mmrc::protocol::Control::Farm(c)) {
        mmrc::protocol::ControlReply::Farm(r) => r,
        other => panic!("{other:?}"),
    }
}

fn status(p: &Path) -> mmrc::protocol::Status {
    match ask(p, mmrc::protocol::Control::Status) {
        mmrc::protocol::ControlReply::Status(s) => *s,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_cable_alone_finds_and_joins() {
    let w = PeerWorld::new();
    let bonjour = w.root.path().join("bonjour");
    let (pa, pb) = (w.loner("alpha", ""), w.loner("beta", ""));
    mmrc::farm::pin::Pin::open(&pa.join("state"))
        .set(Some("246810"))
        .unwrap();
    let env = [
        ("MMRC_TEST_DIRECT_IFS", LOOPBACK),
        ("MMRC_TEST_BONJOUR", bonjour.to_str().unwrap()),
    ];
    let _a = w.start_daemon(&pa, &env);
    let _b = w.start_daemon(&pb, &env);
    // Found over the cable.
    wait_for("beta sees alpha nearby", || {
        (status(&pb).farm_notes.iter())
            .any(|l| {
                l.to_string()
                    .starts_with("1 mmrc machine of another farm nearby")
            })
            .then_some(())
    });
    // Joined over it, by code, at the address discovery found.
    let t = done(farm_ask(&pa, FarmControl::Invite));
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    wait_for("alpha announces its open code", || {
        match farm_ask(
            &pb,
            FarmControl::Join {
                code: code.clone(),
                at: vec![],
            },
        ) {
            FarmControlReply::Done(t) => Some(t),
            FarmControlReply::Refused(why) if why.contains("no machine nearby") => None,
            other => panic!("{other:?}"),
        }
    });
    // Alpha's PIN is on: beta is asked it over the cable too, and uses alpha once it proves it.
    wait_for("beta is asked alpha's PIN", || {
        (status(&pb).peers.iter())
            .any(|s| s.host == "alpha" && s.state.starts_with("PIN needed"))
            .then_some(())
    });
    done(farm_ask(
        &pb,
        FarmControl::PinEnter {
            machine: "alpha".into(),
            pin: "246810".into(),
        },
    ));
    wait_for("beta uses alpha", || {
        (status(&pb).peers.iter())
            .any(|s| s.host == "alpha" && s.state == "connected")
            .then_some(())
    });
}

/// A daemon finds the network it is on by itself, from this machine's interfaces and the gateway
/// it is told, and an admin marks it private.
#[test]
fn a_daemon_marks_the_network_behind_its_gateway_private() {
    let on = mmrc::net::netif::addresses().into_iter().find(|a| {
        a.addr.is_ipv4()
            && a.reachable()
            && a.vpn_kind().is_none()
            && netid::never_private(&a.name, HOME_GATEWAY).is_none()
    });
    let Some(on) = on else {
        return mmrc::test_util::skip("on no network");
    };
    let w = PeerWorld::new();
    let p = w.loner("alpha", "");
    let gateway = format!("{}={HOME_GATEWAY}", on.name);
    let _d = w.start_daemon(&p, &[("MMRC_TEST_GATEWAYS", &gateway)]);
    let gateways = [Gateway {
        iface: on.name.clone(),
        mac: HOME_GATEWAY.into(),
    }];
    let id = netid::of(&[on], &gateways)[0].id.clone();
    let state = || match farm_ask(&p, FarmControl::Networks) {
        FarmControlReply::Networks(rows) => {
            let row = rows.into_iter().find(|r| r.id == id);
            row.expect("the network").state
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(state(), "undecided");
    let mark = FarmControl::Network {
        private: true,
        id: Some(id.clone()),
    };
    done(farm_ask(&p, mark));
    assert_eq!(state(), "private");
}
