//! A farm across VPNs, end to end: in-process daemons on no shared local network, fake VPN
//! commands per machine (scripts printing what `tailscale status --json`, `netbird status
//! --json` and `zerotier-cli -j listnetworks`/`listpeers` print), and loopback addresses
//! standing in for VPN ones. Members tell each other their VPN endpoints in every hello and
//! welcome, find each other among the machines a VPN's command lists, and are dialed there
//! when their local addresses fail; a machine of another farm on the VPN is never joined or
//! trusted; without a VPN nothing changes.

use crate::common;

use common::loopback::PeerWorld;
use mmrc::daemon::state::State;
use mmrc::farm::membership::Reach;
use mmrc::farm::serve::control;
use mmrc::farm::{FarmControl, FarmControlReply};
use mmrc::net::identity::{PublicKey, hex};
use mmrc::net::netid::{self, Gateway, Network};
use mmrc::net::netif::IfAddr;
use mmrc::net::tls::Intent;
use mmrc::net::vpn::Kind;
use mmrc::remote::transport::{Directory, Link, LinkOpts, LinkTarget, Route};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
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

/// A home network behind a gateway with hardware address `gateway`: each machine of a test is
/// on one of its own.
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

/// A machine of the VPN as the fake command lists it.
struct Node<'a> {
    host: &'a str,
    dns: &'a str,
    ips: &'a [&'a str],
}

fn node_json(n: &Node, online: bool) -> String {
    let ips: Vec<String> = n.ips.iter().map(|i| format!("\"{i}\"")).collect();
    format!(
        "{{\"HostName\":\"{}\",\"DNSName\":\"{}\",\"TailscaleIPs\":[{}],\"Online\":{online}}}",
        n.host,
        n.dns,
        ips.join(",")
    )
}

/// A fake `tailscale` in `dir` that prints a running VPN with `me` and `peers` (online).
fn fake_tailscale(dir: &Path, me: &Node, peers: &[Node]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let peers: Vec<String> = peers
        .iter()
        .enumerate()
        .map(|(i, p)| format!("\"nodekey:{i}\":{}", node_json(p, true)))
        .collect();
    let json = format!(
        "{{\"BackendState\":\"Running\",\"Self\":{},\"Peer\":{{{}}}}}",
        node_json(me, true),
        peers.join(",")
    );
    let status = dir.join("status.json");
    std::fs::write(&status, json).unwrap();
    printing(&dir.join("tailscale"), &[("status --json", &status)])
}

/// A machine alone in a farm of its own on a network of its own, its daemon in this process,
/// running `tailscale` if given.
fn machine(
    w: &PeerWorld,
    p: &Path,
    gateway: &str,
    tailscale: Option<&Path>,
) -> Arc<mmrc::daemon::state::State> {
    machine_on(w, p, gateway, tailscale.map(|t| (Kind::Tailscale, t)))
}

/// A machine alone in a farm of its own on a network of its own, its daemon in this process,
/// running the command of VPN `cli` if given.
fn machine_on(
    w: &PeerWorld,
    p: &Path,
    gateway: &str,
    cli: Option<(Kind, &Path)>,
) -> Arc<mmrc::daemon::state::State> {
    let nets = network(gateway);
    w.start_in_process(p, mmrc::config::Config::default(), |o| {
        o.hooks.set_networks(nets).set_stationary(true);
        if let Some((kind, c)) = cli {
            o.hooks.set_vpn_cli(kind, c);
        }
    })
}

/// A fake `netbird` in `dir` that prints a connected NetBird with this machine `me` (its name,
/// address) and `peers` (name, address, status).
fn fake_netbird(dir: &Path, me: (&str, &str), peers: &[(&str, &str, &str)]) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let peers: Vec<String> = peers
        .iter()
        .map(|(fqdn, ip, status)| {
            format!(
                "{{\"fqdn\":\"{fqdn}\",\"netbirdIp\":\"{ip}\",\"status\":\"{status}\",\
                 \"connectionType\":\"P2P\"}}"
            )
        })
        .collect();
    let json = format!(
        "{{\"peers\":{{\"total\":{n},\"connected\":{n},\"details\":[{}]}},\
         \"daemonStatus\":\"Connected\",\"netbirdIp\":\"{}/16\",\"fqdn\":\"{}\",\
         \"lazyConnectionEnabled\":false}}",
        peers.join(","),
        me.1,
        me.0,
        n = peers.len()
    );
    let status = dir.join("status.json");
    std::fs::write(&status, json).unwrap();
    printing(&dir.join("netbird"), &[("status --json", &status)])
}

/// A fake `zerotier-cli` in `dir`: `networks` and `peers` are what `-j listnetworks` and
/// `-j listpeers` print; `None`: it fails as it does for a user who may not read the
/// service's auth token.
fn fake_zerotier(dir: &Path, lists: Option<(&str, &str)>) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let bin = dir.join("zerotier-cli");
    match lists {
        Some((networks, peers)) => {
            let (n, p) = (dir.join("networks.json"), dir.join("peers.json"));
            std::fs::write(&n, networks).unwrap();
            std::fs::write(&p, peers).unwrap();
            printing(&bin, &[("-j listnetworks", &n), ("-j listpeers", &p)])
        }
        None => saying(&bin, "authtoken.secret not found or readable", 2),
    }
}

/// A command at `bin` (`bin.cmd` on Windows) that prints the file of the case whose
/// arguments it was given, and exits 2 for any others.
fn printing(bin: &Path, cases: &[(&str, &Path)]) -> PathBuf {
    if cfg!(windows) {
        let mut t = String::from("@echo off\r\n");
        for (args, file) in cases {
            t += &format!(
                "if \"%*\"==\"{args}\" (type \"{}\" & exit /b 0)\r\n",
                file.display()
            );
        }
        command(bin, &(t + "exit /b 2\r\n"))
    } else {
        let mut t = String::from("#!/bin/sh\ncase \"$*\" in\n");
        for (args, file) in cases {
            t += &format!("'{args}') exec cat '{}' ;;\n", file.display());
        }
        command(bin, &(t + "esac\nexit 2\n"))
    }
}

/// A command at `bin` (`bin.cmd` on Windows) that prints `line` and exits with `code`.
fn saying(bin: &Path, line: &str, code: i32) -> PathBuf {
    if cfg!(windows) {
        command(
            bin,
            &format!("@echo off\r\necho {line}\r\nexit /b {code}\r\n"),
        )
    } else {
        command(bin, &format!("#!/bin/sh\necho '{line}'\nexit {code}\n"))
    }
}

/// The script `text` at `bin` (`bin.cmd` on Windows), runnable.
fn command(bin: &Path, text: &str) -> PathBuf {
    let path = if cfg!(windows) {
        bin.with_extension("cmd")
    } else {
        bin.to_path_buf()
    };
    #[cfg(unix)]
    common::loopback::write_script(&path, text);
    #[cfg(windows)]
    std::fs::write(&path, text).unwrap();
    path
}

fn done(r: FarmControlReply) -> String {
    match r {
        FarmControlReply::Done(t) => t,
        other => panic!("{other:?}"),
    }
}

/// The connection `st` shows for its member `host` once it is connected.
fn connected(st: &State, host: &str) -> String {
    wait_for(&format!("connected to {host}"), || {
        st.peers
            .status()
            .into_iter()
            .find(|s| s.host == host && s.state == "connected")
            .map(|s| s.connection)
    })
}

/// A local address that takes connections and never answers.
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

/// Where a member that moved was: `stale`, and what it told of its VPN.
struct Moved {
    stale: SocketAddr,
    reach: Reach,
}

impl Directory for Moved {
    fn addresses(&self, _: &PublicKey) -> Vec<SocketAddr> {
        vec![self.stale]
    }

    fn reached(&self, _: &PublicKey, _: SocketAddr) {}

    fn vpn(&self, _: &PublicKey) -> Reach {
        self.reach.clone()
    }
}

/// A link from `st` to its member `key`, as its peers make them, knowing what `dir` does.
fn link_to(st: &State, key: PublicKey, dir: Moved) -> Arc<Link> {
    let name = st.membership.name_of(&key).unwrap();
    Link::start(
        LinkTarget { key, name },
        st.membership.identity().clone(),
        Arc::new(dir),
        LinkOpts::from_options(&st.opts, st.farm_port.clone()),
    )
}

#[test]
fn members_on_no_shared_network_find_each_other_on_the_vpn() {
    let w = PeerWorld::new();
    let (pa, pb, pc) = (
        w.loner("alpha", ""),
        w.loner("beta", ""),
        w.loner("other", ""),
    );
    PeerWorld::one_farm(&[(&pa.join("state"), "alpha"), (&pb.join("state"), "beta")]);
    // Beta and the machine of another farm first: their ports go in alpha's VPN.
    let b = machine(&w, &pb, "1a:2b:3c:4d:5e:02", None);
    let c = machine(&w, &pc, "1a:2b:3c:4d:5e:03", None);
    let (b_at, c_at) = (
        PeerWorld::address(&pb.join("state")),
        PeerWorld::address(&pc.join("state")),
    );
    let cli = fake_tailscale(
        &w.root.path().join("tailscale-alpha"),
        &Node {
            host: "alpha",
            dns: "alpha.example.ts.net.",
            ips: &["127.0.0.1"],
        },
        &[
            Node {
                host: "beta",
                dns: "localhost.",
                ips: &["127.0.0.1"],
            },
            Node {
                host: "other",
                dns: "other.example.ts.net.",
                ips: &["127.0.0.1"],
            },
        ],
    );
    let a = machine(&w, &pa, "1a:2b:3c:4d:5e:01", Some(&cli));
    a.opts.hooks.set_vpn_ports(&[c_at.port(), b_at.port()]);
    let (a_key, b_key, c_key) = (a.membership.key(), b.membership.key(), c.membership.key());
    assert!(a.membership.addresses_of(&b_key).is_empty());
    mmrc::farm::vpn::look(&a);
    // Beta answered as a member: alpha keeps where it is, its VPN name with it.
    wait_for("alpha finds beta on the vpn", || {
        a.membership
            .addresses_of(&b_key)
            .contains(&b_at)
            .then_some(())
    });
    assert_eq!(
        a.membership.vpn_of(&b_key),
        Reach {
            addrs: vec![b_at],
            name: Some(("localhost".into(), b_at.port())),
        }
    );
    // Alpha's own endpoints are what its tailscale says of it.
    let own = a.vpn.own();
    assert_eq!(own.name.as_deref(), Some("alpha.example.ts.net"));
    assert_eq!(
        own.addrs,
        vec!["127.0.0.1".parse::<std::net::IpAddr>().unwrap()]
    );
    // The machine of the other farm is neither joined nor trusted, and learns nothing.
    let local = a.membership.local();
    assert!(!local.addresses.contains_key(&hex(&c_key)));
    assert!(!local.vpn.contains_key(&hex(&c_key)));
    assert!(!a.membership.view().is_member(&c_key));
    assert_eq!(a.membership.view().members.len(), 2);
    assert!(!c.membership.has_others());
    assert!(c.membership.local().addresses.is_empty());
    // Connected over the VPN, both ways: beta learns alpha's endpoints from its hello.
    // Alpha names the VPN its command lists beta on; beta, with no command, says vpn.
    let via = connected(&a, "beta");
    assert_eq!(via, format!("up ({b_at}, vpn: Tailscale)"));
    let peer = |st: &State, host: &str| {
        mmrc::daemon::control::status(st)
            .peers
            .into_iter()
            .find(|p| p.host == host)
            .unwrap()
    };
    let p = peer(&a, "beta");
    assert_eq!(p.link.as_deref(), Some("vpn"));
    assert_eq!(p.vpn.as_deref(), Some("Tailscale"));
    assert_eq!(
        mmrc::daemon::control::status(&a).vpns,
        vec!["Tailscale (127.0.0.1)".to_string()]
    );
    let a_at = PeerWorld::address(&pa.join("state"));
    wait_for("beta learns alpha's vpn endpoints", || {
        (b.membership.vpn_of(&a_key).name == Some(("alpha.example.ts.net".into(), a_at.port())))
            .then_some(())
    });
    assert_eq!(b.membership.vpn_of(&a_key).addrs, vec![a_at]);
    assert_eq!(connected(&b, "alpha"), format!("up ({a_at}, vpn)"));
    assert_eq!(peer(&b, "alpha").vpn.as_deref(), Some("vpn"));
    assert!(mmrc::daemon::control::status(&b).vpns.is_empty());
    // Asked again, nothing new: beta is known, the other machine was asked lately.
    mmrc::farm::vpn::look(&a);
    assert!(!a.membership.view().is_member(&c_key));
    assert!(!c.membership.has_others());
}

#[test]
fn a_member_whose_local_address_hangs_is_reached_on_the_vpn_at_once() {
    let w = PeerWorld::new();
    let (pa, pb) = (w.loner("alpha", ""), w.loner("beta", ""));
    let me = |host| Node {
        host,
        dns: "localhost.",
        ips: &["127.0.0.1"],
    };
    let ca = fake_tailscale(&w.root.path().join("ts-a"), &me("alpha"), &[]);
    let cb = fake_tailscale(&w.root.path().join("ts-b"), &me("beta"), &[]);
    let a = machine(&w, &pa, "1a:2b:3c:4d:5e:01", Some(&ca));
    let b = machine(&w, &pb, "1a:2b:3c:4d:5e:02", Some(&cb));
    mmrc::farm::vpn::look(&a);
    mmrc::farm::vpn::look(&b);
    // Joined by code at alpha's VPN name.
    let t = done(control(&a, FarmControl::Invite));
    assert!(t.contains("(over the vpn: --at localhost:"), "{t}");
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    let a_at = PeerWorld::address(&pa.join("state"));
    let at = vec![format!("localhost:{}", a_at.port())];
    let t = done(control(&b, FarmControl::Join { code, at }));
    assert!(t.contains("joined the farm through alpha"), "{t}");
    let (b_key, b_at) = (b.membership.key(), PeerWorld::address(&pb.join("state")));
    wait_for("alpha learns beta's vpn endpoints", || {
        (a.membership.vpn_of(&b_key).addrs == vec![b_at]).then_some(())
    });
    // Beta moved: the address alpha last reached it at takes connections and never answers.
    let stale = silent_listener();
    let moved = Moved {
        stale,
        reach: a.membership.vpn_of(&b_key),
    };
    let link = link_to(&a, b_key, moved);
    let began = Instant::now();
    let got = link.dial(Intent::Peer, a.opts.peer_connect).unwrap().at;
    assert_eq!(got, b_at);
    assert_eq!(link.route(got), Route::Vpn);
    assert!(
        began.elapsed() < a.opts.peer_connect / 4,
        "{:?}",
        began.elapsed()
    );
    // Its VPN address changed too: its MagicDNS name still finds it.
    let moved = Moved {
        stale,
        reach: Reach {
            addrs: vec![],
            name: Some(("localhost".into(), b_at.port())),
        },
    };
    let link = link_to(&a, b_key, moved);
    let got = link.dial(Intent::Peer, a.opts.peer_connect).unwrap().at;
    assert_eq!(got.port(), b_at.port());
}

#[test]
fn without_a_vpn_nothing_changes() {
    let w = PeerWorld::new();
    let (pa, pb) = (w.loner("alpha", ""), w.loner("beta", ""));
    let a = machine(&w, &pa, "1a:2b:3c:4d:5e:01", None);
    let b = machine(&w, &pb, "1a:2b:3c:4d:5e:01", None);
    mmrc::farm::vpn::look(&a);
    let t = done(control(&a, FarmControl::Invite));
    assert!(!t.contains("vpn"), "{t}");
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    let at = vec![PeerWorld::address(&pa.join("state")).to_string()];
    done(control(&b, FarmControl::Join { code, at }));
    let via = connected(&b, "alpha");
    assert!(via.ends_with(", local network)"), "{via}");
    let via = connected(&a, "beta");
    assert!(via.ends_with(", local network)"), "{via}");
    for st in [&a, &b] {
        assert!(st.vpn.own().is_empty());
        assert!(st.membership.local().vpn.is_empty());
        assert!(mmrc::daemon::control::status(st).vpns.is_empty());
    }
}

#[test]
fn members_on_no_shared_network_find_each_other_on_netbird() {
    let w = PeerWorld::new();
    let (pa, pb, pc) = (
        w.loner("alpha", ""),
        w.loner("beta", ""),
        w.loner("other", ""),
    );
    PeerWorld::one_farm(&[(&pa.join("state"), "alpha"), (&pb.join("state"), "beta")]);
    let b = machine(&w, &pb, "1a:2b:3c:4d:5e:02", None);
    let c = machine(&w, &pc, "1a:2b:3c:4d:5e:03", None);
    let (b_at, c_at) = (
        PeerWorld::address(&pb.join("state")),
        PeerWorld::address(&pc.join("state")),
    );
    let cli = fake_netbird(
        &w.root.path().join("netbird-alpha"),
        ("alpha.netbird.cloud", "127.0.0.1"),
        &[
            ("localhost", "127.0.0.1", "Connected"),
            ("other.netbird.cloud", "127.0.0.1", "Connected"),
        ],
    );
    let a = machine_on(&w, &pa, "1a:2b:3c:4d:5e:01", Some((Kind::NetBird, &cli)));
    a.opts.hooks.set_vpn_ports(&[c_at.port(), b_at.port()]);
    let (b_key, c_key) = (b.membership.key(), c.membership.key());
    mmrc::farm::vpn::look(&a);
    wait_for("alpha finds beta on NetBird", || {
        a.membership
            .addresses_of(&b_key)
            .contains(&b_at)
            .then_some(())
    });
    assert_eq!(
        a.membership.vpn_of(&b_key),
        Reach {
            addrs: vec![b_at],
            name: Some(("localhost".into(), b_at.port())),
        }
    );
    // Alpha's endpoints and the VPN it is on are what its netbird says of it.
    let own = a.vpn.own();
    assert_eq!(own.name.as_deref(), Some("alpha.netbird.cloud"));
    assert_eq!(
        mmrc::daemon::control::status(&a).vpns,
        vec!["NetBird (127.0.0.1)".to_string()]
    );
    // The machine of the other farm is neither joined nor trusted.
    assert!(!a.membership.view().is_member(&c_key));
    assert!(!c.membership.has_others());
    assert_eq!(connected(&a, "beta"), format!("up ({b_at}, vpn: NetBird)"));
}

/// ZeroTier's command names this machine's networks and their addresses: alpha tells beta
/// its ZeroTier address and beta reaches it there once its local address is gone. Peers'
/// addresses are known only on networks giving them by node (RFC 4193, 6PLANE), which the
/// loopback stand-ins can't be: that part is in the unit tests.
#[test]
fn a_member_on_zerotier_tells_its_address_and_is_reached_there() {
    let w = PeerWorld::new();
    let (pa, pb) = (w.loner("alpha", ""), w.loner("beta", ""));
    let networks = r#"[{"id":"8056c2e21c000001","name":"office","status":"OK",
        "assignedAddresses":["127.0.0.1/8"],"portDeviceName":"zt3jnf7l2k"}]"#;
    let peers = r#"[{"address":"89e92ceee5","role":"LEAF","paths":[{"expired":false}]}]"#;
    let ca = fake_zerotier(&w.root.path().join("zt-a"), Some((networks, peers)));
    let a = machine_on(&w, &pa, "1a:2b:3c:4d:5e:01", Some((Kind::ZeroTier, &ca)));
    let b = machine(&w, &pb, "1a:2b:3c:4d:5e:02", None);
    mmrc::farm::vpn::look(&a);
    assert_eq!(
        a.vpn.own().addrs,
        vec!["127.0.0.1".parse::<std::net::IpAddr>().unwrap()]
    );
    assert_eq!(
        mmrc::daemon::control::status(&a).vpns,
        vec!["ZeroTier (zt3jnf7l2k: 127.0.0.1)".to_string()]
    );
    let t = done(control(&a, FarmControl::Invite));
    let code = t.split_whitespace().nth(2).unwrap().to_string();
    let a_at = PeerWorld::address(&pa.join("state"));
    done(control(
        &b,
        FarmControl::Join {
            code,
            at: vec![a_at.to_string()],
        },
    ));
    let a_key = a.membership.key();
    wait_for("beta learns alpha's ZeroTier address", || {
        (b.membership.vpn_of(&a_key).addrs == vec![a_at]).then_some(())
    });
    let moved = Moved {
        stale: silent_listener(),
        reach: b.membership.vpn_of(&a_key),
    };
    let link = link_to(&b, a_key, moved);
    let got = link.dial(Intent::Peer, b.opts.peer_connect).unwrap().at;
    assert_eq!(got, a_at);
    assert_eq!(link.route(got), Route::Vpn);
}

/// A `zerotier-cli` this user may not run (no auth token) and a NetBird that is not
/// connected are passed over quietly.
#[test]
fn a_vpn_command_that_fails_changes_nothing() {
    let w = PeerWorld::new();
    let pa = w.loner("alpha", "");
    let zt = fake_zerotier(&w.root.path().join("zt"), None);
    let a = machine_on(&w, &pa, "1a:2b:3c:4d:5e:01", Some((Kind::ZeroTier, &zt)));
    let nb_dir = w.root.path().join("nb");
    std::fs::create_dir_all(&nb_dir).unwrap();
    let nb = saying(
        &nb_dir.join("netbird"),
        "{\"daemonStatus\":\"NeedsLogin\",\"netbirdIp\":\"\"}",
        0,
    );
    a.opts.hooks.set_vpn_cli(Kind::NetBird, &nb);
    mmrc::farm::vpn::look(&a);
    assert!(a.vpn.own().is_empty());
    assert!(mmrc::daemon::control::status(&a).vpns.is_empty());
}
