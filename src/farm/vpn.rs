//! The farm over VPNs: this machine's own VPN endpoints (its VPN addresses and its name on a
//! VPN), told to members in each peer hello and welcome; which VPNs this machine is on; and,
//! where a VPN's own command lists the machines on it (Tailscale, NetBird, ZeroTier), the
//! members among those online, found by asking each whether it is a member
//! ([`Intent::Ask`](crate::net::tls::Intent::Ask)).
//!
//! Nothing is joined or trusted this way: an answer is recorded only when the machine proved a
//! key that is a member's here, and a VPN never counts as a private network, so no stranger
//! joins over it without a code.

use crate::daemon::state::State;
use crate::farm::nearby::{AskReply, ask};
use crate::net::identity::PublicKey;
use crate::net::netif::IfAddr;
use crate::net::vpn::{self, Endpoints, Kind, Known, Look, Node};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How often the VPNs are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(60);
/// How long an address no member answered at is not asked again.
const ASKED_FOR: Duration = Duration::from_secs(600);
/// For this long after a member is new here, the machines are asked at every look: the new one
/// was asked before it was a member, or it has not heard yet that this machine is one.
const NEW_FOR: Duration = Duration::from_secs(300);
/// Machines asked at once.
const ASKING_AT_ONCE: usize = 8;
/// A look starts asking no more machines of a VPN after this long: the next look goes on with
/// the rest.
const ASKING_FOR: Duration = Duration::from_secs(30);
/// How often the looking thread checks whether a look is due.
const TICK: Duration = Duration::from_secs(1);
/// The VPNs whose commands list the machines on them, in the order their names are taken.
const LISTING: [Kind; 3] = [Kind::Tailscale, Kind::NetBird, Kind::ZeroTier];

/// A VPN this machine is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct On {
    pub kind: Kind,
    /// Its interface here, if known.
    pub iface: Option<String>,
    /// This machine's addresses on it.
    pub addrs: Vec<IpAddr>,
}

impl On {
    /// `Tailscale (utun4: 100.80.1.2, fd7a:115c:a1e0::5)`, `vpn (wg0: 10.8.0.2)`.
    pub fn text(&self) -> String {
        let addrs: Vec<String> = self.addrs.iter().map(IpAddr::to_string).collect();
        match &self.iface {
            Some(i) => format!("{} ({i}: {})", self.kind.name(), addrs.join(", ")),
            None => format!("{} ({})", self.kind.name(), addrs.join(", ")),
        }
    }
}

/// This machine on its VPNs.
#[derive(Default)]
pub struct Vpn {
    /// Its endpoints and what the VPNs' commands said, shared with the links.
    known: Arc<Known>,
    /// The VPNs it is on.
    on: Mutex<Vec<On>>,
    /// Addresses asked in the last [`ASKED_FOR`] at which no member answered, and when.
    asked: Mutex<HashMap<SocketAddr, Instant>>,
    /// The other members at the last look, and when one of them was new.
    others: Mutex<(HashSet<PublicKey>, Option<Instant>)>,
    /// A look is due now (the network changed).
    due: AtomicBool,
}

impl std::fmt::Debug for Vpn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vpn").field("own", &self.own()).finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Vpn {
    /// A machine at `ip` may be a member now: the next look asks it again.
    pub(super) fn forget_asked(&self, ip: IpAddr) {
        lock(&self.asked).retain(|a, _| a.ip() != ip);
    }

    /// How long an address at which no member answered is not asked again, the other members
    /// being `others` now: not at all while one of them is new ([`NEW_FOR`]).
    fn asked_for(&self, others: HashSet<PublicKey>, now: Instant) -> Duration {
        let mut g = lock(&self.others);
        if !others.is_subset(&g.0) {
            g.1 = Some(now);
        }
        g.0 = others;
        match g.1 {
            Some(t) if now.duration_since(t) < NEW_FOR => Duration::ZERO,
            _ => ASKED_FOR,
        }
    }

    /// This machine's VPN endpoints.
    pub fn own(&self) -> Endpoints {
        self.known.own()
    }

    /// What is known, shared with the links that tell the endpoints and name the VPNs.
    pub fn known(&self) -> Arc<Known> {
        self.known.clone()
    }

    /// The VPNs this machine is on, as of the last look.
    pub fn on(&self) -> Vec<On> {
        lock(&self.on).clone()
    }
}

/// `kind`'s command to run (test builds: only the one a test names).
fn cli(state: &State, kind: Kind) -> Option<PathBuf> {
    #[cfg(feature = "test-hooks")]
    {
        state.opts.hooks.vpn_cli(kind)
    }
    #[cfg(not(feature = "test-hooks"))]
    {
        let _ = state;
        let path = std::env::var_os("PATH");
        match kind {
            Kind::Tailscale => vpn::tailscale::find_cli(path.as_deref()),
            Kind::NetBird => vpn::netbird::find_cli(path.as_deref()),
            Kind::ZeroTier => vpn::zerotier::find_cli(path.as_deref()),
            _ => None,
        }
    }
}

/// What the VPNs' commands say, each that is here and answers.
fn looks(state: &State) -> Vec<Look> {
    let mut out = Vec::new();
    for kind in LISTING {
        let Some(c) = cli(state, kind) else { continue };
        match kind {
            Kind::Tailscale => out.extend(vpn::tailscale::look(&c)),
            Kind::NetBird => out.extend(vpn::netbird::look(&c)),
            Kind::ZeroTier => out.extend(vpn::zerotier::look(&c).unwrap_or_default()),
            _ => {}
        }
    }
    out
}

/// This machine's interface addresses (test builds: only those `MMRC_TEST_IFADDRS` fakes).
fn interface_addrs() -> Vec<IfAddr> {
    #[cfg(feature = "test-hooks")]
    if std::env::var_os("MMRC_TEST_IFADDRS").is_none() {
        return Vec::new();
    }
    crate::net::netif::addresses()
}

/// The farm ports a machine on a VPN is asked at: this machine's and the default.
pub(super) fn ports(state: &State) -> Vec<u16> {
    #[cfg(feature = "test-hooks")]
    if let Some(p) = state.opts.hooks.vpn_ports() {
        return p;
    }
    let mut out = Vec::new();
    #[cfg(not(feature = "test-hooks"))]
    out.push(crate::config::FARM_PORT);
    let own = state.farm_port.load(Ordering::Relaxed);
    if own != 0 && !out.contains(&own) {
        out.push(own);
    }
    out
}

/// This machine's endpoints: its interfaces' VPN addresses and its addresses the VPNs'
/// commands name, and its name on the first VPN that gives it one.
fn own_endpoints(ifs: &[IfAddr], looks: &[Look]) -> Endpoints {
    let mut e = Endpoints {
        addrs: vpn::own_addrs(ifs),
        name: None,
    };
    for l in looks {
        for a in &l.me.addrs {
            if vpn::dialable(*a) && !e.addrs.contains(a) {
                e.addrs.push(*a);
            }
        }
        if e.name.is_none() {
            e.name = l.me.name.clone();
        }
    }
    e
}

/// The VPNs this machine is on: one per interface with a VPN address others may reach, named
/// by the command whose VPN has that address or interface, else by the interface; then those
/// a command names with addresses no such interface has.
fn on_vpns(ifs: &[IfAddr], looks: &[Look]) -> Vec<On> {
    let mut out: Vec<On> = Vec::new();
    for a in ifs.iter().filter(|a| a.reachable() && a.on_vpn()) {
        let listed = looks
            .iter()
            .find(|l| l.me.addrs.contains(&a.addr) || l.iface.as_deref() == Some(&a.name))
            .map(|l| l.kind);
        let kind = listed.or(a.vpn_kind()).unwrap_or(Kind::Other);
        match out.iter_mut().find(|o| o.iface.as_deref() == Some(&a.name)) {
            Some(o) => {
                if o.kind == Kind::Other || listed.is_some() {
                    o.kind = kind;
                }
                if !o.addrs.contains(&a.addr) {
                    o.addrs.push(a.addr);
                }
            }
            None => out.push(On {
                kind,
                iface: Some(a.name.clone()),
                addrs: vec![a.addr],
            }),
        }
    }
    for l in looks {
        let shown = out
            .iter()
            .any(|o| o.addrs.iter().any(|a| l.me.addrs.contains(a)));
        if !shown && !l.me.addrs.is_empty() {
            out.push(On {
                kind: l.kind,
                iface: l.iface.clone(),
                addrs: l.me.addrs.clone(),
            });
        }
    }
    out
}

/// Look at the VPNs now: this machine's endpoints, the VPNs it is on, what their commands say
/// of the other machines, and the members among those online.
pub fn look(state: &State) {
    let ifs = interface_addrs();
    let looks = looks(state);
    let v = &state.vpn;
    v.known.set_own(own_endpoints(&ifs, &looks));
    v.known.set_seen(&looks);
    *lock(&v.on) = on_vpns(&ifs, &looks);
    for l in &looks {
        find(state, l);
    }
}

/// Look again soon (the network changed).
pub fn changed(state: &State) {
    state.vpn.due.store(true, Ordering::Relaxed);
}

/// The machines of `l` worth asking, each at one address per farm port: online, and not where
/// a member is known, no member answered lately, or another machine listed has an address.
fn to_ask(
    l: &Look,
    ports: &[u16],
    known: &HashSet<SocketAddr>,
    asked: &HashMap<SocketAddr, Instant>,
) -> Vec<(Node, Vec<SocketAddr>)> {
    let mut out = Vec::new();
    let mut listed: HashSet<SocketAddr> = HashSet::new();
    for n in l.peers.iter().filter(|n| n.online) {
        let mut addrs = n.addrs.clone();
        addrs.sort_by_key(|a| !a.is_ipv4());
        for &port in ports {
            let at: Vec<SocketAddr> = addrs.iter().map(|a| SocketAddr::new(*a, port)).collect();
            if at.is_empty()
                || at
                    .iter()
                    .any(|a| known.contains(a) || asked.contains_key(a) || listed.contains(a))
            {
                continue;
            }
            listed.extend(at.iter().copied());
            out.push((n.clone(), at));
        }
    }
    out
}

/// Ask the online machines of `l` that may be members whether they are.
fn find(state: &State, l: &Look) {
    let m = &state.membership;
    if !m.has_others() || state.farm_port.load(Ordering::Relaxed) == 0 {
        return;
    }
    let me = m.key();
    let others: HashSet<PublicKey> = (m.view().members.keys())
        .filter(|k| **k != me)
        .copied()
        .collect();
    let known: HashSet<SocketAddr> = others.iter().flat_map(|k| m.addresses_of(k)).collect();
    let asked_for = state.vpn.asked_for(others, Instant::now());
    let asked = &state.vpn.asked;
    let list = ask_now(l, &ports(state), &known, &mut lock(asked), asked_for);
    ask_all(&list, ASKING_FOR, asked, &|n, at| {
        let _ = at.iter().any(|a| ask_one(state, l.kind, n, *a));
    });
}

/// The machines of `l` to ask now ([`to_ask`]), those asked within `asked_for` left out: first
/// those not `asked` yet, then those asked longest ago.
fn ask_now(
    l: &Look,
    ports: &[u16],
    known: &HashSet<SocketAddr>,
    asked: &mut HashMap<SocketAddr, Instant>,
    asked_for: Duration,
) -> Vec<(Node, Vec<SocketAddr>)> {
    asked.retain(|_, at| at.elapsed() < ASKED_FOR);
    let mut lately = asked.clone();
    lately.retain(|_, at| at.elapsed() < asked_for);
    let mut list = to_ask(l, ports, known, &lately);
    list.sort_by_key(|(_, at)| at.iter().filter_map(|a| asked.get(a)).max().copied());
    list
}

/// `ask` the machines of `list`, [`ASKING_AT_ONCE`] at once, for about `limit`; each counts as
/// `asked` from when its turn comes.
fn ask_all(
    list: &[(Node, Vec<SocketAddr>)],
    limit: Duration,
    asked: &Mutex<HashMap<SocketAddr, Instant>>,
    ask: &(dyn Fn(&Node, &[SocketAddr]) + Sync),
) {
    let began = Instant::now();
    for chunk in list.chunks(ASKING_AT_ONCE) {
        let now = Instant::now();
        lock(asked).extend(chunk.iter().flat_map(|(_, at)| at).map(|a| (*a, now)));
        std::thread::scope(|sc| {
            for (n, at) in chunk {
                sc.spawn(move || ask(n, at));
            }
        });
        if began.elapsed() >= limit {
            return;
        }
    }
}

/// Ask machine `n` on VPN `kind` at `addr` whether it is a member; record it if it is. Whether
/// it answered: its other addresses need not be asked then.
fn ask_one(state: &State, kind: Kind, n: &Node, addr: SocketAddr) -> bool {
    let m = &state.membership;
    match ask(state, addr) {
        Ok((key, AskReply::Member)) if member(state, &key) => {
            let e = Endpoints {
                addrs: n.addrs.clone(),
                name: n.name.clone(),
            };
            m.told(&key, &e, addr.port());
            m.heard(&key, &[addr]);
            lock(&state.vpn.asked).remove(&addr);
            tracing::info!(
                "found {} on {} at {addr}",
                m.name_of(&key).unwrap_or_default(),
                kind.name()
            );
            state.peers.heard_from(&key);
            true
        }
        Ok(_) => {
            tracing::debug!("{} machine {} ({addr}): not a member", kind.name(), n.host);
            true
        }
        Err(e) => {
            tracing::debug!("{} machine {} ({addr}): {e}", kind.name(), n.host);
            false
        }
    }
}

/// Whether `key` is another member of this machine's farm.
fn member(state: &State, key: &PublicKey) -> bool {
    *key != state.membership.key() && state.membership.view().is_member(key)
}

/// Keep this machine's endpoints and look for members: now, every [`LOOK_EVERY`], and soon after
/// the network changes.
pub fn start(state: &Arc<State>) {
    let ifs = interface_addrs();
    state.vpn.known.set_own(own_endpoints(&ifs, &[]));
    *lock(&state.vpn.on) = on_vpns(&ifs, &[]);
    let weak = Arc::downgrade(state);
    let spawned = std::thread::Builder::new()
        .name("mmrc-vpn".into())
        .spawn(move || {
            let mut last: Option<Instant> = None;
            loop {
                let Some(st) = weak.upgrade() else { return };
                let due = st.vpn.due.swap(false, Ordering::Relaxed);
                if due || last.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
                    look(&st);
                    last = Some(Instant::now());
                }
                drop(st);
                std::thread::sleep(TICK);
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("the VPN watch cannot start: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn node(host: &str, addrs: &[&str], online: bool) -> Node {
        Node {
            via: None,
            name: Some(format!("{host}.example.ts.net")),
            host: host.into(),
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            online,
        }
    }

    fn look_of(kind: Kind, me: Node, peers: Vec<Node>, iface: Option<&str>) -> Look {
        Look {
            kind,
            me,
            peers,
            iface: iface.map(str::to_string),
        }
    }

    fn addr(name: &str, a: &str, prefix: u8) -> IfAddr {
        IfAddr {
            name: name.into(),
            addr: ip(a),
            prefix,
            loopback: name.starts_with("lo"),
            direct: false,
            index: 0,
            vpn: vpn::classify::macos(name, name.starts_with("utun")),
        }
    }

    #[test]
    fn only_online_machines_not_known_or_asked_lately_are_asked() {
        let s = look_of(
            Kind::Tailscale,
            node("me", &["100.64.0.1"], true),
            vec![
                node("desk", &["fd7a:115c:a1e0::2", "100.64.0.2"], true),
                node("known", &["100.64.0.3"], true),
                node("off", &["100.64.0.4"], false),
                node("asked", &["100.64.0.5"], true),
                node("bare", &[], true),
                node("again", &["100.64.0.2"], true),
            ],
            None,
        );
        let at = |a: &str| -> SocketAddr { a.parse().unwrap() };
        let known = HashSet::from([at("100.64.0.3:47811")]);
        let asked = HashMap::from([(at("100.64.0.5:47811"), Instant::now())]);
        let got = to_ask(&s, &[47811, 5000], &known, &asked);
        let got: Vec<(String, Vec<SocketAddr>)> =
            got.into_iter().map(|(n, a)| (n.host, a)).collect();
        assert_eq!(
            got,
            vec![
                (
                    "desk".into(),
                    vec![at("100.64.0.2:47811"), at("[fd7a:115c:a1e0::2]:47811")]
                ),
                (
                    "desk".into(),
                    vec![at("100.64.0.2:5000"), at("[fd7a:115c:a1e0::2]:5000")]
                ),
                ("known".into(), vec![at("100.64.0.3:5000")]),
                ("asked".into(), vec![at("100.64.0.5:5000")]),
            ]
        );
    }

    /// A look at a VPN with many machines ends in time; the next ones go on where it stopped,
    /// also while a new member has every machine asked again.
    #[test]
    fn a_long_list_is_asked_over_several_looks() {
        let nodes: Vec<Node> = (1..=3 * ASKING_AT_ONCE)
            .map(|i| node(&format!("n{i}"), &[&format!("100.64.1.{i}")], true))
            .collect();
        let me = node("me", &["100.64.0.1"], true);
        let l = look_of(Kind::Tailscale, me, nodes, None);
        let asked = Mutex::new(HashMap::new());
        let look = |asked_for: Duration, limit: Duration| {
            let list = ask_now(&l, &[47811], &HashSet::new(), &mut lock(&asked), asked_for);
            let got = Mutex::new(HashSet::new());
            ask_all(&list, limit, &asked, &|n, _| {
                lock(&got).insert(n.host.clone());
            });
            got.into_inner().unwrap()
        };
        let all: HashSet<String> = l.peers.iter().map(|n| n.host.clone()).collect();
        for asked_for in [Duration::ZERO, ASKED_FOR] {
            lock(&asked).clear();
            let looks = [(); 3].map(|()| look(asked_for, Duration::ZERO));
            assert!(looks.iter().all(|g| g.len() == ASKING_AT_ONCE));
            let seen: HashSet<String> = looks.into_iter().flatten().collect();
            assert_eq!(seen, all, "each once in three looks");
        }
        let hour = Duration::from_secs(3600);
        assert!(look(ASKED_FOR, hour).is_empty(), "all asked lately");
        assert_eq!(look(Duration::ZERO, hour), all);
    }

    /// A machine is asked again at every look for a while after a member is new here, and one
    /// that leaves the farm starts nothing.
    #[test]
    fn a_new_member_is_looked_for_among_machines_asked_before() {
        let v = Vpn::default();
        let of = |keys: &[u8]| {
            keys.iter()
                .map(|k| [*k; 32])
                .collect::<HashSet<PublicKey>>()
        };
        let t = Instant::now();
        assert_eq!(v.asked_for(of(&[1]), t), Duration::ZERO);
        let t = t + NEW_FOR;
        assert_eq!(v.asked_for(of(&[1]), t), ASKED_FOR);
        assert_eq!(v.asked_for(of(&[1, 2]), t), Duration::ZERO);
        assert_eq!(v.asked_for(of(&[1, 2]), t + LOOK_EVERY), Duration::ZERO);
        let t = t + NEW_FOR;
        assert_eq!(v.asked_for(of(&[1, 2]), t), ASKED_FOR);
        assert_eq!(v.asked_for(of(&[2]), t), ASKED_FOR);
    }

    /// This machine on Tailscale (a utun the command names), a WireGuard tunnel no command
    /// lists, ZeroTier (its interface named by its command), and NetBird with no interface
    /// address seen here.
    fn world() -> (Vec<IfAddr>, Vec<Look>) {
        let ifs = vec![
            addr("en0", "192.168.1.9", 24),
            addr("utun4", "100.80.1.2", 32),
            addr("utun4", "fd7a:115c:a1e0::5", 128),
            addr("utun4", "fe80::1", 64),
            addr("utun7", "10.8.0.2", 24),
            addr("feth2183", "172.23.0.9", 16),
            addr("lo0", "127.0.0.1", 8),
        ];
        let mut ts = node("desk", &["100.80.1.2", "fd7a:115c:a1e0::5"], true);
        ts.name = Some("desk.example.ts.net".into());
        let mut nb = node("desk", &["100.75.0.2"], true);
        nb.name = Some("desk.netbird.cloud".into());
        let zt = Node {
            name: None,
            ..node("a09acf02337b057b", &["172.23.0.9"], true)
        };
        let looks = vec![
            look_of(Kind::Tailscale, ts, vec![], None),
            look_of(Kind::NetBird, nb, vec![], None),
            look_of(Kind::ZeroTier, zt, vec![], Some("feth2183")),
        ];
        (ifs, looks)
    }

    #[test]
    fn the_vpns_this_machine_is_on_are_named_by_their_commands_else_their_interfaces() {
        let (ifs, looks) = world();
        let on: Vec<String> = on_vpns(&ifs, &looks).iter().map(On::text).collect();
        assert_eq!(
            on,
            vec![
                "Tailscale (utun4: 100.80.1.2, fd7a:115c:a1e0::5)",
                "vpn (utun7: 10.8.0.2)",
                "ZeroTier (feth2183: 172.23.0.9)",
                "NetBird (100.75.0.2)",
            ]
        );
        // With no command, the interfaces alone: Tailscale's IPv6 range names it.
        let on: Vec<String> = on_vpns(&ifs, &[]).iter().map(On::text).collect();
        assert_eq!(
            on,
            vec![
                "Tailscale (utun4: 100.80.1.2, fd7a:115c:a1e0::5)",
                "vpn (utun7: 10.8.0.2)",
                "ZeroTier (feth2183: 172.23.0.9)",
            ]
        );
        assert!(on_vpns(&ifs[..1], &[]).is_empty());
    }

    #[test]
    fn own_endpoints_are_every_vpn_address_and_the_first_name() {
        let (ifs, looks) = world();
        let e = own_endpoints(&ifs, &looks);
        assert_eq!(
            e.addrs,
            vec![
                ip("100.80.1.2"),
                ip("fd7a:115c:a1e0::5"),
                ip("10.8.0.2"),
                ip("172.23.0.9"),
                ip("100.75.0.2"),
            ]
        );
        assert_eq!(e.name.as_deref(), Some("desk.example.ts.net"));
        assert_eq!(
            own_endpoints(&ifs, &looks[1..]).name.as_deref(),
            Some("desk.netbird.cloud")
        );
        assert!(own_endpoints(&ifs[..1], &[]).is_empty());
    }
}
