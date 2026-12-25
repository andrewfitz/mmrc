//! Joining a farm end to end: in-process daemons, each alone at first, joined over loopback by
//! a join code or a token; wrong codes, spent codes, rate limits, roles, removal and restore.

use crate::common;

use common::loopback::PeerWorld;
use mmrc::daemon::state::State;
use mmrc::farm::members::{Body, How, Role};
use mmrc::farm::serve::control;
use mmrc::farm::{FarmControl, FarmControlReply};
use std::path::PathBuf;
use std::sync::Arc;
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

/// A machine alone in a farm of its own, its daemon in this process.
fn machine(w: &PeerWorld, name: &str) -> (PathBuf, Arc<State>) {
    let p = w.loner(name, "");
    let st = w.start_in_process(&p, mmrc::config::Config::default(), |_| {});
    (p, st)
}

/// Where `p`'s daemon listens, as `--at` takes it.
fn at(p: &std::path::Path) -> Vec<String> {
    vec![PeerWorld::address(&p.join("state")).to_string()]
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

/// The code an invite shows.
fn invite(st: &State) -> String {
    let t = done(control(st, FarmControl::Invite));
    let code = t
        .split_whitespace()
        .nth(2)
        .unwrap_or_else(|| panic!("{t}"))
        .to_string();
    assert!(t.contains(&format!("mmrc farm join {code} --at ")), "{t}");
    code
}

fn join(st: &State, code: &str, at: Vec<String>) -> FarmControlReply {
    control(
        st,
        FarmControl::Join {
            code: code.into(),
            at,
        },
    )
}

#[test]
fn code_join_makes_an_admin_and_they_link_up() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    assert_ne!(a.membership.farm_id(), b.membership.farm_id());
    let code = invite(&a);
    let t = done(join(&b, &code, at(&pa)));
    assert!(t.contains("joined the farm through alpha"), "{t}");
    assert_eq!(a.membership.farm_id(), b.membership.farm_id());
    let view = a.membership.view();
    let m = &view.members[&b.membership.key()];
    assert_eq!(m.role, Role::Admin);
    assert_eq!(m.how, Some(How::Code));
    assert_eq!(m.admitted_by, Some(a.membership.key()));
    assert!(b.membership.view().is_admin(&b.membership.key()));
    // The newcomer's links reach the farm: each sees the other connected.
    wait_for("beta connected to alpha", || {
        b.peers
            .status()
            .iter()
            .any(|s| s.host == "alpha" && s.state == "connected")
            .then_some(())
    });
    wait_for("alpha connected to beta", || {
        a.peers
            .status()
            .iter()
            .any(|s| s.host == "beta" && s.state == "connected")
            .then_some(())
    });
    // One use.
    let e = refused(join(&b, &code, at(&pa)));
    assert!(e.contains("already in this farm"), "{e}");
}

#[test]
fn wrong_codes_spend_the_code() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let code = invite(&a);
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..5 {
        let e = refused(join(&b, wrong, at(&pa)));
        assert_eq!(e, "wrong code");
    }
    let e = refused(join(&b, &code, at(&pa)));
    assert!(e.contains("no join code is open"), "{e}");
    assert_ne!(a.membership.farm_id(), b.membership.farm_id());
    assert!(!a.membership.view().is_member(&b.membership.key()));
}

/// Two machines with codes open: a join that reaches the wrong one first is refused there and
/// goes on to the next, which admits it.
#[test]
fn a_refusing_machine_leaves_the_next_to_try() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (pc, c) = machine(&w, "gamma");
    let (_pb, b) = machine(&w, "beta");
    let code = invite(&a);
    let mut other = invite(&c);
    while other == code {
        other = invite(&c);
    }
    let mut both = at(&pc);
    both.extend(at(&pa));
    let t = done(join(&b, &code, both));
    assert!(t.contains("joined the farm through alpha"), "{t}");
    assert_eq!(a.membership.farm_id(), b.membership.farm_id());
    // Every machine refusing: the refusal is what is said.
    let (_pd, d) = machine(&w, "delta");
    let e = refused(join(&d, &code, at(&pc)));
    assert_eq!(e, "wrong code");
}

#[test]
fn a_bad_code_or_address_is_refused_here() {
    let w = PeerWorld::new();
    let (_pb, b) = machine(&w, "beta");
    let e = refused(join(&b, "12ab56", vec!["127.0.0.1:9".into()]));
    assert!(e.contains("not a join code"), "{e}");
    let e = refused(join(&b, "123456", vec![]));
    assert!(e.contains("--at"), "{e}");
    let e = refused(join(&b, "123456", vec!["127.0.0.1:9".into()]));
    assert!(e.contains("no machine to join answered"), "{e}");
}

#[test]
fn join_attempts_are_rate_limited_per_address() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let mut last = String::new();
    for _ in 0..11 {
        // A code is spent after five wrong tries; the address's count goes on over the next.
        let _ = invite(&a);
        last = refused(join(&b, "999999", at(&pa)));
    }
    assert!(last.contains("too many join attempts"), "{last}");
}

#[test]
fn token_join_makes_a_worker_that_cannot_manage() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let text = done(control(
        &a,
        FarmControl::TokenCreate {
            ephemeral: true,
            expires_secs: Some(3600),
        },
    ));
    let token = text.lines().next().unwrap().to_string();
    assert!(token.starts_with("mmrc-token-"), "{text}");
    let t = done(control(
        &b,
        FarmControl::JoinToken {
            token: token.clone(),
            at: at(&pa),
        },
    ));
    assert!(t.contains("joined"), "{t}");
    let view = a.membership.view();
    let m = &view.members[&b.membership.key()];
    assert_eq!(m.role, Role::Worker);
    assert!(matches!(m.how, Some(How::Token(_))));
    assert!(m.ephemeral);
    // A worker manages nothing.
    let e = refused(control(&b, FarmControl::Invite));
    assert!(e.contains("only an admin"), "{e}");
    let e = refused(control(
        &b,
        FarmControl::Remove {
            machine: "alpha".into(),
        },
    ));
    assert!(e.contains("only an admin"), "{e}");
    // The token again (a rerun of setup on that machine): still in, nothing new. Its name comes
    // by itself after the join.
    let key = b.membership.key();
    wait_for("beta's name", || {
        a.membership.view().members[&key].name.clone()
    });
    let records = a.membership.records().records.len();
    done(control(
        &b,
        FarmControl::JoinToken {
            token: token.clone(),
            at: at(&pa),
        },
    ));
    assert_eq!(a.membership.records().records.len(), records);
    // Revoked: another machine can't use it.
    let rows = match control(&a, FarmControl::Tokens) {
        FarmControlReply::Tokens(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(rows.len(), 1);
    done(control(
        &a,
        FarmControl::TokenRevoke {
            id: rows[0].id[..8].to_string(),
        },
    ));
    let (_pc, c) = machine(&w, "gamma");
    let e = refused(control(&c, FarmControl::JoinToken { token, at: at(&pa) }));
    assert!(e.contains("revoked"), "{e}");
}

/// A removed machine is not let in again by the token it holds until an admin puts it back; the
/// removal names the token, which still admits it under another key.
#[test]
fn a_removed_machine_cant_come_back_with_its_token() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let make = |ephemeral| {
        let t = done(control(
            &a,
            FarmControl::TokenCreate {
                ephemeral,
                expires_secs: None,
            },
        ));
        t.lines().next().unwrap().to_string()
    };
    let token = make(false);
    let token_join = |st: &State, token: &str| {
        let token = token.to_string();
        control(st, FarmControl::JoinToken { token, at: at(&pa) })
    };
    // A machine hears that it was removed over a session it has; one that has none is told when
    // it calls.
    let linked = |st: &State| {
        wait_for("connected to alpha", || {
            (!st.peers.sessions().is_empty()).then_some(())
        })
    };
    let key = b.membership.key();
    done(token_join(&b, &token));
    linked(&b);
    let remove = || {
        // The code: the newcomer's name may not have come yet.
        let machine = mmrc::net::identity::fingerprint(&key);
        let t = done(control(&a, FarmControl::Remove { machine }));
        wait_for("beta learns it was removed", || {
            (b.membership.farm_id() != a.membership.farm_id()).then_some(())
        });
        t
    };
    let t = remove();
    let id = mmrc::farm::join::Token::parse(&token).unwrap().id;
    let revoke = format!(
        "mmrc farm token revoke {}",
        &mmrc::net::identity::hex(&id)[..8]
    );
    assert!(t.contains(&revoke), "{t}");
    let e = refused(token_join(&b, &token));
    assert!(e.contains("mmrc farm restore"), "{e}");
    assert!(!a.membership.view().is_member(&key));
    // Put back by an admin, it is in again, and its token does not matter.
    let code = mmrc::net::identity::fingerprint(&key);
    done(control(&a, FarmControl::Restore { machine: code }));
    done(token_join(&b, &token));
    assert_eq!(b.membership.farm_id(), a.membership.farm_id());
    // A short-lived machine, removed for being away, comes back with its token.
    let (_pc, c) = machine(&w, "gamma");
    let brief = make(true);
    done(token_join(&c, &brief));
    linked(&c);
    let c_key = c.membership.key();
    (a.membership)
        .add(mmrc::farm::members::Body::Remove { key: c_key })
        .unwrap();
    wait_for("gamma learns it was removed", || {
        (c.membership.farm_id() != a.membership.farm_id()).then_some(())
    });
    done(token_join(&c, &brief));
    assert!(a.membership.view().is_member(&c_key));
}

/// A holder of a token that answers a joiner itself, admitting it to a farm of its own made
/// to hold that token, is not the token's maker: the joiner adopts nothing from it.
#[test]
fn a_token_holder_cant_pose_as_the_farm() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (pm, mallory) = machine(&w, "mallory");
    let (_pb, b) = machine(&w, "beta");
    let text = done(control(
        &a,
        FarmControl::TokenCreate {
            ephemeral: false,
            expires_secs: None,
        },
    ));
    let token = mmrc::farm::join::Token::parse(text.lines().next().unwrap()).unwrap();
    assert_eq!(token.admin, a.membership.key());
    // Mallory's own farm, holding the token as if it made it.
    mallory
        .membership
        .add(mmrc::farm::members::Body::Token {
            id: token.id,
            hash: mmrc::farm::join::token_hash(&token.secret),
            ephemeral: false,
            expires: None,
        })
        .unwrap();
    mallory.membership.keep_token(&token.id, &token.secret);
    let e = refused(control(
        &b,
        FarmControl::JoinToken {
            token: token.text(),
            at: at(&pm),
        },
    ));
    assert!(e.contains("not the machine that made that token"), "{e}");
    assert_ne!(b.membership.farm_id(), mallory.membership.farm_id());
    assert!(!mallory.membership.view().is_member(&b.membership.key()));
    // Mallory first, the maker next: the maker admits it.
    let mut both = at(&pm);
    both.extend(at(&pa));
    done(control(
        &b,
        FarmControl::JoinToken {
            token: token.text(),
            at: both,
        },
    ));
    assert_eq!(b.membership.farm_id(), a.membership.farm_id());
}

#[test]
fn a_token_admits_only_through_its_maker() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (pb, b) = machine(&w, "beta");
    let code = invite(&a);
    done(join(&b, &code, at(&pa)));
    let text = done(control(
        &a,
        FarmControl::TokenCreate {
            ephemeral: false,
            expires_secs: None,
        },
    ));
    let token = text.lines().next().unwrap().to_string();
    // beta holds the token's record once the records reach it.
    wait_for("beta holds the token", || {
        (!b.membership.view().tokens.is_empty()).then_some(())
    });
    let (_pc, c) = machine(&w, "gamma");
    let e = refused(control(
        &c,
        FarmControl::JoinToken {
            token: token.clone(),
            at: at(&pb),
        },
    ));
    assert!(e.contains("not the machine that made that token"), "{e}");
    // A wrong secret with a live id: the maker refuses.
    let mut forged = mmrc::farm::join::Token::parse(&token).unwrap();
    forged.secret[0] ^= 1;
    let e = refused(control(
        &c,
        FarmControl::JoinToken {
            token: forged.text(),
            at: at(&pa),
        },
    ));
    assert_eq!(e, "wrong token");
    assert!(!a.membership.view().is_member(&c.membership.key()));
}

/// A second code says that it ends the first, and an end past what a clock says is refused.
#[test]
fn invites_and_tokens_say_what_they_do() {
    let w = PeerWorld::new();
    let (_pa, a) = machine(&w, "alpha");
    let first = done(control(&a, FarmControl::Invite));
    assert!(!first.contains("replaces"), "{first}");
    let second = done(control(&a, FarmControl::Invite));
    assert!(second.contains("replaces the code opened here"), "{second}");
    for secs in [u64::MAX, u64::MAX / 2] {
        let e = refused(control(
            &a,
            FarmControl::TokenCreate {
                ephemeral: false,
                expires_secs: Some(secs),
            },
        ));
        assert!(e.contains("too far away"), "{e}");
    }
}

/// A machine leaves the farm by itself: the others drop it, it is on its own, and may join
/// again. The last admin to go is told what it leaves behind.
#[test]
fn a_machine_leaves_the_farm() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let e = refused(control(&b, FarmControl::Leave));
    assert!(e.contains("in no farm"), "{e}");
    let t = done(control(
        &a,
        FarmControl::TokenCreate {
            ephemeral: false,
            expires_secs: None,
        },
    ));
    let token = t.lines().next().unwrap().to_string();
    let join = || {
        let token = token.clone();
        done(control(&b, FarmControl::JoinToken { token, at: at(&pa) }))
    };
    join();
    wait_for("beta connected to alpha", || {
        (b.peers.sessions().len() == 1).then_some(())
    });
    let t = done(control(&b, FarmControl::Leave));
    assert!(!t.contains("only admin"), "{t}");
    assert_ne!(b.membership.farm_id(), a.membership.farm_id());
    assert!(!b.membership.has_others() && b.membership.view().is_admin(&b.membership.key()));
    wait_for("alpha drops beta", || {
        (!a.membership.has_others()).then_some(())
    });
    join();
    let t = done(control(&a, FarmControl::Leave));
    assert!(t.contains("only admin"), "{t}");
}

/// One more record in a farm of many costs a session that record and a summary of the others,
/// whether its signer pushed it or a member learnt it elsewhere; not all of them again.
#[test]
fn one_more_record_does_not_send_them_all() {
    use mmrc::farm::members::Body;
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    done(join(&b, &invite(&a), at(&pa)));
    let name = || Body::Name {
        name: "alpha".into(),
    };
    // Records of alpha's that no one pushed.
    let learn = |n: usize| {
        let mut r = a.membership.records();
        for _ in 0..n {
            r.add_own(a.membership.identity(), name());
        }
        a.membership.merge(&r.records);
    };
    let agree = || {
        wait_for("both hold the same records", || {
            (a.membership.digest() == b.membership.digest()).then_some(())
        })
    };
    // Under any name: a session goes by its address until it knows the other's name.
    let sent = || {
        let all = |s: &State| s.opts.hooks.counted_all("record_bytes:");
        all(&a) + all(&b)
    };
    learn(600);
    agree();
    let before = sent();
    assert!(before > 100_000, "all went once: {before} bytes");
    a.membership.add(name()).unwrap();
    agree();
    let pushed = sent() - before;
    learn(1);
    agree();
    let learnt = sent() - before - pushed;
    eprintln!("600 records: {before} bytes; one pushed: {pushed}; one learnt: {learnt}");
    assert!(pushed + learnt > 0 && pushed + learnt < 20_000);
}

/// A stranger learns a machine's lasting key only while it takes joins: by a code while one is
/// open, by a token while one it made holds.
#[test]
fn a_stranger_gets_no_key_while_nothing_is_open() {
    use mmrc::net::identity::Identity;
    use mmrc::net::tls::{Intent, connect};
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let addr = PeerWorld::address(&pa.join("state"));
    let stranger = Identity::generate();
    let key = |intent| match connect(addr, &stranger, intent, PATIENCE) {
        Ok((_, key)) => Some(key),
        Err(e) => {
            assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
            None
        }
    };
    let mine = Some(a.membership.key());
    assert_eq!((key(Intent::Join), key(Intent::Token)), (None, None));
    let _ = invite(&a);
    assert_eq!((key(Intent::Join), key(Intent::Token)), (mine, None));
    done(control(
        &a,
        FarmControl::TokenCreate {
            ephemeral: false,
            expires_secs: None,
        },
    ));
    assert_eq!(key(Intent::Token), mine);
}

/// A stranger's join exchanges hold their handshake turns until they end, and end within
/// their deadline: one address can't hold more of them than its handshakes, nor for long.
#[test]
fn a_strangers_idle_join_exchanges_are_bounded() {
    use mmrc::daemon::listen::{EXCHANGE_TIME, UNPROVEN_PER_ADDRESS};
    use mmrc::net::identity::Identity;
    use mmrc::net::tls::{Intent, connect};
    use std::io::Read;
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let addr = PeerWorld::address(&pa.join("state"));
    let stranger = Identity::generate();
    let _ = invite(&a);
    let quick = Duration::from_secs(3);
    let idle: Vec<_> = (0..UNPROVEN_PER_ADDRESS)
        .map(|_| connect(addr, &stranger, Intent::Join, PATIENCE).unwrap().0)
        .collect();
    assert!(
        connect(addr, &stranger, Intent::Join, quick).is_err(),
        "one more waits its turn"
    );
    let started = Instant::now();
    for mut s in idle {
        s.sock.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut b = [0u8; 1];
        assert!(!matches!(s.read(&mut b), Ok(1)));
    }
    assert!(
        started.elapsed() < EXCHANGE_TIME + Duration::from_secs(5),
        "cut at the deadline, not after {:?}",
        started.elapsed()
    );
    assert!(connect(addr, &stranger, Intent::Join, PATIENCE).is_ok());
}

#[test]
fn removed_machines_are_dropped_and_restored_with_their_role() {
    let w = PeerWorld::new();
    let (pa, a) = machine(&w, "alpha");
    let (_pb, b) = machine(&w, "beta");
    let code = invite(&a);
    done(join(&b, &code, at(&pa)));
    let bk = b.membership.key();
    // Its own name record reaches alpha over the control session.
    wait_for("alpha knows beta's name", || {
        a.membership.name_of(&bk).filter(|n| n == "beta")
    });
    let mut before = a.membership.records();
    let t = done(control(
        &a,
        FarmControl::Remove {
            machine: "beta".into(),
        },
    ));
    assert!(t.contains("removed beta"), "{t}");
    // A record that came last and never counted says nothing of its role.
    let void = before.add_own(
        b.membership.identity(),
        Body::Member {
            key: bk,
            role: Role::Worker,
            how: How::Restored,
        },
    );
    a.membership.merge(std::slice::from_ref(&void));
    assert_eq!(a.membership.records().records.last(), Some(&void));
    assert!(!a.membership.view().is_member(&bk));
    wait_for("alpha drops its link to beta", || {
        a.peers
            .status()
            .iter()
            .all(|s| s.host != "beta")
            .then_some(())
    });
    let rows = match control(&a, FarmControl::Members) {
        FarmControlReply::Members(r) => r,
        other => panic!("{other:?}"),
    };
    assert!(
        rows.iter().any(|r| r.name == "beta" && r.role == "removed"),
        "{rows:?}"
    );
    done(control(
        &a,
        FarmControl::Restore {
            machine: "beta".into(),
        },
    ));
    let view = a.membership.view();
    assert_eq!(view.members[&bk].role, Role::Admin);
    assert_eq!(view.members[&bk].how, Some(How::Restored));
    let e = refused(control(
        &a,
        FarmControl::Remove {
            machine: "alpha".into(),
        },
    ));
    assert!(e.contains("this machine"), "{e}");
}
