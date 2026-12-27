//! The mmrc machines on this machine's networks: announcing this one, recognizing the members
//! of its farm by their tags (and learning where they are), the question whether a network is
//! private, and joining a farm on a private network without a code.
//!
//! A network marked private counts as private for this machine only while it is on it and
//! either it is stationary (no battery) and has been on that network before, or another
//! member it saw there before (or an admin that marked it) is connected over that network's
//! subnet now. Only then does it answer a stranger's question about its farm, or admit a
//! stranger on that network as a worker.

use crate::daemon::state::State;
use crate::farm::join::{Admitted, admitted, send_end, take};
use crate::farm::members::{FarmId, How, Role};
use crate::net::identity::{PublicKey, fingerprint, hex, long_code};
use crate::net::netid::{self, Network};
use crate::net::netif::IfAddr;
use crate::net::tls::{self, Admit, Intent, ServerStream};
use crate::remote::discovery::{self, Announcement, Discovery, Instance, Seen};
use crate::remote::proto::{PEER_MAX_DECODED, PEER_MAX_FRAME};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Instances kept at most (the oldest go).
const KEPT: usize = 64;
/// How long a question to another machine may take.
const ASK_TIME: Duration = Duration::from_secs(5);
/// How long the whole exchange of a question may take once connected ([`tls::shut_after`]).
const ASK_WHOLE: Duration = Duration::from_secs(15);
/// Largest answer to a question (any machine nearby may answer).
const ANSWER_MAX: usize = 64 << 10;
/// How often the announcement is checked against the farm, and how long the networks are
/// trusted before they are read again.
const TICK: Duration = Duration::from_secs(1);
const NETWORKS_FOR: Duration = Duration::from_secs(30);

/// The machines seen nearby, and this machine's announcement.
#[derive(Default)]
pub struct Nearby {
    found: Mutex<BTreeMap<String, (Instant, Instance)>>,
    /// Instances being identified now or waiting for it, and the threads that do.
    identifying: Mutex<Identifying>,
    /// The offers last found, and when.
    offers: Mutex<Option<(Instant, Vec<Offer>)>>,
    discovery: Mutex<Option<Arc<Discovery>>>,
    /// Whether this machine should be announced (it serves peers).
    wanted: std::sync::atomic::AtomicBool,
    networks: Mutex<Option<(Instant, Vec<Network>)>>,
}

#[derive(Default)]
struct Identifying {
    names: BTreeSet<String>,
    waiting: std::collections::VecDeque<Instance>,
    threads: usize,
}

/// Machines asked who they are at once: anyone on the network can announce any number.
const ASKED_AT_ONCE: usize = 16;
/// Addresses of one instance tried at most: anyone on the network can announce any addresses, and
/// one where nothing answers takes [`ASK_TIME`].
const ADDRS_TRIED: usize = 32;
/// How long looking for offers goes on asking further machines.
const OFFERS_TIME: Duration = Duration::from_secs(15);
/// How long the offers found are good for a join: the time to choose one.
const OFFERS_KEPT: Duration = Duration::from_secs(120);

impl std::fmt::Debug for Nearby {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nearby").finish()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A farm that offers to take this machine: an admin of it on a network it counts private.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// The farm's id (12 hex digits).
    pub farm: String,
    /// Its members' names.
    pub names: Vec<String>,
    /// The admin that answered, `name (fp)`, and where.
    pub admin: String,
    pub admin_key: PublicKey,
    pub addr: SocketAddr,
    /// The network's id.
    pub network: String,
}

impl Offer {
    /// `the farm of a, b (key 7f3a12c4d5e6f708) is on this network`.
    pub fn line(&self) -> String {
        format!(
            "the farm of {} (key {}) is on this network",
            self.names.join(", "),
            long_code(&self.admin_key)
        )
    }

    /// The question whether to join it, saying what that lets others do here: anyone on the
    /// network can offer a farm, by any names.
    pub fn question(&self) -> String {
        format!(
            "{}.\nJoined, its admins can install programs on this machine and its machines run \
             compiles here. The names are only what it says: mmrc farm members on one of its \
             machines shows the key.\nJoin it? [y/N] ",
            self.line()
        )
    }

    /// Whether `answer` to [`Offer::question`] is a yes.
    pub fn accepted(answer: &str) -> bool {
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}

/// An answer to [`Intent::Ask`].
#[derive(Serialize, Deserialize, Debug)]
pub(crate) enum AskReply {
    /// The asker is a member.
    Member,
    /// The farm, for a stranger on a network this admin counts private.
    Farm {
        farm: FarmId,
        names: Vec<String>,
        network: String,
    },
}

/// The networks this machine is on (read again at most every 30 s).
pub fn networks(state: &State) -> Vec<Network> {
    if let Some(n) = state.opts.hooks.networks() {
        return n;
    }
    let mut g = lock(&state.nearby.networks);
    if let Some((at, n)) = g.as_ref()
        && at.elapsed() < NETWORKS_FOR
    {
        return n.clone();
    }
    let n = netid::networks();
    *g = Some((Instant::now(), n.clone()));
    n
}

/// Read the networks again at the next ask (an address changed).
pub fn networks_changed(state: &State) {
    *lock(&state.nearby.networks) = None;
}

fn stationary(state: &State) -> bool {
    state
        .opts
        .hooks
        .stationary()
        .unwrap_or_else(netid::stationary)
}

/// The members connected now, with the address each one's control session is on: another one it
/// was reached at since may be on another network.
fn connected_members(state: &State) -> Vec<(PublicKey, SocketAddr)> {
    let m = &state.membership;
    state
        .peers
        .sessions()
        .iter()
        .filter_map(|h| {
            let key = m.key_of_node(&h.node())?;
            Some((key, h.at()?))
        })
        .collect()
}

/// The network toward `ip` if it counts as private for this machine now.
pub fn private_toward(state: &State, ip: IpAddr) -> Option<Network> {
    if crate::net::vpn::in_range(ip) {
        return None;
    }
    let nets = networks(state);
    let n = netid::toward(&nets, ip)?.clone();
    if n.never_private.is_some() {
        return None;
    }
    let view = state.membership.view();
    if view.networks.get(&n.id) != Some(&true) {
        return None;
    }
    let local = state.membership.local();
    if stationary(state) && local.networks_seen.contains(&n.id) {
        return Some(n);
    }
    let seen = local.seen_on.get(&n.id);
    let me = state.membership.key();
    let vouched = connected_members(state).into_iter().any(|(key, addr)| {
        key != me
            && n.holds(addr.ip())
            && (seen.is_some_and(|s| s.contains(&hex(&key)))
                || (view.network_by.get(&n.id) == Some(&key) && view.is_admin(&key)))
    });
    vouched.then_some(n)
}

/// Whether a stranger (not a member) at `ip` may ask or join: this machine is an admin and
/// the network toward it counts as private.
pub fn admit_stranger(state: &State, ip: IpAddr) -> Admit {
    if state.membership.view().is_admin(&state.membership.key())
        && private_toward(state, ip).is_some()
    {
        Admit::Yes
    } else {
        Admit::No("this machine has nothing to say to you".into())
    }
}

/// Answer [`Intent::Ask`] from `key` at `from`.
pub fn serve_ask(state: &State, mut s: ServerStream, key: PublicKey, from: SocketAddr) {
    let reply = if state.membership.view().is_member(&key) {
        AskReply::Member
    } else {
        let Some(n) = private_toward(state, from.ip()) else {
            return;
        };
        let view = state.membership.view();
        AskReply::Farm {
            farm: state.membership.farm_id(),
            names: view.members.values().map(|m| m.label()).collect(),
            network: n.id,
        }
    };
    if let Err(e) = timeouts(&s.sock).and_then(|()| crate::protocol::write_frame(&mut s, &reply)) {
        tracing::debug!("question from {from}: {e}");
    }
}

/// Serve [`Intent::PrivateJoin`] from `key` at `from`: admit it as a worker if the network
/// toward it counts as private here.
pub fn serve_private_join(state: &State, mut s: ServerStream, key: PublicKey, from: SocketAddr) {
    let res = timeouts(&s.sock).and_then(|()| {
        if !state.joins.allow(from.ip()) {
            return send_end(
                &mut s,
                Admitted::Refused("too many join attempts from this address: wait a minute".into()),
            );
        }
        let view = state.membership.view();
        if view.is_member(&key) {
            return send_end(&mut s, admitted(state));
        }
        if let Some(why) = view.kept_out(&key) {
            return send_end(&mut s, Admitted::Refused(why));
        }
        let Some(n) = private_toward(state, from.ip()) else {
            return send_end(
                &mut s,
                Admitted::Refused("this network is not private for that farm".into()),
            );
        };
        crate::farm::join::admit(
            state,
            &mut s,
            key,
            from,
            Role::Worker,
            How::PrivateNetwork(n.id),
        )
    });
    if let Err(e) = res {
        tracing::debug!("private-network join from {from}: {e}");
    }
}

fn timeouts(sock: &std::net::TcpStream) -> io::Result<()> {
    sock.set_read_timeout(Some(ASK_TIME))?;
    sock.set_write_timeout(Some(ASK_TIME))
}

/// Ask the machine at `addr`: its key and answer.
pub(crate) fn ask(state: &State, addr: SocketAddr) -> io::Result<(PublicKey, AskReply)> {
    ask_within(state, addr, ASK_WHOLE)
}

/// [`ask`], the connection shut once the exchange took `whole`.
fn ask_within(
    state: &State,
    addr: SocketAddr,
    whole: Duration,
) -> io::Result<(PublicKey, AskReply)> {
    let me = state.membership.identity();
    let tcp = tcp_to(addr, &crate::net::netif::addresses())?;
    let _end = tls::shut_after(&tcp, whole)?;
    let (mut s, key) = tls::connect_over(tcp, me, Intent::Ask, ASK_TIME)?;
    timeouts(&s.sock)?;
    let reply = tls::read_small(&mut s, ANSWER_MAX)?;
    Ok((key, reply))
}

/// A TCP connection to `addr` for an ask: an IPv4 link-local address through each direct
/// interface here that has one in turn (another interface may hold 169.254 addresses too),
/// any other address, or one no direct interface here reaches, as routed.
fn tcp_to(addr: SocketAddr, ifs: &[IfAddr]) -> io::Result<std::net::TcpStream> {
    let via: Vec<u32> = match addr.ip() {
        IpAddr::V4(v4) if v4.is_link_local() => {
            crate::remote::transport::dial_targets(&[addr], ifs)
                .into_iter()
                .filter_map(|(_, i)| i)
                .collect()
        }
        _ => Vec::new(),
    };
    let mut last = None;
    for i in via {
        match crate::net::direct::tcp_via(addr, i, ASK_TIME) {
            Ok(t) => return Ok(t),
            Err(e) => last = Some(e),
        }
    }
    match last {
        Some(e) => Err(e),
        None => std::net::TcpStream::connect_timeout(&addr, ASK_TIME),
    }
}

/// The addresses of `inst` worth trying, IPv4 first. An IPv6 link-local address is tried on
/// each of this machine's direct interfaces (`ifs`), with that interface's scope; with none,
/// it is not tried. At most [`ADDRS_TRIED`].
fn candidates(inst: &Instance, ifs: &[IfAddr]) -> Vec<SocketAddr> {
    let mut v: Vec<SocketAddr> = Vec::new();
    for a in &inst.addrs {
        match a.ip() {
            IpAddr::V6(v6) if (v6.segments()[0] & 0xffc0) == 0xfe80 => {
                let on = crate::remote::transport::dial_targets(&[*a], ifs);
                v.extend(on.into_iter().map(|(t, _)| t));
            }
            _ => v.push(*a),
        }
    }
    v.sort_by_key(|a| !a.is_ipv4());
    v.truncate(ADDRS_TRIED);
    v
}

/// Learn which member `inst` (carrying this farm's tag) is, and where.
fn identify(state: &State, inst: &Instance) {
    for addr in candidates(inst, &crate::net::netif::addresses()) {
        match ask(state, addr) {
            Ok((key, AskReply::Member)) => {
                let m = &state.membership;
                let new = key != m.key()
                    && m.view().is_member(&key)
                    && if crate::net::netif::is_link_local(addr.ip()) {
                        m.heard_direct(&key, addr)
                    } else {
                        m.heard(&key, &[addr])
                    };
                if new {
                    tracing::info!("found {} at {addr}", m.name_of(&key).unwrap_or_default());
                    state.peers.nudge();
                } else {
                    state.peers.refound(&key);
                }
                return;
            }
            Ok((_, AskReply::Farm { .. })) => return,
            Err(e) => tracing::debug!("asking {addr}: {e}"),
        }
    }
}

/// Take what the browse thread saw.
pub fn seen(state: &Arc<State>, seen: Seen) {
    let n = &state.nearby;
    match seen {
        Seen::Gone(name) => {
            lock(&n.found).remove(&name);
        }
        Seen::Found(inst) => {
            let ours = state
                .membership
                .secret()
                .is_some_and(|s| inst.ann.tagged_with(&s.key));
            {
                let mut f = lock(&n.found);
                if f.len() >= KEPT && !f.contains_key(&inst.name) {
                    let oldest = f
                        .iter()
                        .min_by_key(|(_, (at, _))| *at)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        f.remove(&k);
                    }
                }
                f.insert(inst.name.clone(), (Instant::now(), inst.clone()));
            }
            if ours {
                identify_later(state, inst);
            }
        }
    }
}

/// Identify `inst` on one of at most [`ASKED_AT_ONCE`] threads, once at a time.
fn identify_later(state: &Arc<State>, inst: Instance) {
    let mut g = lock(&state.nearby.identifying);
    if g.names.len() >= KEPT || !g.names.insert(inst.name.clone()) {
        return;
    }
    g.waiting.push_back(inst);
    if g.threads >= ASKED_AT_ONCE {
        return;
    }
    g.threads += 1;
    drop(g);
    let st = state.clone();
    let spawned = std::thread::Builder::new()
        .name("mmrc-identify".into())
        .spawn(move || {
            loop {
                let mut g = lock(&st.nearby.identifying);
                let Some(inst) = g.waiting.pop_front() else {
                    g.threads -= 1;
                    return;
                };
                drop(g);
                identify(&st, &inst);
                lock(&st.nearby.identifying).names.remove(&inst.name);
            }
        });
    if spawned.is_err() {
        let mut g = lock(&state.nearby.identifying);
        g.threads -= 1;
        if g.threads == 0 {
            g.names.clear();
            g.waiting.clear();
        }
    }
}

/// The instances seen of other farms. An untagged instance listening where a member was
/// reached, or where one tagged with this farm's key listens (a machine's announcement from
/// before it joined, still listed), is that member's, not a stranger's.
fn strangers(state: &State) -> Vec<Instance> {
    let m = &state.membership;
    let key = m.secret().map(|s| s.key);
    let mut members: std::collections::HashSet<SocketAddr> = m
        .view()
        .members
        .keys()
        .flat_map(|k| m.addresses_of(k))
        .collect();
    let found = lock(&state.nearby.found);
    let ours = |i: &Instance| key.is_some_and(|k| i.ann.tagged_with(&k));
    members.extend(
        found
            .values()
            .filter(|(_, i)| ours(i))
            .flat_map(|(_, i)| i.addrs.iter().copied()),
    );
    found
        .values()
        .filter(|(_, i)| !ours(i) && !i.addrs.iter().any(|a| members.contains(a)))
        .map(|(_, i)| i.clone())
        .collect()
}

/// The farms nearby that offer to take this machine (asked now, [`ASKED_AT_ONCE`] at a time,
/// for [`OFFERS_TIME`] and the time an answer takes).
pub fn offers(state: &State) -> Vec<Offer> {
    // On its own again, a farm's founder has a new farm with the id of the one it left.
    let own = (state.membership.has_others()).then(|| state.membership.farm_id());
    let ifs = crate::net::netif::addresses();
    let until = Instant::now() + OFFERS_TIME;
    let waiting = Mutex::new(strangers(state).into_iter().enumerate());
    let found: Mutex<BTreeMap<usize, Offer>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..ASKED_AT_ONCE {
            s.spawn(|| {
                loop {
                    let next = lock(&waiting).next();
                    let Some((i, inst)) = next.filter(|_| Instant::now() < until) else {
                        return;
                    };
                    if let Some(o) = offer_of(state, &inst, own.as_ref(), &ifs, until) {
                        lock(&found).insert(i, o);
                    }
                }
            });
        }
    });
    let mut out: Vec<Offer> = Vec::new();
    for o in found.into_inner().unwrap_or_default().into_values() {
        if !out.iter().any(|x| x.farm == o.farm) {
            out.push(o);
        }
    }
    *lock(&state.nearby.offers) = Some((Instant::now(), out.clone()));
    out
}

/// What `inst` offers this machine, which is in farm `own` (`None`: on its own), asked at its
/// addresses in turn while it is not `until` yet.
fn offer_of(
    state: &State,
    inst: &Instance,
    own: Option<&FarmId>,
    ifs: &[IfAddr],
    until: Instant,
) -> Option<Offer> {
    for addr in candidates(inst, ifs) {
        if Instant::now() >= until {
            return None;
        }
        let (key, reply) = match ask(state, addr) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("asking {addr}: {e}");
                continue;
            }
        };
        let AskReply::Farm {
            farm,
            names,
            network,
        } = reply
        else {
            return None;
        };
        // A stranger's words: none of them starts a line of its own in the question.
        let plain = |t: &String| -> String { t.chars().filter(|c| !c.is_control()).collect() };
        let names: Vec<String> = names.iter().map(plain).collect();
        let admin = names
            .iter()
            .find(|n| n.contains(&fingerprint(&key)))
            .cloned()
            .unwrap_or_else(|| fingerprint(&key));
        return (own != Some(&farm)).then(|| Offer {
            farm: hex(&farm[..6]),
            names: names
                .iter()
                .map(|n| n.split(" (").next().unwrap_or(n).to_string())
                .collect(),
            admin,
            admin_key: key,
            addr,
            network: plain(&network),
        });
    }
    None
}

/// Join the farm nearby with id `farm` (or the only one offering, when `None`) as a worker.
pub fn join_private(state: &State, farm: Option<&str>) -> Result<String, String> {
    let fits = |o: &&Offer| farm.is_none_or(|f| o.farm.starts_with(&f.to_ascii_lowercase()));
    // The ones just shown to whoever chose, else asked now.
    let shown = lock(&state.nearby.offers)
        .take()
        .filter(|(at, list)| at.elapsed() < OFFERS_KEPT && list.iter().filter(fits).count() == 1)
        .map(|(_, list)| list);
    let offers = shown.unwrap_or_else(|| offers(state));
    let pick: Vec<&Offer> = offers.iter().filter(fits).collect();
    let o = match pick.as_slice() {
        [o] => *o,
        [] if farm.is_some() => return Err("that farm does not offer to take this machine".into()),
        [] => return Err(NO_OFFER.into()),
        many => {
            return Err(format!(
                "{} farms offer to take this machine: {}. Choose one with --farm <id>",
                many.len(),
                many.iter()
                    .map(|o| format!("{} ({})", o.line(), o.farm))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    };
    let me = state.membership.identity();
    let (mut s, server, _end) = crate::farm::join::dial(o.addr, me, Intent::PrivateJoin, ASK_TIME)
        .map_err(|e| format!("{}: {e}", o.addr))?;
    if server != o.admin_key {
        return Err(format!("{} answered with another key", o.addr));
    }
    s.sock
        .set_read_timeout(Some(Duration::from_secs(30)))
        .and_then(|()| s.sock.set_write_timeout(Some(Duration::from_secs(30))))
        .map_err(|e| e.to_string())?;
    let end: Admitted =
        crate::protocol::read_frame_bounded(&mut s, PEER_MAX_FRAME, PEER_MAX_DECODED)
            .map_err(|e| format!("{}: {e}", o.addr))?;
    match end {
        Admitted::Records(records, secret) => {
            if hex(&records.farm[..6]) != o.farm {
                return Err("the machine that answered sent another farm".into());
            }
            take(state, *records, secret, server, o.addr)
        }
        Admitted::Refused(why) => Err(why),
    }
}

/// What `farm join` says when no farm offers.
pub const NO_OFFER: &str = "no farm on this network offers to take this machine: on a machine of \
     the farm, mark this network private (mmrc farm network private), or run mmrc farm invite \
     there and mmrc farm join <code> here";

/// The lines `status`, `doctor` and `farm status` show about the machines nearby: on an
/// admin, the question for each unknown network with a stranger on it; a hint on a fresh
/// machine; and each private-network join not yet acknowledged.
pub fn notes(state: &State) -> Vec<crate::protocol::FarmNote> {
    use crate::protocol::FarmNote;
    let mut out = Vec::new();
    let view = state.membership.view();
    let nets = networks(state);
    let mut per_net: BTreeMap<String, (Network, usize)> = BTreeMap::new();
    let strangers = strangers(state);
    for inst in &strangers {
        let Some(n) = inst.addrs.iter().find_map(|a| netid::toward(&nets, a.ip())) else {
            continue;
        };
        if n.never_private.is_some() || view.networks.contains_key(&n.id) {
            continue;
        }
        per_net.entry(n.id.clone()).or_insert((n.clone(), 0)).1 += 1;
    }
    // Only an admin can answer the network question ([`mark`]): a worker isn't asked.
    let admin = view.is_admin(&state.membership.key());
    for (n, count) in per_net.values().filter(|_| admin) {
        out.push(FarmNote::NewNetwork {
            id: n.id.clone(),
            label: n.label(),
            machines: *count,
        });
    }
    if !state.membership.has_others() && !strangers.is_empty() {
        out.push(FarmNote::OtherFarm {
            machines: strangers.len(),
        });
    }
    let acked = state.membership.local().acked;
    let me = state.membership.key();
    for m in view.members.values() {
        if let Some(How::PrivateNetwork(id)) = &m.how
            && m.key != me
            && !acked.contains(&hex(&m.key))
        {
            out.push(FarmNote::PrivateJoin {
                member: fingerprint(&m.key),
                label: m.label(),
                network: id.clone(),
            });
        }
    }
    out
}

/// Note the networks this machine is on and the members connected over each that counts as
/// private.
fn note_networks(state: &State) {
    let view = state.membership.view();
    let nets = networks(state);
    let members = connected_members(state);
    for n in &nets {
        if n.never_private.is_some() || view.networks.get(&n.id) != Some(&true) {
            continue;
        }
        if private_toward(state, n.addr).is_none()
            && !(stationary(state) && view.network_by.get(&n.id) == Some(&state.membership.key()))
        {
            continue;
        }
        state.membership.on_network(&n.id);
        for (key, addr) in &members {
            if n.holds(addr.ip()) {
                state.membership.reached_on(key, &n.id);
            }
        }
    }
}

/// Announce this machine as the farm now says, if it should be announced.
fn refresh(state: &State) {
    let Some(d) = lock(&state.nearby.discovery).clone() else {
        return;
    };
    let wanted = state
        .nearby
        .wanted
        .load(std::sync::atomic::Ordering::Relaxed);
    let Some(secret) = state.membership.secret().filter(|_| wanted) else {
        let _ = d.announce(None);
        return;
    };
    let fresh = !state.membership.has_others();
    let inviting = state.joins.inviting();
    let protocol = crate::remote::proto::PEER_PROTOCOL;
    if let Some(cur) = d.current()
        && cur.fresh == fresh
        && cur.inviting == inviting
        && cur.protocol == protocol
        && cur.tagged_with(&secret.key)
    {
        return;
    }
    if let Err(e) = d.announce(Some(Announcement::new(
        protocol,
        fresh,
        inviting,
        &secret.key,
    ))) {
        tracing::warn!("announcing this machine: {e}");
    }
}

/// Announces this machine while [`crate::remote::peers::Peers`] says so; dropping it withdraws
/// the announcement and stops browsing.
struct Announcer(Weak<State>);

impl crate::remote::peers::Announce for Announcer {
    fn announce(&self, on: bool) {
        if let Some(st) = self.0.upgrade() {
            st.nearby
                .wanted
                .store(on, std::sync::atomic::Ordering::Relaxed);
            refresh(&st);
        }
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        if let Some(st) = self.0.upgrade() {
            let d = lock(&st.nearby.discovery).take();
            drop(d);
        }
    }
}

/// Start browsing and announcing for `state`, whose farm listener is on `port`; `test_dir`
/// fakes Bonjour with a shared directory. Logged if it can't start.
pub fn start(state: &Arc<State>, port: u16, test_dir: Option<std::path::PathBuf>) {
    let weak = Arc::downgrade(state);
    let on_seen = Box::new(move |s| {
        if let Some(st) = weak.upgrade() {
            seen(&st, s);
        }
    });
    let d = match discovery::start(port, test_dir, on_seen) {
        Ok(d) => Arc::new(d),
        Err(e) => {
            tracing::warn!("Bonjour: {e}; machines nearby are not found");
            return;
        }
    };
    *lock(&state.nearby.discovery) = Some(d);
    state
        .peers
        .set_announcer(Box::new(Announcer(Arc::downgrade(state))));
    let weak = Arc::downgrade(state);
    let _ = std::thread::Builder::new()
        .name("mmrc-nearby".into())
        .spawn(move || {
            let mut noted: Option<Instant> = None;
            loop {
                std::thread::sleep(TICK);
                let Some(st) = weak.upgrade() else { return };
                if lock(&st.nearby.discovery).is_none() {
                    return;
                }
                refresh(&st);
                if noted.is_none_or(|t| t.elapsed() >= NETWORKS_FOR) {
                    note_networks(&st);
                    noted = Some(Instant::now());
                }
            }
        });
}

/// A network as `mmrc farm networks` lists it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct NetworkRow {
    pub id: String,
    /// `en0 (gateway 1a:2b:…)` and the subnet, when this machine is on it.
    pub here: Option<String>,
    pub subnet: Option<String>,
    /// `private`, `not private`, `undecided`, or `never private: <why>`.
    pub state: String,
    /// It counts as private for this machine now.
    pub private_now: bool,
}

/// The networks this machine is on and the ones the farm decided.
pub fn network_rows(state: &State) -> Vec<NetworkRow> {
    let view = state.membership.view();
    let decided = |id: &str| match view.networks.get(id) {
        Some(true) => "private".to_string(),
        Some(false) => "not private".to_string(),
        None => "undecided".to_string(),
    };
    let mut rows: Vec<NetworkRow> = Vec::new();
    for n in networks(state) {
        if rows.iter().any(|r| r.id == n.id) {
            continue;
        }
        rows.push(NetworkRow {
            id: n.id.clone(),
            here: Some(n.label()),
            subnet: Some(n.subnet()),
            state: match &n.never_private {
                Some(why) => format!("never private: {why}"),
                None => decided(&n.id),
            },
            private_now: private_toward(state, n.addr).is_some(),
        });
    }
    for id in view.networks.keys() {
        if !rows.iter().any(|r| &r.id == id) {
            rows.push(NetworkRow {
                id: id.clone(),
                here: None,
                subnet: None,
                state: decided(id),
                private_now: false,
            });
        }
    }
    rows
}

/// Mark network `id` (else the one network this machine is on that can be private, or the
/// one of them with a question pending) private or not.
pub fn mark(state: &State, private: bool, id: Option<&str>) -> Result<String, String> {
    if !state.membership.view().is_admin(&state.membership.key()) {
        return Err("only an admin of the farm can mark networks".into());
    }
    let nets = networks(state);
    let id = match id {
        Some(id) => {
            let id = id.to_ascii_lowercase();
            let known: BTreeSet<String> = (network_rows(state).into_iter().map(|r| r.id))
                .chain(state.membership.local().networks_seen)
                .collect();
            let hits: Vec<&String> = (known.iter())
                .filter(|k| **k == id || (id.len() >= 4 && k.starts_with(&id)))
                .collect();
            let id = match hits.as_slice() {
                [k] => (*k).clone(),
                _ if known.contains(&id) => id,
                [] => {
                    return Err(format!(
                        "this farm knows no network {id}: mmrc farm networks lists them"
                    ));
                }
                _ => {
                    return Err(format!(
                        "several networks' ids start with {id}: give more of it"
                    ));
                }
            };
            if private
                && let Some(n) = nets.iter().find(|n| n.id == id)
                && let Some(why) = &n.never_private
            {
                return Err(format!("network {id} can never be private: {why}"));
            }
            id
        }
        None => {
            // One network reached over two interfaces (cable and Wi-Fi) is one.
            let mut open: Vec<&Network> = Vec::new();
            for n in nets.iter().filter(|n| n.never_private.is_none()) {
                if !open.iter().any(|o| o.id == n.id) {
                    open.push(n);
                }
            }
            let asked: Vec<&Network> = open
                .iter()
                .copied()
                .filter(|n| {
                    !state.membership.view().networks.contains_key(&n.id)
                        && strangers(state)
                            .iter()
                            .any(|i| i.addrs.iter().any(|a| n.holds(a.ip())))
                })
                .collect();
            match (open.as_slice(), asked.as_slice()) {
                ([], _) => {
                    return Err(no_network(cfg!(windows)).into());
                }
                ([n], _) | (_, [n]) => n.id.clone(),
                (many, _) => {
                    return Err(format!(
                        "this machine is on {} networks: choose one with --id: {}",
                        many.len(),
                        many.iter()
                            .map(|n| format!("{} {}", n.id, n.label()))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
            }
        }
    };
    state.membership.add(crate::farm::members::Body::Network {
        id: id.clone(),
        private,
    })?;
    if private {
        state.membership.on_network(&id);
    }
    Ok(format!(
        "network {id} is {}",
        if private {
            "private: a new machine there can join this farm at setup without a code"
        } else {
            "not private: machines there join only with a code"
        }
    ))
}

/// Why this machine (`windows`: a Windows one) has no network to mark.
fn no_network(windows: bool) -> &'static str {
    if windows {
        "a Windows machine cannot tell its network from others: mark it on a macOS or Linux admin \
         of the farm, or here with --id (mmrc farm networks lists the ones known)"
    } else {
        "this machine is on no network that can be private (one with a gateway of its own, not a \
         tunnel)"
    }
}

/// Acknowledge every private-network join. Returns how many.
pub fn ack(state: &State) -> usize {
    let view = state.membership.view();
    let me = state.membership.key();
    let joined: Vec<String> = view
        .members
        .values()
        .filter(|m| m.key != me && matches!(m.how, Some(How::PrivateNetwork(_))))
        .map(|m| hex(&m.key))
        .collect();
    let before = state.membership.local().acked;
    let n = joined.iter().filter(|k| !before.contains(*k)).count();
    state.membership.set_local(|l| l.acked.extend(joined));
    n
}

/// Where the machines nearby with a join code open listen.
pub fn inviting(state: &State) -> Vec<SocketAddr> {
    let ifs = crate::net::netif::addresses();
    lock(&state.nearby.found)
        .values()
        .filter(|(_, i)| i.ann.inviting)
        .flat_map(|(_, i)| candidates(i, &ifs))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joining gives a farm's admins this machine: asked with the key, and only a yes is one.
    #[test]
    fn a_farm_nearby_is_joined_on_a_yes_only() {
        let o = Offer {
            farm: "0a1b2c3d4e5f".into(),
            names: vec!["alpha".into()],
            admin: "alpha".into(),
            admin_key: [7; 32],
            addr: "192.0.2.1:47811".parse().unwrap(),
            network: "n1".into(),
        };
        let q = o.question();
        // Not the short code: another key with the same one is made in minutes.
        assert!(q.contains(&format!("(key {})", long_code(&[7; 32]))), "{q}");
        assert!(q.contains("admins can install programs"), "{q}");
        assert!(q.ends_with("[y/N] "), "{q}");
        for (answer, yes) in [
            ("y\n", true),
            ("Yes", true),
            ("\n", false),
            ("", false),
            ("n", false),
        ] {
            assert_eq!(Offer::accepted(answer), yes, "{answer:?}");
        }
    }

    /// Windows, which can't tell networks apart, says so.
    #[test]
    fn no_network_to_mark_says_why() {
        assert!(no_network(false).contains("on no network that can be private"));
        let t = no_network(true);
        assert!(t.contains("macOS or Linux") && t.contains("--id"), "{t}");
    }

    /// An ask to a 169.254 address goes through the direct interface holding one, never out
    /// another port; any other address is dialed as routed.
    #[test]
    fn link_local_asks_go_through_the_cable() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(tcp_to(l.local_addr().unwrap(), &[]).is_ok());
        let cable = IfAddr {
            name: "gone9".into(),
            addr: "169.254.1.2".parse().unwrap(),
            prefix: 16,
            loopback: false,
            direct: true,
            index: 999_999,
            vpn: None,
        };
        let e = tcp_to("169.254.7.8:9".parse().unwrap(), &[cable]).unwrap_err();
        assert_ne!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    }

    /// A machine that answers a question with more than any farm's answer is dropped, without
    /// reading it all.
    #[test]
    fn an_oversized_answer_is_refused() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let answer = |names: Vec<String>| {
            let (tcp, _) = l.accept().unwrap();
            let me = crate::net::identity::Identity::generate();
            let (mut s, _, _) = tls::accept(tcp, &me, ASK_TIME, &|_, _| Admit::Yes).unwrap();
            let reply = AskReply::Farm {
                farm: [7; 32],
                names,
                network: "n".into(),
            };
            let _ = crate::protocol::write_frame(&mut s, &reply);
        };
        std::thread::scope(|sc| {
            sc.spawn(|| answer(vec!["alpha (123456)".into()]));
            assert!(matches!(ask(&st, at), Ok((_, AskReply::Farm { .. }))));
        });
        std::thread::scope(|sc| {
            sc.spawn(|| answer(vec!["x".repeat(1000); 1000]));
            assert!(ask(&st, at).is_err());
        });
    }

    /// A founder that left its farm has one of its own with the same id: the farm it left is
    /// offered to it again all the same.
    #[test]
    fn a_founder_on_its_own_is_offered_the_farm_it_left() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = Arc::new(State::new(&paths, crate::config::Config::default(), opts));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let found = Seen::Found(Instance {
            name: "mmrc-1".into(),
            addrs: vec![addr],
            ann: Announcement::new(crate::remote::proto::PEER_PROTOCOL, false, false, &[1; 32]),
        });
        seen(&st, found);
        let farm = st.membership.farm_id();
        let asked = || {
            std::thread::scope(|sc| {
                sc.spawn(|| {
                    let (tcp, _) = l.accept().unwrap();
                    let me = crate::net::identity::Identity::generate();
                    let (mut s, _, _) =
                        tls::accept(tcp, &me, ASK_TIME, &|_, _| Admit::Yes).unwrap();
                    let reply = AskReply::Farm {
                        farm,
                        names: vec!["alpha (123456)".into()],
                        network: "n".into(),
                    };
                    let _ = crate::protocol::write_frame(&mut s, &reply);
                });
                offers(&st).len()
            })
        };
        assert_eq!(asked(), 1);
        // With others in it, it is the farm this machine is in.
        let other = crate::farm::members::Body::Member {
            key: [7; 32],
            role: Role::Worker,
            how: How::Code,
        };
        st.membership.add(other).unwrap();
        assert_eq!(asked(), 0);
    }

    /// A network that can never be private is not marked so by the start of its id either.
    #[test]
    fn a_network_never_private_is_not_marked_by_a_short_id() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let vm = Network {
            id: "0a1b2c3d4e5f".into(),
            iface: "en5".into(),
            addr: "10.0.2.15".parse().unwrap(),
            prefix: 24,
            gateway: "52:54:00:12:34:56".into(),
            never_private: Some("its gateway is a virtual machine's network".into()),
        };
        *lock(&st.nearby.networks) = Some((Instant::now(), vec![vm]));
        for id in ["0a1b2c3d4e5f", "0a1b"] {
            let e = mark(&st, true, Some(id)).unwrap_err();
            assert!(e.contains("can never be private"), "{e}");
        }
        assert!(st.membership.view().networks.is_empty());
        assert!(mark(&st, false, Some("0a1b")).is_ok());
    }

    /// A machine on one network by cable and by Wi-Fi is on one network: marked without `--id`.
    #[test]
    fn a_network_reached_over_two_interfaces_is_one() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let net = |id: &str, iface: &str, addr: &str| Network {
            id: id.into(),
            iface: iface.into(),
            addr: addr.parse().unwrap(),
            prefix: 24,
            gateway: "1a:2b:3c:4d:5e:6f".into(),
            never_private: None,
        };
        let mut nets = vec![
            net("0a1b2c3d4e5f", "en0", "192.168.1.20"),
            net("0a1b2c3d4e5f", "en7", "192.168.1.21"),
        ];
        let on = |n: &Vec<Network>| *lock(&st.nearby.networks) = Some((Instant::now(), n.clone()));
        on(&nets);
        mark(&st, true, None).unwrap();
        assert_eq!(
            st.membership.view().networks.get("0a1b2c3d4e5f"),
            Some(&true)
        );
        nets.push(net("112233445566", "en8", "10.0.0.5"));
        on(&nets);
        let e = mark(&st, true, None).unwrap_err();
        assert!(e.contains("on 2 networks"), "{e}");
    }

    /// A machine that answers a byte at a time, each in time, ends no later than the whole
    /// exchange may take.
    #[test]
    fn an_answer_a_byte_at_a_time_ends() {
        use std::io::Write;
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let (mut tcp, _) = l.accept().unwrap();
                // A TLS record of 16 KB that is never whole.
                let _ = tcp.write_all(&[0x16, 3, 3, 0x40, 0]);
                for _ in 0..400 {
                    if tcp.write_all(&[2]).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let began = Instant::now();
            assert!(ask_within(&st, at, Duration::from_millis(500)).is_err());
            let took = began.elapsed();
            assert!(
                took >= Duration::from_millis(400),
                "it was still answering: {took:?}"
            );
            assert!(took < Duration::from_secs(10), "{took:?}");
        });
    }

    /// What a stranger calls its machines can't look like lines of the question.
    #[test]
    fn a_strangers_names_are_one_line() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let inst = Instance {
            name: "mmrc-1".into(),
            addrs: vec![l.local_addr().unwrap()],
            ann: Announcement::new(crate::remote::proto::PEER_PROTOCOL, false, false, &[1; 32]),
        };
        let me = crate::net::identity::Identity::generate();
        let offer = std::thread::scope(|sc| {
            sc.spawn(|| {
                let (tcp, _) = l.accept().unwrap();
                let (mut s, _, _) = tls::accept(tcp, &me, ASK_TIME, &|_, _| Admit::Yes).unwrap();
                let reply = AskReply::Farm {
                    farm: [7; 32],
                    names: vec![format!("al\npha ({})", fingerprint(&me.public()))],
                    network: "n\n".into(),
                };
                let _ = crate::protocol::write_frame(&mut s, &reply);
            });
            let until = Instant::now() + OFFERS_TIME;
            offer_of(&st, &inst, None, &[], until).unwrap()
        });
        assert_eq!(offer.names, ["alpha"]);
        assert!(
            !offer.admin.contains('\n') && offer.network == "n",
            "{offer:?}"
        );
    }

    /// Any number of announcements that carry this farm's tag (anyone nearby can copy one) are
    /// asked who they are a few at a time.
    #[test]
    fn copied_announcements_are_asked_a_few_at_a_time() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = Arc::new(State::new(&paths, crate::config::Config::default(), opts));
        st.membership.rotate_secret();
        let key = st.membership.secret().unwrap().key;
        // Takes connections and never answers.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        for i in 0..KEPT {
            let ann = Announcement::new(crate::remote::proto::PEER_PROTOCOL, false, false, &key);
            let name = format!("mmrc-{i}");
            seen(
                &st,
                Seen::Found(Instance {
                    name,
                    addrs: vec![addr],
                    ann,
                }),
            );
        }
        l.set_nonblocking(true).unwrap();
        let (mut open, began) = (Vec::new(), Instant::now());
        while began.elapsed() < Duration::from_secs(2) {
            match l.accept() {
                Ok((s, _)) => open.push(s),
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(!open.is_empty());
        assert!(open.len() <= ASKED_AT_ONCE, "{} at once", open.len());
    }

    #[test]
    fn link_local_addresses_are_tried_on_each_direct_interface() {
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let i = |name: &str, addr: &str, prefix, direct, index| IfAddr {
            name: name.into(),
            addr: addr.parse().unwrap(),
            prefix,
            loopback: false,
            direct,
            index,
            vpn: None,
        };
        let inst = Instance {
            name: "mmrc-1".into(),
            addrs: vec![
                at("[fe80::2]:47811"),
                at("169.254.7.8:47811"),
                at("192.168.1.9:47811"),
            ],
            ann: Announcement::new(crate::remote::proto::PEER_PROTOCOL, false, false, &[1; 32]),
        };
        let lan = vec![
            i("en0", "192.168.1.20", 24, false, 4),
            i("en0", "fe80::a", 64, false, 4),
        ];
        assert_eq!(
            candidates(&inst, &lan),
            vec![at("169.254.7.8:47811"), at("192.168.1.9:47811")]
        );
        // Announced with more addresses than any machine has, it does not have them all tried.
        let mut many = inst.clone();
        let more = (1..=u16::MAX).map(|p| SocketAddr::new("192.168.1.9".parse().unwrap(), p));
        many.addrs.extend(more);
        assert_eq!(candidates(&many, &lan).len(), ADDRS_TRIED);
        let mut cabled = lan.clone();
        cabled.push(i("bridge0", "fe80::1", 64, true, 9));
        assert_eq!(
            candidates(&inst, &cabled),
            vec![
                at("169.254.7.8:47811"),
                at("192.168.1.9:47811"),
                at("[fe80::2%9]:47811"),
            ]
        );
    }
}
