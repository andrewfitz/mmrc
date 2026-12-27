//! Connections to peer daemons.
//!
//! Each peer is reached through a [`Link`]: TLS 1.3 over TCP to one of the member's known
//! addresses, the identity of both sides proven inside the channel ([`crate::net::tls`]), the
//! member's key checked, and the connection bridged into a Unix socket pair
//! ([`crate::net::bridge`]). A member's addresses are tried in turn, those over a direct link
//! first ([`crate::net::direct`]), then those on this machine's
//! own networks, then its VPN addresses and VPN name, then the rest; each next
//! one starts when the one before fails or after [`STAGGER`], whichever is first, and the first
//! to prove the member wins. Addresses that failed lately go last until the network changes.
//! The peer protocol then runs over that socket exactly as over any daemon socket: the byte
//! hello, then frames. A supervisor thread per link keeps its state
//! (`Starting`, `Up`, `Down`) by connecting (a probe that ends after the identity proof) and
//! retries with a backoff; every session is a new connection.

use crate::Digest;
use crate::daemon::server::Options;
use crate::farm::membership::Reach;
use crate::hashcache::hex;
use crate::net::identity::{Identity, PublicKey, fingerprint};
use crate::net::netif::{IfAddr, is_link_local, same_subnet};
use crate::net::vpn::{Endpoints, Kind, Known, dialable, in_range};
use crate::net::{bridge, tls};
use crate::protocol::{
    Channel, ClientMsg, Hello, HelloReply, read_frame_bounded, read_hello_answer, write_frame,
    write_hello,
};
use crate::remote::paths::{self, PathKind, PathStats};
use crate::remote::proto::{
    NodeId, PEER_MAX_FRAME, PeerHello, PeerMsg, PeerReply, Purpose, Refusal, Welcome, Wire,
};
use crate::remote::xfer::{Frame, Incoming, Want};
use crate::store::Store;
use crate::sys::net::UnixStream;
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, SocketAddrV6, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

/// How long a dial waits on the addresses it is trying before it tries the next one too.
pub const STAGGER: Duration = Duration::from_millis(250);
/// The same for an address the member was heard over within [`paths::SILENT_FOR`]: slow to
/// answer, it is more likely that either machine is busy than that the way is gone.
pub const STAGGER_ALIVE: Duration = Duration::from_secs(1);
/// How often a dial connects again to an address that refused it while another of its
/// attempts is still under way ([`attempt`]).
pub const REFUSED_RETRY: Duration = Duration::from_millis(250);
/// How long the addresses on a local network have to answer before those of a VPN are tried,
/// which goes over that network too: on a busy Wi-Fi a VPN would win as often as not, and the
/// session would only move back.
pub const LOCAL_FIRST: Duration = Duration::from_secs(2);
/// How long a dial goes on after something refused this machine: it may be another farm's
/// machine that has an old address of the member now.
const AFTER_REFUSAL: Duration = Duration::from_secs(3);
/// How long an address that failed goes after the others (unless the network changes first).
const FAILED_FOR: Duration = Duration::from_secs(300);
/// An address another one beat in a dial is probed after each of these waits, until it answers
/// ([`Link::try_again`]).
const TRY_AGAIN: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(2),
    Duration::from_secs(20),
];
/// How often a dial's attempt still connecting looks whether the dial is over.
const CONNECT_LOOK: Duration = Duration::from_millis(50);

/// Why a connect failed, before it is described for the caller.
#[derive(Clone, Debug)]
enum Fail {
    /// The connection closed before the peer answered.
    Closed,
    Refused(Refusal),
    Io(io::ErrorKind, String),
}

impl Fail {
    fn io(e: io::Error) -> Fail {
        match e.kind() {
            io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe => Fail::Closed,
            k => Fail::Io(k, e.to_string()),
        }
    }

    fn into_error(self, name: &str) -> ConnectError {
        match self {
            Fail::Closed => ConnectError::Unavailable(format!(
                "{name} closed the connection before its daemon answered"
            )),
            Fail::Refused(r) => ConnectError::Refused(r),
            Fail::Io(k, m) => ConnectError::Io(io::Error::new(k, m)),
        }
    }
}

/// Why a peer session could not be opened.
#[derive(Debug)]
pub enum ConnectError {
    /// Nothing serves the peer now: no address answers, or no daemon behind it.
    Unavailable(String),
    /// The peer answered and refused.
    Refused(Refusal),
    Io(io::Error),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Unavailable(m) => f.write_str(m),
            ConnectError::Refused(r) => write!(f, "refused: {r}"),
            ConnectError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// A link's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkState {
    /// No connection has proven the member yet.
    Starting,
    /// The last connection proved the member.
    Up,
    /// No address answered as the member; retried after a backoff.
    Down { error: String },
}

/// How a link connects and retries.
#[derive(Clone, Debug)]
pub struct LinkOpts {
    /// One connection (TCP, TLS and the identity proof) must finish within this.
    pub ready: Duration,
    /// First wait before a retry; doubles per failure up to `backoff_max`.
    pub backoff: Duration,
    pub backoff_max: Duration,
    /// This machine's farm port, told to the member in each hello (0: not listening).
    pub port: Arc<AtomicU16>,
    /// This machine's VPN endpoints, told to the member in each hello, and what the VPNs'
    /// commands said of the machines on them.
    pub vpn: Arc<Known>,
    /// Where this machine's direct listeners may be reached, told to the member in each
    /// hello.
    pub direct: Arc<Mutex<Vec<SocketAddr>>>,
    /// The `metered` setting: whether this machine's end of a session is metered.
    pub metered: crate::remote::metered::Setting,
    /// The test hooks (a path's kind).
    pub hooks: crate::daemon::hooks::Hooks,
}

impl LinkOpts {
    pub fn from_options(o: &Options, port: Arc<AtomicU16>) -> LinkOpts {
        LinkOpts {
            ready: o.peer_connect,
            backoff: o.peer_backoff,
            backoff_max: o.peer_backoff_max,
            port,
            vpn: Arc::default(),
            direct: Arc::default(),
            metered: o.metered.clone(),
            hooks: o.hooks.clone(),
        }
    }

    /// These options, telling the member `vpn`'s endpoints in each hello.
    pub fn with_vpn(mut self, vpn: Arc<Known>) -> LinkOpts {
        self.vpn = vpn;
        self
    }

    /// These options, telling the member `direct` in each hello.
    pub fn with_direct(mut self, direct: Arc<Mutex<Vec<SocketAddr>>>) -> LinkOpts {
        self.direct = direct;
        self
    }
}

/// Where members may be reached.
pub trait Directory: Send + Sync {
    /// The addresses `key` may be reached at now, best first.
    fn addresses(&self, key: &PublicKey) -> Vec<SocketAddr>;
    /// `key` proved itself at `addr`.
    fn reached(&self, key: &PublicKey, addr: SocketAddr);
    /// Where `key` said it may be reached over a VPN.
    fn vpn(&self, key: &PublicKey) -> Reach {
        let _ = key;
        Reach::default()
    }
    /// `key` said, in its welcome, where it may be reached over a VPN (at farm port
    /// `port`).
    fn told(&self, key: &PublicKey, e: &Endpoints, port: u16) {
        let _ = (key, e, port);
    }
    /// Where `key` said its direct listeners may be reached.
    fn direct(&self, key: &PublicKey) -> Vec<SocketAddr> {
        let _ = key;
        Vec::new()
    }
    /// `key` said, in its welcome, where its direct listeners may be reached.
    fn told_direct(&self, key: &PublicKey, addrs: &[SocketAddr]) {
        let _ = (key, addrs);
    }
    /// The link-local addresses `key` proved itself at over a direct link.
    fn heard_direct(&self, key: &PublicKey) -> Vec<SocketAddr> {
        let _ = key;
        Vec::new()
    }
}

impl Directory for crate::farm::membership::Membership {
    fn addresses(&self, key: &PublicKey) -> Vec<SocketAddr> {
        self.addresses_of(key)
    }

    fn reached(&self, key: &PublicKey, addr: SocketAddr) {
        crate::farm::membership::Membership::reached(self, key, addr);
    }

    fn vpn(&self, key: &PublicKey) -> Reach {
        self.vpn_of(key)
    }

    fn told(&self, key: &PublicKey, e: &Endpoints, port: u16) {
        crate::farm::membership::Membership::told(self, key, e, port);
    }

    fn direct(&self, key: &PublicKey) -> Vec<SocketAddr> {
        self.direct_of(key)
    }

    fn told_direct(&self, key: &PublicKey, addrs: &[SocketAddr]) {
        crate::farm::membership::Membership::told_direct(self, key, addrs);
    }

    fn heard_direct(&self, key: &PublicKey) -> Vec<SocketAddr> {
        self.direct_heard_of(key)
    }
}

/// How this machine reaches an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// Over a direct link: on the subnet of one of this machine's direct interfaces.
    Direct,
    /// On the subnet of one of this machine's interfaces (not a VPN's).
    Local,
    /// Over a VPN.
    Vpn,
    /// Through a router: another network.
    Routed,
}

impl Route {
    /// The route to `addr`, given the member's VPN addresses `vpn` and this machine's
    /// interface addresses `ifs`: over a direct link; else over a VPN when the address is in a
    /// VPN's range, is one the member told as its VPN address, or is on the subnet of one of
    /// this machine's VPN interfaces; else on the local network when on the subnet of another
    /// interface; else routed.
    pub fn of(addr: SocketAddr, vpn: &[SocketAddr], ifs: &[IfAddr]) -> Route {
        let ip = addr.ip().to_canonical();
        let scope = match addr {
            SocketAddr::V6(a) if is_link_local(ip) => a.scope_id(),
            _ => 0,
        };
        let direct = ifs.iter().any(|i| {
            i.direct
                && !i.on_vpn()
                && same_subnet(i.addr, ip, i.prefix)
                && (scope == 0 || scope == i.index)
        });
        let on_vpn_subnet = || {
            ifs.iter()
                .any(|i| i.on_vpn() && i.reachable() && same_subnet(i.addr, ip, i.prefix))
        };
        if direct {
            Route::Direct
        } else if in_range(ip) || vpn.contains(&addr) || on_vpn_subnet() {
            Route::Vpn
        } else if ifs
            .iter()
            .any(|i| !i.on_vpn() && same_subnet(i.addr, ip, i.prefix))
        {
            Route::Local
        } else {
            Route::Routed
        }
    }

    /// `direct`, `local`, `vpn`, `routed`: the `link` of `status --json`.
    pub fn key(self) -> &'static str {
        match self {
            Route::Direct => "direct",
            Route::Local => "local",
            Route::Vpn => "vpn",
            Route::Routed => "routed",
        }
    }

    /// The link named by [`Route::key`] `key`, as `status` shows it: `direct (Thunderbolt/USB4)`,
    /// `local network`, `vpn`, `routed`.
    pub fn shown(key: &str) -> String {
        match key {
            "direct" => "direct (Thunderbolt/USB4)".into(),
            "local" => "local network".into(),
            other => other.into(),
        }
    }

    /// `direct`, `local network`, `vpn`, `routed`.
    pub fn word(self) -> &'static str {
        match self {
            Route::Direct => "direct",
            Route::Local => "local network",
            Route::Vpn => "vpn",
            Route::Routed => "routed",
        }
    }
}

/// Something a dial tries: an address, an address through the interface with that index
/// only, or a host name and port.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Addr(SocketAddr),
    Via(SocketAddr, u32),
    Name(String, u16),
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Addr(a) => write!(f, "{a}"),
            Target::Via(a, i) => write!(f, "{a} (interface {i})"),
            Target::Name(n, p) => write!(f, "{n}:{p}"),
        }
    }
}

/// What to dial for the direct addresses a member told (`advertised`), given this machine's
/// interface addresses `ifs`: an IPv6 link-local address once per direct interface here with
/// one (its scope that interface, whatever scope it came with); an IPv4 link-local address
/// through each direct interface here with one (its index paired with it); any other
/// through each direct interface here on its subnet. Addresses with no direct interface here
/// to reach them are left out.
pub fn dial_targets(advertised: &[SocketAddr], ifs: &[IfAddr]) -> Vec<(SocketAddr, Option<u32>)> {
    let mut out: Vec<(SocketAddr, Option<u32>)> = Vec::new();
    let mut push = |t: (SocketAddr, Option<u32>)| {
        if !out.contains(&t) {
            out.push(t);
        }
    };
    for a in advertised {
        let ip = a.ip().to_canonical();
        if !is_link_local(ip) {
            for i in ifs {
                if i.direct && i.index != 0 && i.prefix > 0 && same_subnet(i.addr, ip, i.prefix) {
                    push((SocketAddr::new(ip, a.port()), Some(i.index)));
                }
            }
            continue;
        }
        let mut seen: Vec<u32> = Vec::new();
        for i in ifs {
            let here = i.direct
                && i.index != 0
                && i.link_local()
                && i.addr.is_ipv6() == ip.is_ipv6()
                && !seen.contains(&i.index);
            if !here {
                continue;
            }
            seen.push(i.index);
            match ip {
                std::net::IpAddr::V6(v6) => {
                    push((SocketAddrV6::new(v6, a.port(), 0, i.index).into(), None));
                }
                std::net::IpAddr::V4(_) => push((SocketAddr::new(ip, a.port()), Some(i.index))),
            }
        }
    }
    out
}

/// The rank of address `a`, not one of the member's direct addresses, in a dial's order.
fn rank(a: SocketAddr, reach: &Reach, ifs: &[IfAddr]) -> u8 {
    match Route::of(a, &reach.addrs, ifs) {
        Route::Direct => 1,
        Route::Local => 2,
        Route::Vpn => 3,
        Route::Routed => 5,
    }
}

/// The order a dial tries, each target with its key (whether it failed lately, and its
/// rank): addresses that failed lately last; before that, the member's direct addresses
/// (`direct`, as [`dial_targets`] gives them), the link-local addresses it proved itself at
/// over a direct link (`heard`, likewise), any other address over a direct link, then the
/// addresses on this machine's networks, then the VPN addresses, the VPN name, and
/// the routed addresses; in each group as `direct`, `heard` then `addrs` have them (the last
/// good address first).
fn ranked(
    addrs: &[SocketAddr],
    direct: &[SocketAddr],
    heard: &[SocketAddr],
    reach: &Reach,
    ifs: &[IfAddr],
    failed: &dyn Fn(&SocketAddr) -> bool,
) -> Vec<((bool, u8), Target)> {
    let mut keyed: Vec<((bool, u8), Target)> = Vec::new();
    for (list, rank) in [(direct, 0), (heard, 1)] {
        for (a, via) in dial_targets(list, ifs) {
            let t = match via {
                Some(i) => Target::Via(a, i),
                None => Target::Addr(a),
            };
            if !keyed.iter().any(|(_, k)| *k == t) {
                keyed.push(((failed(&a), rank), t));
            }
        }
    }
    let mut all: Vec<SocketAddr> = Vec::new();
    for a in addrs.iter().chain(&reach.addrs) {
        let dialed = keyed
            .iter()
            .any(|(_, t)| matches!(t, Target::Addr(x) | Target::Via(x, _) if x == a));
        if !all.contains(a) && !dialed {
            all.push(*a);
        }
    }
    for a in all {
        keyed.push(((failed(&a), rank(a, reach, ifs)), Target::Addr(a)));
    }
    if let Some((n, p)) = &reach.name {
        keyed.push(((false, 4), Target::Name(n.clone(), *p)));
    }
    keyed.sort_by_key(|(k, _)| *k);
    keyed
}

/// [`ranked`]'s targets.
#[cfg(test)]
fn dial_order(
    addrs: &[SocketAddr],
    direct: &[SocketAddr],
    reach: &Reach,
    ifs: &[IfAddr],
    failed: &dyn Fn(&SocketAddr) -> bool,
) -> Vec<Target> {
    ranked(addrs, direct, &[], reach, ifs, failed)
        .into_iter()
        .map(|(_, t)| t)
        .collect()
}

/// What one try of a dial came to.
enum Tried {
    /// The member proved itself at this address, through one of this machine's direct
    /// interfaces if `true`.
    Proved(Box<tls::ClientStream>, SocketAddr, u32),
    /// What answered there refused this machine: the member, or another farm's machine that
    /// has the address now.
    Refused(String),
    /// Nothing there proved the member: why.
    Failed(String),
}

/// Of the addresses `found` a member's VPN name resolved to, those to dial: those of one
/// machine ([`dialable`]) not in `skip`.
fn name_targets(found: impl Iterator<Item = SocketAddr>, skip: &[SocketAddr]) -> Vec<SocketAddr> {
    found
        .filter(|a| dialable(a.ip()) && !skip.contains(a))
        .collect()
}

/// The attempts of one dial. Once it is [`Attempts::end`]ed (a member proved, its
/// deadline), an attempt still connecting stops at its next look, and the connections
/// still in their handshakes are shut down.
#[derive(Default)]
struct Attempts {
    over: AtomicBool,
    next: AtomicU64,
    /// The connections in their handshakes, by an id of their own.
    open: Mutex<Vec<(u64, std::net::TcpStream)>>,
    /// The attempts not ended yet and not waiting out a refusal, those not started yet
    /// included ([`Attempts::live`]).
    live: std::sync::atomic::AtomicI64,
}

impl Attempts {
    /// The attempts of a dial of `n` targets.
    fn of(n: usize) -> Attempts {
        let a = Attempts::default();
        a.live
            .store(i64::try_from(n).unwrap_or(i64::MAX), Ordering::SeqCst);
        a
    }

    fn over(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }

    /// Whether some attempt may still prove the member: one still connecting, in its
    /// handshake, or not started yet.
    fn live(&self) -> bool {
        self.live.load(Ordering::SeqCst) > 0
    }

    /// One attempt ended, or now waits out a refusal (`-1`), or connects again after one
    /// (`1`).
    fn count(&self, by: i64) {
        self.live.fetch_add(by, Ordering::SeqCst);
    }

    /// The dial is over: stop the attempts still running.
    fn end(&self) {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        self.over.store(true, Ordering::SeqCst);
        for (_, s) in open.drain(..) {
            crate::sys::net::end(&s);
        }
    }

    /// Note `tcp`, connected, to be shut down if the dial ends during its handshake: its id
    /// for [`Attempts::done`], or `None` if the dial is over already.
    fn hold(&self, tcp: &std::net::TcpStream) -> Option<u64> {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if self.over() {
            return None;
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        if let Ok(c) = tcp.try_clone() {
            open.push((id, c));
        }
        Some(id)
    }

    /// The handshake on connection `id` ended: it is no longer shut down with the dial.
    fn done(&self, id: u64) {
        let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        open.retain(|(i, _)| *i != id);
    }
}

/// Ends a dial's [`Attempts`] when dropped.
struct EndAttempts(Arc<Attempts>);

impl Drop for EndAttempts {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Counts an attempt among the [`Attempts::live`] ones until dropped, but while it waits out
/// a refusal.
struct Live<'a> {
    attempts: &'a Attempts,
    counted: bool,
}

impl Live<'_> {
    fn set(&mut self, counted: bool) {
        if counted != self.counted {
            self.attempts.count(if counted { 1 } else { -1 });
            self.counted = counted;
        }
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// A TCP connection to `a` ([`tcp_to`]). A refusal means the host is up and nothing listens
/// there yet (its daemon restarting): while another attempt of the dial may still prove the
/// member, `a` is connected to again every [`REFUSED_RETRY`] until `deadline`; once none
/// may, the refusal is the answer.
fn tcp_refused_again(
    a: SocketAddr,
    via: Option<u32>,
    deadline: Instant,
    attempts: &Attempts,
    live: &mut Live<'_>,
) -> io::Result<(std::net::TcpStream, u32)> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match tcp_to(a, via, left, &|| attempts.over()) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                live.set(false);
                let until = Instant::now() + REFUSED_RETRY;
                while Instant::now() < until.min(deadline) && attempts.live() && !attempts.over() {
                    std::thread::sleep(CONNECT_LOOK.min(REFUSED_RETRY));
                }
                if !attempts.live() || attempts.over() || Instant::now() >= deadline {
                    return Err(e);
                }
            }
            r => {
                live.set(true);
                return r;
            }
        }
    }
}

/// Try `t` until `deadline` as `me` for `intent`, wanting member `want` (a name: each VPN
/// address it resolves to that is not in `skip`), unless `attempts` ends first. Failed
/// addresses are noted in `shared`. Each of a name's addresses has its share of the time to
/// connect, and the first that refuses goes after the others. The last one, if it refuses, is
/// tried again while another attempt may still prove the member ([`tcp_refused_again`]).
#[allow(clippy::too_many_arguments)]
fn attempt(
    t: &Target,
    me: &Identity,
    intent: tls::Intent,
    deadline: Instant,
    want: &PublicKey,
    skip: &[SocketAddr],
    shared: &Shared,
    attempts: &Attempts,
) -> Tried {
    let mut live = Live {
        attempts,
        counted: true,
    };
    let (addrs, via): (Vec<SocketAddr>, Option<u32>) = match t {
        Target::Addr(a) => (vec![*a], None),
        Target::Via(a, i) => (vec![*a], Some(*i)),
        Target::Name(n, p) => match resolve(n, *p) {
            Ok(found) => (name_targets(found.into_iter(), skip), None),
            Err(e) => return Tried::Failed(format!("{t}: {e}")),
        },
    };
    let mut last = format!("{t}: no address");
    let mut refused = None;
    let mut addrs = VecDeque::from(addrs);
    let mut later = None;
    while let Some(a) = addrs.pop_front().or_else(|| later.take()) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || attempts.over() {
            break;
        }
        // Only the member's answer refuses: a TCP connection or interface binding this machine
        // was not allowed to make is a failed address.
        let others = addrs.len() + usize::from(later.is_some());
        let tcp = if others == 0 {
            tcp_refused_again(a, via, deadline, attempts, &mut live)
        } else {
            let share = left / (others as u32 + 1);
            tcp_to(a, via, share, &|| attempts.over())
        };
        if others > 0
            && let Err(e) = &tcp
            && e.kind() == io::ErrorKind::ConnectionRefused
        {
            last = format!("{a}: {e}");
            later.get_or_insert(a);
            continue;
        }
        let cable = tcp.as_ref().map_or(0, |(_, c)| *c);
        let tls = tcp.and_then(|(tcp, _)| {
            let held = attempts.hold(&tcp).ok_or_else(over)?;
            let r = tls::connect_over(tcp, me, intent, left);
            attempts.done(held);
            Ok(r)
        });
        match tls {
            Ok(Ok((s, key))) if key == *want => return Tried::Proved(Box::new(s), a, cable),
            Ok(Ok(_)) => last = format!("{a} is another machine"),
            // Whoever holds that address now refuses: the member may answer at another.
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                refused.get_or_insert(e.to_string());
            }
            Ok(Err(e)) | Err(e) => last = format!("{a}: {e}"),
        }
        if attempts.over() {
            break;
        }
        shared.lock().fail(a, Instant::now(), true);
    }
    refused.map_or(Tried::Failed(last), Tried::Refused)
}

/// The addresses the system resolves `name` to, at `port`.
fn resolve(name: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    #[cfg(test)]
    if let Some((_, to)) = (NAMED_HERE.lock().unwrap().iter()).find(|(n, _)| n == name) {
        return Ok(to.clone());
    }
    Ok((name, port).to_socket_addrs()?.collect())
}

/// Names that resolve to these addresses (tests).
#[cfg(test)]
static NAMED_HERE: Mutex<Vec<(String, Vec<SocketAddr>)>> = Mutex::new(Vec::new());

/// An attempt cut short: its dial is over.
fn over() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "the dial is over")
}

/// Addresses a TCP connection to is refused here as if by this machine's system (tests).
#[cfg(test)]
static DENIED_HERE: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

/// A TCP connection to `a`, through the interface with index `via` only if given, within
/// `left`; and whether it went through one of this machine's direct interfaces (the
/// interface given, or the scope of an IPv6 `a`).
fn tcp_to(
    a: SocketAddr,
    via: Option<u32>,
    left: Duration,
    stop: &dyn Fn() -> bool,
) -> io::Result<(std::net::TcpStream, u32)> {
    use socket2::{Domain, Protocol, Socket, Type};
    #[cfg(test)]
    if DENIED_HERE.lock().unwrap().contains(&a) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let s = Socket::new(Domain::for_address(a), Type::STREAM, Some(Protocol::TCP))?;
    let index = match (via, a) {
        (Some(i), _) => {
            crate::net::direct::bind_socket(&s, a.is_ipv6(), i)?;
            i
        }
        (None, SocketAddr::V6(v6)) => v6.scope_id(),
        (None, _) => 0,
    };
    let tcp = connect_until(s, a, left, stop)?;
    if index == 0 {
        return Ok((tcp, 0));
    }
    let cable = if crate::net::direct::is_direct(index) {
        index
    } else {
        0
    };
    Ok((tcp, cable))
}

/// Socket `s` connected to `a` within `left`, looking every [`CONNECT_LOOK`] whether `stop`
/// says to give up (`Interrupted`).
fn connect_until(
    s: socket2::Socket,
    a: SocketAddr,
    left: Duration,
    stop: &dyn Fn() -> bool,
) -> io::Result<std::net::TcpStream> {
    use crate::sys::net;
    let deadline = Instant::now() + left;
    s.set_nonblocking(true)?;
    match s.connect(&a.into()) {
        Ok(()) => {}
        Err(e) if net::connect_pending(&e) => loop {
            if stop() {
                return Err(over());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connection timed out",
                ));
            }
            let wait = (deadline - now).min(CONNECT_LOOK);
            let mut fd = [net::entry(net::raw(&s), net::POLLOUT)];
            let ms = wait.as_millis().clamp(1, 1000) as i32;
            let n = match net::poll(&mut fd, ms) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n > 0 {
                if let Some(e) = s.take_error()? {
                    return Err(e);
                }
                s.peer_addr()?;
                break;
            }
        },
        Err(e) => return Err(e),
    }
    s.set_nonblocking(false)?;
    Ok(s.into())
}

/// A connection a dial made, the member proven.
pub struct Dialed {
    pub stream: tls::ClientStream,
    /// The member's address it reached.
    pub at: SocketAddr,
    /// The index of this machine's direct interface it went through (0: none).
    pub cable: u32,
}

impl Dialed {
    /// It went through one of this machine's direct interfaces.
    pub fn direct(&self) -> bool {
        self.cable != 0
    }
}

/// The member a link reaches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkTarget {
    pub key: PublicKey,
    /// Its name, for messages.
    pub name: String,
}

struct Inner {
    state: LinkState,
    stopping: bool,
    nudges: u64,
    downs: u64,
    last_down: Option<String>,
    /// The address that last proved the member.
    good: Option<SocketAddr>,
    /// This machine's end of the connection the link last came up with.
    local: Option<SocketAddr>,
    /// Addresses that failed, and when (forgotten when the network changes).
    failed: HashMap<SocketAddr, Instant>,
    /// Addresses that failed, each with the changes counted then (forgotten when it proves
    /// the member).
    doubted: HashMap<SocketAddr, Since>,
    /// What is known of each path (address) to the member.
    paths: HashMap<SocketAddr, PathStats>,
    /// Job sessions open, by id: the address each went to, and a handle to end it.
    jobs: HashMap<u64, (SocketAddr, UnixStream)>,
    next_job: u64,
    /// When the last job session was opened.
    last_job: Option<Instant>,
    /// A round of probes is running.
    probing: bool,
    /// The addresses being tried again ([`Link::try_again`]).
    retrying: HashSet<SocketAddr>,
    /// The addresses in `failed` that were only slower than another in a dial.
    beaten: HashSet<SocketAddr>,
    /// The address a session last left because another scored better, and when.
    left: Option<(SocketAddr, Instant)>,
    /// When its sessions moved.
    moves: paths::Moves,
    /// When a session last moved to another address on the same network ([`Beside::Near`]).
    near_moved: Option<Instant>,
}

/// A session goes to another address on the same network for its score at most this often: one
/// may be wired beside Wi-Fi, but the measures of addresses over one busy Wi-Fi differ by
/// chance, now for one and then for the other.
const NEAR_EVERY: Duration = Duration::from_secs(3600);

/// What another address of a member is to a session on one ([`Link::beside`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beside {
    /// No way that could do better: on the same tunnel, or over a VPN while the session is on
    /// a local network, which the VPN goes over too.
    Same,
    /// On the same local network, or both through routers: as up, as slow and as silent as the
    /// session's own, unless the member has another interface there (wired beside Wi-Fi).
    Near,
    /// Another way.
    Other,
}

/// The changes that could make a failed address work, counted at some moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Since {
    /// The link's nudges: any network change.
    nudges: u64,
    /// Changes of this machine's direct interfaces ([`crate::net::direct::changes`]).
    direct: u64,
}

impl Inner {
    fn new() -> Inner {
        Inner {
            state: LinkState::Starting,
            stopping: false,
            nudges: 0,
            downs: 0,
            last_down: None,
            good: None,
            local: None,
            failed: HashMap::new(),
            doubted: HashMap::new(),
            paths: HashMap::new(),
            jobs: HashMap::new(),
            next_job: 0,
            last_job: None,
            probing: false,
            retrying: HashSet::new(),
            beaten: HashSet::new(),
            left: None,
            moves: paths::Moves::default(),
            near_moved: None,
        }
    }

    /// The changes counted now.
    fn since(&self) -> Since {
        Since {
            nudges: self.nudges,
            direct: crate::net::direct::changes(),
        }
    }

    /// Address `a` failed at `at`: it goes last in dials (from `at` if `again`, else from
    /// when it last failed, if it still counts), and is doubted from now on.
    fn fail(&mut self, a: SocketAddr, at: Instant, again: bool) {
        if again {
            self.failed.insert(a, at);
            self.beaten.remove(&a);
        } else {
            self.failed.entry(a).or_insert(at);
        }
        let now = self.since();
        self.doubted
            .retain(|_, s| s.nudges == now.nudges || s.direct == now.direct);
        self.doubted.insert(a, now);
    }
}

/// The rank of the best target of `ranked` worth ending a working session for: one that has
/// not failed lately, and has not failed since the last change that could make it work
/// (`doubted`, against the changes counted `now`): for a target over a direct link, a change
/// of this machine's direct interfaces; for any other, any network change.
fn best_rank(
    ranked: &[((bool, u8), Target)],
    doubted: &HashMap<SocketAddr, Since>,
    now: Since,
) -> Option<u8> {
    let doubt = |rank: u8, t: &Target| {
        let a = match t {
            Target::Addr(a) | Target::Via(a, _) => a,
            Target::Name(..) => return false,
        };
        doubted.get(a).is_some_and(|s| {
            if rank <= 1 {
                s.direct == now.direct
            } else {
                s.nudges == now.nudges
            }
        })
    };
    ranked
        .iter()
        .find(|((failed, rank), t)| !failed && !doubt(*rank, t))
        .map(|(k, _)| k.1)
}

struct Shared {
    inner: Mutex<Inner>,
    cv: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn set(&self, s: LinkState) {
        let mut g = self.lock();
        if let LinkState::Down { error } = &s {
            g.downs += 1;
            g.last_down = Some(error.clone());
        }
        g.state = s;
        drop(g);
        self.cv.notify_all();
    }
}

/// Keep `link`'s idle job sessions alive while it wants them ([`Warm`]): every
/// [`KEEP_EVERY`], an `Alive` on each one idle that long (one that fails goes), then dial what
/// is missing. Once they are no longer wanted, close them.
fn keep_warm(link: &std::sync::Weak<Link>, node: NodeId, timeout: Duration) {
    loop {
        std::thread::sleep(KEEP_EVERY);
        let Some(l) = link.upgrade() else {
            return;
        };
        let (due, dropped) = {
            let mut w = l.warm();
            if !w.wanted() || l.shared.lock().stopping {
                w.keeping = false;
                w.idle.clear();
                return;
            }
            let (due, fresh): (Vec<_>, _) = (std::mem::take(&mut w.idle).into_iter())
                .partition(|(_, at)| at.elapsed() >= KEEP_EVERY);
            w.idle = fresh;
            // More than the link keeps by now: those kept alive longest ago go.
            let over = (due.len() + w.idle.len()).saturating_sub(w.target());
            (due.into_iter().skip(over).collect::<Vec<_>>(), w.dropped)
        };
        let alive = PeerMsg::Alive {
            summary: None,
            relayed: None,
            metered: false,
            building: false,
            seq: 0,
            held_us: 0,
        };
        let kept: Vec<(Session, Instant)> = (due.into_iter())
            .filter_map(|(mut s, _)| s.send(&alive).ok().map(|()| (s, Instant::now())))
            .collect();
        {
            let mut w = l.warm();
            if w.dropped == dropped {
                w.idle.extend(kept);
            }
        }
        l.warm_cv.notify_all();
        l.fill_warm(node, timeout);
    }
}

/// A supervised way to reach one member.
pub struct Link {
    /// Itself, for the threads it starts.
    this: std::sync::Weak<Link>,
    target: LinkTarget,
    me: Identity,
    dir: Arc<dyn Directory>,
    opts: LinkOpts,
    shared: Arc<Shared>,
    /// This machine's interface addresses now.
    ifs: fn() -> Vec<IfAddr>,
    /// Job sessions opened ahead of the jobs that will take them.
    warm: Mutex<Warm>,
    /// Signalled when a dial for `warm` ends.
    warm_cv: Condvar,
}

/// Job sessions a link keeps open and welcomed, idle, for the next jobs: as many as the most
/// jobs in flight to the member at once lately (at least [`WARM_JOB_SESSIONS`], at most
/// [`WARM_MAX`]), dialed at once while jobs went to the member in the last [`WARM_FOR`]. Each is
/// taken within [`WARM_IDLE`] of its welcome (the peer gives up on one that sends no job for
/// its silence limit), except on a link whose sessions take [`SLOW_DIAL`] or more to open:
/// there an `Alive` every [`KEEP_EVERY`] keeps them, for [`WARM_FOR_SLOW`]. On such a link, some
/// are also opened before any job asks ([`Link::open_ahead`]), and a job that finds none idle
/// takes one being dialed.
#[derive(Default)]
struct Warm {
    /// Each with when it was welcomed or last kept alive.
    idle: Vec<(Session, Instant)>,
    /// Sessions being dialed for it.
    dialing: usize,
    /// When a job last asked for a session.
    asked: Option<Instant>,
    /// Held by each job session handed out: their count is the jobs in flight.
    flight: Arc<()>,
    /// The most jobs in flight at once lately, and since when.
    peak: (usize, Option<Instant>),
    /// The time the last session took to open.
    dial: Option<Duration>,
    /// A thread keeps the idle sessions alive.
    keeping: bool,
    /// When a dial for it last failed.
    failed: Option<Instant>,
    /// How many are kept ready whether or not a job asked, and until when.
    ahead: Option<(usize, Instant)>,
    /// Jobs waiting for one being dialed.
    waiting: usize,
    /// How often the sessions opened ahead were dropped ([`Link::drop_ahead`]).
    dropped: u64,
}

impl Warm {
    /// Whether sessions take [`SLOW_DIAL`] or more to open.
    fn slow(&self) -> bool {
        self.dial.is_some_and(|d| d >= SLOW_DIAL)
    }

    /// How long after a job asked sessions are kept ready.
    fn warm_for(&self) -> Duration {
        if self.slow() { WARM_FOR_SLOW } else { WARM_FOR }
    }

    /// Whether a job asked for a session lately.
    fn asked_lately(&self) -> bool {
        self.asked.is_some_and(|t| t.elapsed() < self.warm_for())
    }

    /// The sessions kept ready now whether or not a job asked: none on a link that is not slow.
    fn ahead(&self) -> usize {
        (self.ahead)
            .filter(|(_, until)| self.slow() && Instant::now() < *until)
            .map_or(0, |(n, _)| n)
    }

    /// Whether sessions are kept ready now.
    fn wanted(&self) -> bool {
        self.asked_lately() || self.ahead() > 0
    }

    /// The idle sessions to keep ready.
    fn target(&self) -> usize {
        let asked = match self.asked_lately() {
            true => self.peak.0.clamp(WARM_JOB_SESSIONS, WARM_MAX),
            false => 0,
        };
        asked.max(self.ahead())
    }

    /// The sessions idle or being dialed that no job waits for.
    fn free(&self) -> usize {
        (self.idle.len() + self.dialing).saturating_sub(self.waiting)
    }

    /// Jobs in flight now.
    fn in_flight(&self) -> usize {
        Arc::strong_count(&self.flight) - 1
    }
}

/// The fewest idle job sessions a link keeps for the next jobs.
pub const WARM_JOB_SESSIONS: usize = 2;
/// The most idle job sessions a link keeps for the next jobs.
pub const WARM_MAX: usize = 16;
/// An idle job session welcomed (or kept alive) longer ago than this is closed rather than
/// taken.
pub const WARM_IDLE: Duration = Duration::from_secs(10);
/// Job sessions are kept ready while a job asked for one this recently.
pub const WARM_FOR: Duration = Duration::from_secs(30);
/// On a slow link ([`SLOW_DIAL`]), job sessions are kept ready while a job asked for one this
/// recently.
pub const WARM_FOR_SLOW: Duration = Duration::from_secs(300);
/// A link whose sessions take this long or longer to open is slow.
pub const SLOW_DIAL: Duration = Duration::from_millis(50);
/// No job session is dialed ahead for this long after such a dial failed.
pub const WARM_RETRY: Duration = Duration::from_secs(2);
/// The most job sessions a slow link keeps ready before a job asks, once a build started.
pub const AHEAD_MAX_SESSIONS: usize = 8;
/// The job sessions a slow link opens as it comes up, no build having started.
pub const AHEAD_SESSIONS: usize = 4;
/// Job sessions opened before a job asked are closed when none did for this long.
pub const AHEAD_FOR: Duration = Duration::from_secs(60);
/// On a slow link, each idle job session gets an `Alive` this often.
pub const KEEP_EVERY: Duration = Duration::from_secs(4);

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("name", &self.target.name)
            .field("key", &fingerprint(&self.target.key))
            .field("state", &self.state())
            .finish()
    }
}

impl Link {
    /// Reach `target` as `me` at the addresses `dir` knows: a supervisor thread probes it and
    /// keeps the state.
    pub fn start(
        target: LinkTarget,
        me: Identity,
        dir: Arc<dyn Directory>,
        opts: LinkOpts,
    ) -> Arc<Link> {
        Link::start_on(target, me, dir, opts, crate::net::netif::addresses)
    }

    /// [`Link::start`], with `ifs` giving this machine's interface addresses.
    fn start_on(
        target: LinkTarget,
        me: Identity,
        dir: Arc<dyn Directory>,
        opts: LinkOpts,
        ifs: fn() -> Vec<IfAddr>,
    ) -> Arc<Link> {
        let link = Arc::new_cyclic(|this| Link {
            this: this.clone(),
            target,
            me,
            dir,
            opts,
            shared: Arc::new(Shared {
                inner: Mutex::new(Inner::new()),
                cv: Condvar::new(),
            }),
            ifs,
            warm: Mutex::default(),
            warm_cv: Condvar::new(),
        });
        let l = Arc::downgrade(&link);
        if let Err(e) = std::thread::Builder::new()
            .name("mmrc-link".into())
            .spawn(move || supervise(l))
        {
            link.shared.set(LinkState::Down {
                error: format!("starting the link's supervisor: {e}"),
            });
        }
        link
    }

    pub fn target(&self) -> &LinkTarget {
        &self.target
    }

    /// The node id this machine says hello as (its key's).
    pub fn node(&self) -> NodeId {
        crate::net::identity::node_of(&self.me.public())
    }

    pub fn state(&self) -> LinkState {
        self.shared.lock().state.clone()
    }

    /// How many times the link has gone `Down`, and the last `Down`'s error.
    pub fn last_down(&self) -> Option<(u64, String)> {
        let g = self.shared.lock();
        g.last_down.clone().map(|e| (g.downs, e))
    }

    /// The address that last proved the member.
    pub fn address(&self) -> Option<SocketAddr> {
        self.shared.lock().good
    }

    /// Block until the state is not `from` (returned), `timeout` passes, or the link is
    /// nudged. `None` once the link is stopped.
    pub fn wait_change(&self, from: &LinkState, timeout: Option<Duration>) -> Option<LinkState> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut g = self.shared.lock();
        let nudges = g.nudges;
        loop {
            if g.stopping {
                return None;
            }
            if g.state != *from || g.nudges != nudges {
                return Some(g.state.clone());
            }
            g = match deadline {
                None => self.shared.cv.wait(g).unwrap_or_else(|p| p.into_inner()),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return Some(g.state.clone());
                    }
                    self.shared
                        .cv
                        .wait_timeout(g, d - now)
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                }
            };
        }
    }

    /// Stop: no more connects, the supervisor exits, waiters return.
    pub fn stop(&self) {
        self.shared.lock().stopping = true;
        self.shared.cv.notify_all();
        self.warm().idle.clear();
    }

    fn warm(&self) -> MutexGuard<'_, Warm> {
        self.warm.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A `Purpose::Job` session as node `node`: the oldest idle one opened ahead ([`Warm`]) if
    /// there is one, else on a slow link one being dialed for it, else one opened now within
    /// `timeout` ([`Link::connect`]). Either way the link then opens sessions for the next jobs
    /// in the background.
    pub fn connect_job(
        self: &Arc<Self>,
        node: NodeId,
        timeout: Duration,
    ) -> Result<Session, ConnectError> {
        let (taken, waits, flight) = {
            let mut w = self.warm();
            let now = Instant::now();
            w.asked = Some(now);
            let flying = w.in_flight() + 1;
            if flying >= w.peak.0 || w.peak.1.is_none_or(|t| t.elapsed() >= w.warm_for()) {
                w.peak = (flying, Some(now));
            }
            w.idle.retain(|(s, at)| {
                at.elapsed() < WARM_IDLE
                    && s.at()
                        .is_none_or(|a| !self.degraded(a) || !self.alternative(a))
            });
            // Those that jobs wait for already are theirs.
            let taken = (w.idle.len() > w.waiting).then(|| w.idle.remove(0));
            let waits = w.slow() && taken.is_none() && w.free() > 0;
            w.waiting += usize::from(waits);
            (taken, waits, w.flight.clone())
        };
        self.fill_warm(node, timeout);
        let taken = match waits {
            true => self.wait_warm(timeout),
            false => taken,
        };
        let mut s = match taken {
            Some((s, _)) => s,
            None => {
                let t = Instant::now();
                let (s, _) = self.connect(Purpose::Job, node, timeout)?;
                self.warm().dial = Some(t.elapsed());
                s
            }
        };
        s._flight = Some(flight);
        Ok(s)
    }

    /// A job session being dialed ahead, once it is open: this job is counted as waiting for it
    /// (`Warm::waiting`), and no longer is on return. `None` when its dial failed, or takes over
    /// twice as long as the last did.
    fn wait_warm(&self, timeout: Duration) -> Option<(Session, Instant)> {
        let mut w = self.warm();
        let until = Instant::now() + w.dial.map_or(timeout, |d| timeout.min(d * 2));
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let ended = left.is_zero() || w.idle.len() + w.dialing < w.waiting;
            if ended || !w.idle.is_empty() {
                w.waiting -= 1;
                return (!w.idle.is_empty()).then(|| w.idle.remove(0));
            }
            w = (self.warm_cv.wait_timeout(w, left))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// Keep `n` job sessions ready for the next `keep` (as node `node`, each opened within
    /// `timeout`), though no job asked for one: only while the link is up and slow
    /// ([`SLOW_DIAL`]), and neither end of the way to the member is metered.
    pub fn open_ahead(self: &Arc<Self>, node: NodeId, n: usize, keep: Duration, timeout: Duration) {
        if self.state() != LinkState::Up || !self.slow() || self.way_metered() {
            return;
        }
        {
            let mut w = self.warm();
            w.ahead = Some((n.max(w.ahead()), Instant::now() + keep));
        }
        self.fill_warm(node, timeout);
    }

    /// Whether the way that last proved the member is metered at either end, as far as this
    /// machine knows.
    fn way_metered(&self) -> bool {
        let (at, local) = {
            let g = self.shared.lock();
            let Some(at) = g.good else { return false };
            (at, g.local)
        };
        self.path_metered(at) || (self.opts.metered).here(Some(self.route(at)), local, Some(at))
    }

    /// Whether sessions to the member take [`SLOW_DIAL`] or more to open, as the last one did.
    pub fn slow(&self) -> bool {
        self.warm().slow()
    }

    /// Idle job sessions ready for the next jobs now.
    pub fn warm_sessions(&self) -> usize {
        let mut w = self.warm();
        w.idle.retain(|(_, at)| at.elapsed() < WARM_IDLE);
        w.idle.len()
    }

    /// Dial job sessions, each on a thread of its own, until the link keeps as many idle as
    /// it should ([`Warm`]), while jobs ask for them and the link is up; on a slow link, start
    /// the thread that keeps them alive.
    fn fill_warm(self: &Arc<Self>, node: NodeId, timeout: Duration) {
        let (dials, keep) = {
            let mut w = self.warm();
            let failed = w.failed.is_some_and(|t| t.elapsed() < WARM_RETRY);
            if !w.wanted() || failed || self.shared.lock().stopping {
                return;
            }
            let dials = (w.target()).saturating_sub(w.free());
            w.dialing += dials;
            let keep = w.slow() && !w.keeping;
            w.keeping |= keep;
            (dials, keep)
        };
        for _ in 0..dials {
            let link = Arc::downgrade(self);
            let spawned = std::thread::Builder::new()
                .name("mmrc-warm".into())
                .spawn(move || {
                    let Some(l) = link.upgrade() else {
                        return;
                    };
                    let t = Instant::now();
                    let dropped = l.warm().dropped;
                    let opened = l.connect(Purpose::Job, node, timeout);
                    let mut w = l.warm();
                    w.dialing -= 1;
                    match opened {
                        // Opened before the network changed, perhaps.
                        Ok(_) if w.dropped != dropped => {}
                        // The member's end is metered: none before a job asks.
                        Ok((s, _)) if s.metered() && !w.asked_lately() => w.ahead = None,
                        Ok((s, _)) => {
                            w.dial = Some(t.elapsed());
                            w.idle.push((s, Instant::now()));
                        }
                        Err(e) => {
                            w.failed = Some(Instant::now());
                            // It would refuse the next ones too: none before a job asks.
                            if matches!(e, ConnectError::Refused(_)) {
                                (w.asked, w.ahead) = (None, None);
                            }
                            tracing::debug!("{}: a job session ahead: {e}", l.target.name);
                        }
                    }
                    drop(w);
                    l.warm_cv.notify_all();
                });
            if spawned.is_err() {
                self.warm().dialing -= 1;
                self.warm_cv.notify_all();
            }
        }
        if keep {
            let link = Arc::downgrade(self);
            let spawned = std::thread::Builder::new()
                .name("mmrc-warm-keep".into())
                .spawn(move || keep_warm(&link, node, timeout));
            if spawned.is_err() {
                self.warm().keeping = false;
            }
        }
    }

    /// The network changed or new addresses are known: a retry waiting out its backoff
    /// happens now.
    pub fn nudge(&self) {
        let mut g = self.shared.lock();
        g.nudges += 1;
        g.failed.clear();
        g.beaten.clear();
        drop(g);
        self.shared.cv.notify_all();
    }

    /// The machine woke, or its network changed: [`Link::nudge`], and the job sessions opened
    /// ahead go: a job sent on one whose network is gone would wait out its silence limit.
    pub fn network_changed(&self) {
        self.drop_ahead();
        self.nudge();
    }

    /// Close the job sessions opened ahead, those being dialed or kept alive now included.
    pub fn drop_ahead(&self) {
        let gone = {
            let mut w = self.warm();
            w.dropped += 1;
            std::mem::take(&mut w.idle)
        };
        drop(gone);
    }

    pub fn nudges(&self) -> u64 {
        self.shared.lock().nudges
    }

    /// How this machine reaches the member at `addr`.
    pub fn route(&self, addr: SocketAddr) -> Route {
        Route::of(addr, &self.dir.vpn(&self.target.key).addrs, &(self.ifs)())
    }

    /// The VPN this machine reaches the member at `addr` over, by name where known, and for
    /// Tailscale whether it relays: `Tailscale`, `Tailscale, relayed by DERP`, `ZeroTier`,
    /// `vpn`. `None` unless the route there is a VPN.
    pub fn vpn_name(&self, addr: SocketAddr) -> Option<String> {
        if self.route(addr) != Route::Vpn {
            return None;
        }
        let ip = addr.ip();
        let kind = crate::net::vpn::toward(ip, &(self.ifs)(), &self.opts.vpn)
            .unwrap_or(crate::net::vpn::Kind::Other);
        let relay = match self.opts.vpn.seen(ip).and_then(|s| s.via) {
            Some(crate::net::vpn::tailscale::Via::Derp) => ", relayed by DERP",
            Some(crate::net::vpn::tailscale::Via::PeerRelay) => ", relayed by a peer",
            _ => "",
        };
        Some(format!("{}{relay}", kind.name()))
    }

    /// The VPN of the address `addr`, if its client has one tunnel to each machine: all
    /// addresses of the member on it are one way to it, so none is faster than another, nor up
    /// while another is down. A machine may have several tunnels of the other kinds.
    fn tunnel(&self, addr: SocketAddr) -> Option<Kind> {
        if self.route(addr) != Route::Vpn {
            return None;
        }
        crate::net::vpn::toward(addr.ip(), &(self.ifs)(), &self.opts.vpn).filter(|k| match k {
            Kind::Tailscale | Kind::NetBird | Kind::ZeroTier | Kind::Warp => true,
            Kind::WireGuard | Kind::OpenVpn | Kind::Nebula | Kind::Netmaker | Kind::Other => false,
        })
    }

    /// This machine's interface to the member at `addr` on a local network.
    fn local_iface(&self, addr: SocketAddr) -> Option<String> {
        if self.route(addr) != Route::Local {
            return None;
        }
        let ip = addr.ip().to_canonical();
        ((self.ifs)().into_iter())
            .find(|i| !i.loopback && !i.on_vpn() && same_subnet(i.addr, ip, i.prefix))
            .map(|i| i.name)
    }

    /// What the member's address `other` is to a session on `at`. A machine has many addresses
    /// on one network (IPv4, and several IPv6): a moment that is bad on one is bad on all.
    fn beside(&self, at: SocketAddr, other: SocketAddr) -> Beside {
        let (tunnel, here) = (self.tunnel(at), self.local_iface(at));
        let routed = |a: SocketAddr| self.route(a) == Route::Routed && !a.ip().is_loopback();
        if tunnel.is_some() && self.tunnel(other) == tunnel
            || here.is_some() && self.route(other) == Route::Vpn
        {
            Beside::Same
        } else if here.is_some() && self.local_iface(other) == here || routed(at) && routed(other) {
            Beside::Near
        } else {
            Beside::Other
        }
    }

    /// The route to the member at `addr` as doctor shows it: `local network`, `vpn`,
    /// `vpn: Tailscale, relayed by DERP`, `routed`.
    pub fn route_text(&self, addr: SocketAddr) -> String {
        match self.vpn_name(addr) {
            Some(n) if n != crate::net::vpn::Kind::Other.name() => format!("vpn: {n}"),
            _ => self.route(addr).word().to_string(),
        }
    }

    /// What to try, in order ([`ranked`]).
    fn candidates(&self) -> Vec<Target> {
        self.ranked().into_iter().map(|(_, t)| t).collect()
    }

    /// Whether a working session may move to another way now ([`paths::Moves::free`]).
    pub fn may_move(&self) -> bool {
        self.shared.lock().moves.free(Instant::now())
    }

    /// A working session was ended to move to another way.
    pub fn moved(&self) {
        self.shared.lock().moves.moved(Instant::now());
    }

    /// Whether a session opened to `at` is on the best way to the member now: no target ranks
    /// before it ([`ranked`]) that has not failed lately, nor since the last change that
    /// could make it work ([`best_rank`]), and none is measured clearly better. One that is no
    /// other way ([`Beside::Same`]) is never better. One that a session left for its score is
    /// not gone back to for its score within [`paths::SCORED_FOR`]: its measures are from
    /// before; nor is another on the same network gone to for its score so soon, or within
    /// [`NEAR_EVERY`] of the last such move, nor while jobs are sent: the way that carries them
    /// always looks the slower.
    pub fn preferred(&self, at: SocketAddr) -> bool {
        if self.degraded(at) {
            return !self.alternative(at);
        }
        // By kind: what was measured moves a session by the scores below. With the ranks the
        // measures leave, an address slower than one of another kind had the rank of that, and
        // any other of its own network not measured yet came before it.
        let ranked = self.ranked_by_kind();
        let (doubted, now) = {
            let g = self.shared.lock();
            (g.doubted.clone(), g.since())
        };
        let Some(best) = best_rank(&ranked, &doubted, now) else {
            return true;
        };
        let mine = ranked.iter().find_map(|(k, t)| match t {
            Target::Addr(a) | Target::Via(a, _) if *a == at => Some(k.1),
            _ => None,
        });
        let mine = mine.unwrap_or_else(|| {
            let reach = self.dir.vpn(&self.target.key);
            rank(at, &reach, &(self.ifs)())
        });
        let busy = self.busy_lately();
        let mut near: HashSet<SocketAddr> = HashSet::new();
        let others: Vec<(u8, SocketAddr)> = (ranked.iter())
            .filter_map(|((failed, r), t)| match t {
                Target::Addr(a) | Target::Via(a, _) if !failed && *a != at => Some((*r, *a)),
                _ => None,
            })
            .filter(|(_, a)| match self.beside(at, *a) {
                Beside::Same => false,
                Beside::Near => near.insert(*a),
                Beside::Other => true,
            })
            .collect();
        let now = Instant::now();
        let since = self.shared.lock().since();
        let mut g = self.shared.lock();
        // Ways that failed since the last change that could make them work stay out.
        let others: Vec<(u8, SocketAddr)> = (others.into_iter())
            .filter(|(r, a)| {
                !(g.doubted.get(a)).is_some_and(|s| {
                    if *r <= 1 {
                        s.direct == since.direct
                    } else {
                        s.nudges == since.nudges
                    }
                })
            })
            .collect();
        let measured = |g: &Inner, a: &SocketAddr| g.paths.get(a).is_some_and(PathStats::measured);
        // A better-ranked way not measured yet moves the session at once.
        if mine > best
            && (others.iter()).any(|(r, a)| *r == best && (!measured(&g, &at) || !measured(&g, a)))
        {
            return false;
        }
        // Otherwise the best of the ways measured moves it once it scores clearly better at a
        // few checks in a row, for what its transfers showed.
        let scoring = paths::Scoring::of(now, g.paths.values());
        let current = (g.paths.get(&at)).map_or(0.0, |p| p.carries(now, scoring.ceiling));
        let left = (g.left)
            .filter(|(_, since)| now.saturating_duration_since(*since) < paths::SCORED_FOR)
            .map(|(a, _)| a);
        let near_waits =
            (g.near_moved).is_some_and(|since| now.saturating_duration_since(since) < NEAR_EVERY);
        let theirs = (others.iter())
            .filter(|(_, a)| measured(&g, a) && left != Some(*a))
            .filter(|(_, a)| left.is_none() && !busy && !near_waits || !near.contains(a))
            .map(|(_, a)| {
                let p = &g.paths[a];
                (p.score_at(now, &scoring, p.proved(now, current)), *a)
            })
            .min_by(|(a, _), (b, _)| a.total_cmp(b));
        let Some(p) = g.paths.get_mut(&at).filter(|p| p.measured()) else {
            return mine <= best;
        };
        let Some((theirs, to)) = theirs else {
            p.beaten = 0;
            return mine <= best || left.is_some_and(|l| others.iter().any(|(_, o)| *o == l));
        };
        let mine = p.score(now, &scoring);
        if !paths::switch_due(mine, theirs, &mut p.beaten) {
            return true;
        }
        p.beaten = 0;
        g.left = Some((at, now));
        if near.contains(&to) {
            g.near_moved = Some(now);
        }
        drop(g);
        tracing::info!("{to} scores {theirs:.1}, {at} {mine:.1} (less is better)");
        false
    }

    /// Time a `Probe` session to the member at `at` as node `node`, within `timeout`: the
    /// whole connect, and the round trip of its hello. Both are kept as the path's measures.
    pub fn probe(
        &self,
        at: SocketAddr,
        node: NodeId,
        timeout: Duration,
    ) -> Result<(Duration, Duration), ConnectError> {
        let target = (self.candidates().into_iter())
            .find(|t| matches!(t, Target::Addr(a) | Target::Via(a, _) if *a == at))
            .unwrap_or(Target::Addr(at));
        let start = Instant::now();
        let deadline = start + timeout;
        let attempts = Attempts::default();
        let tried = attempt(
            &target,
            &self.me,
            tls::Intent::Peer,
            deadline,
            &self.target.key,
            &[],
            &self.shared,
            &attempts,
        );
        let dialed = match tried {
            Tried::Proved(s, at, cable) => Dialed {
                stream: *s,
                at,
                cable,
            },
            Tried::Refused(why) => return Err(ConnectError::Refused(Refusal::Farm(why))),
            Tried::Failed(why) => return Err(ConnectError::Unavailable(why)),
        };
        let proved = Instant::now();
        let (s, _) = self.open(dialed, Purpose::Probe, node, deadline, timeout)?;
        let rtt = proved.elapsed() / 2;
        drop(s);
        let took = start.elapsed();
        self.with_path(at, |p| {
            p.rtt(Instant::now(), rtt);
            p.handshake = Some(took);
        });
        Ok((took, rtt))
    }

    /// Probe ([`Link::probe`]) each address of the member that may do better than `active`, has
    /// not failed lately and is not metered, one after another, unless a round of probes is
    /// running.
    pub fn probe_others(&self, active: SocketAddr, node: NodeId, timeout: Duration) {
        {
            let mut g = self.shared.lock();
            if g.probing {
                return;
            }
            g.probing = true;
        }
        let others: Vec<SocketAddr> = (self.candidates().into_iter())
            .filter_map(|t| match t {
                Target::Addr(a) | Target::Via(a, _) if a != active => Some(a),
                _ => None,
            })
            .filter(|a| self.beside(active, *a) != Beside::Same)
            .collect();
        for a in others {
            if self.shared.lock().failed.contains_key(&a) || self.path_metered(a) {
                continue;
            }
            if let Err(e) = self.probe(a, node, timeout) {
                tracing::debug!("probing {} at {a}: {e}", self.target.name);
            }
        }
        self.shared.lock().probing = false;
    }

    /// Whether the path to `at` was metered at either end when last used, or is by the test
    /// hooks.
    fn path_metered(&self, at: SocketAddr) -> bool {
        let used = (self.shared.lock().paths.get(&at)).is_some_and(|p| p.metered);
        used || self.path_kind(at).1
    }

    /// Whether a job session was opened within the last 5 minutes.
    pub fn busy_lately(&self) -> bool {
        (self.shared.lock().last_job).is_some_and(|t| t.elapsed() < Duration::from_secs(300))
    }

    /// The fixed cost of a job session on the path to `at`: its last measured connect, else
    /// 4 round trips (measured or its kind's).
    pub fn connect_cost(&self, at: SocketAddr) -> Duration {
        let g = self.shared.lock();
        match g.paths.get(&at) {
            Some(p) => p.connect_cost(),
            None => {
                drop(g);
                self.path_kind(at).0.prior_rtt() * 4
            }
        }
    }

    /// The kind of the path to `at`, and whether it is metered by the test hooks.
    pub fn path_kind(&self, at: SocketAddr) -> (PathKind, bool) {
        if let Some(k) = self.opts.hooks.path_kind(at) {
            return k;
        }
        let route = self.route(at);
        let wifi = (route == Route::Local && !at.ip().is_loopback())
            .then(|| crate::net::iface::detect(&[at.ip()]))
            .flatten()
            .map(|i| i.kind == crate::net::iface::IfaceKind::WiFi);
        let via = (route == Route::Vpn)
            .then(|| self.opts.vpn.seen(at.ip()))
            .flatten()
            .and_then(|s| s.via);
        (PathKind::of(route, wifi, via), false)
    }

    /// Run `f` on the stats of the path to `at` (made on first use).
    fn with_path<T>(&self, at: SocketAddr, f: impl FnOnce(&mut PathStats) -> T) -> T {
        let known = self.shared.lock().paths.contains_key(&at);
        let kind = (!known).then(|| self.path_kind(at));
        let mut g = self.shared.lock();
        let p = g.paths.entry(at).or_insert_with(|| {
            let (k, m) = kind.unwrap_or((PathKind::Routed, false));
            PathStats::new(k, m)
        });
        f(p)
    }

    /// A round trip measured on the path to `at`.
    pub fn observe_rtt(&self, at: SocketAddr, rtt: Duration) {
        self.with_path(at, |p| p.rtt(Instant::now(), rtt));
        self.end_jobs_if_dead(at);
    }

    /// The kernel's TCP state of a session on the path to `at`.
    pub fn observe_tcp(&self, at: SocketAddr, info: crate::sys::net::TcpInfo) {
        self.with_path(at, |p| p.tcp(Instant::now(), info));
        self.end_jobs_if_dead(at);
    }

    /// `bytes` of wire moved over the path to `at` in `took`.
    pub fn observe_bandwidth(&self, at: SocketAddr, bytes: u64, took: Duration) {
        self.with_path(at, |p| p.bandwidth(Instant::now(), bytes, took));
    }

    /// A job on the path to `at` ended; `broke`: a session of it was lost on the way.
    pub fn observe_job(&self, at: SocketAddr, broke: bool) {
        self.with_path(at, |p| p.job(Instant::now(), broke));
    }

    /// What placement needs of the path to `at` ([`PathStats::way`]).
    pub fn way(&self, at: SocketAddr) -> paths::Way {
        self.with_path(at, |p| p.way(Instant::now()))
    }

    /// Nothing came over the path to `at` for `took` while something was due.
    pub fn observe_stall(&self, at: SocketAddr, took: Duration) {
        self.with_path(at, |p| p.stall(Instant::now(), took));
        self.end_jobs_if_dead(at);
    }

    /// Whether the path to `at` is degraded now ([`PathStats::degraded`]).
    pub fn degraded(&self, at: SocketAddr) -> bool {
        let mut g = self.shared.lock();
        g.paths
            .get_mut(&at)
            .is_some_and(|p| p.degraded(Instant::now()).is_some())
    }

    /// How long a round trip over the path to `at` takes now ([`PathStats::rtt_now`]).
    pub fn rtt_now(&self, at: SocketAddr) -> Option<Duration> {
        self.shared.lock().paths.get(&at)?.rtt_now(Instant::now())
    }

    /// The p90 round trip of the path to `at`, once measured.
    pub fn rtt_p90(&self, at: SocketAddr) -> Option<Duration> {
        self.shared.lock().paths.get(&at)?.rtt_p90()
    }

    /// The paths measured: each address with its kind, p90 round trip, loss, bandwidth and
    /// whether it is degraded.
    pub fn paths(&self) -> Vec<PathView> {
        let now = Instant::now();
        let mut g = self.shared.lock();
        let mut v: Vec<PathView> = (g.paths.iter_mut())
            .map(|(a, p)| PathView {
                at: *a,
                kind: p.kind,
                rtt_p90: p.rtt_p90(),
                loss: p.loss(),
                bandwidth: p.bandwidth_now(now),
                degraded: p.degraded(now).map(str::to_string),
            })
            .collect();
        v.sort_by_key(|p| (p.kind, p.at));
        v
    }

    /// Whether another way to the member than `at` is worth a session now: an address not
    /// failed lately, nor degraded, that is another way ([`Beside::Other`]). A metered one
    /// that was only slower than another in a dial is: it is not tried again to find out
    /// ([`Link::try_again`]).
    pub fn alternative(&self, at: SocketAddr) -> bool {
        self.another(at, |b| b == Beside::Other)
    }

    /// Whether the member has another address than `at` worth measuring ([`Link::probe_others`]).
    pub fn comparable(&self, at: SocketAddr) -> bool {
        self.another(at, |b| b != Beside::Same)
    }

    /// Whether an address of the member other than `at` is up and is to `at` what `wanted`
    /// says.
    fn another(&self, at: SocketAddr, wanted: impl Fn(Beside) -> bool) -> bool {
        self.ranked().iter().any(|((failed, _), t)| match t {
            Target::Addr(a) | Target::Via(a, _) => {
                *a != at && (!failed || self.only_slow(*a)) && wanted(self.beside(at, *a))
            }
            // The name is one of a VPN whose addresses are known.
            Target::Name(..) => {
                !failed && self.tunnel(at).is_none() && self.route(at) != Route::Local
            }
        })
    }

    /// Whether `a`, metered and not degraded, counts as failed only for being slower than
    /// another address in a dial.
    fn only_slow(&self, a: SocketAddr) -> bool {
        self.shared.lock().beaten.contains(&a) && self.path_metered(a) && !self.degraded(a)
    }

    /// Keep a handle on job session `s` while the returned guard lives: a path that goes dead
    /// ends the job sessions on it, so their jobs go on over another.
    pub fn track(self: &Arc<Self>, s: &Session) -> Option<Tracked> {
        let at = s.at()?;
        let handle = s.stream.try_clone().ok()?;
        let mut g = self.shared.lock();
        g.next_job += 1;
        g.last_job = Some(Instant::now());
        let id = g.next_job;
        g.jobs.insert(id, (at, handle));
        Some(Tracked {
            link: Arc::downgrade(self),
            id,
        })
    }

    /// End the job sessions on the path to `at` if it carries nothing now (and another way is up).
    fn end_jobs_if_dead(&self, at: SocketAddr) {
        let dead = (self.shared.lock().paths.get_mut(&at)).is_some_and(|p| p.dead(Instant::now()));
        if !dead || !self.may_move() || !self.alternative(at) {
            return;
        }
        let g = self.shared.lock();
        for (a, s) in g.jobs.values() {
            if *a == at {
                crate::sys::net::end(s);
            }
        }
    }

    /// [`Link::candidates`], each with its key.
    fn ranked(&self) -> Vec<((bool, u8), Target)> {
        let mut keyed = self.ranked_by_kind();
        self.by_measure(&mut keyed);
        keyed
    }

    /// [`Link::ranked`] before what was measured of each: every target with the rank its kind
    /// has ([`rank`]).
    fn ranked_by_kind(&self) -> Vec<((bool, u8), Target)> {
        let key = &self.target.key;
        let good = self.shared.lock().good;
        let mut addrs: Vec<SocketAddr> = good
            .filter(|a| !is_link_local(a.ip()))
            .into_iter()
            .collect();
        addrs.extend(self.dir.addresses(key));
        let (failed, degraded) = {
            let mut g = self.shared.lock();
            g.failed.retain(|_, at| at.elapsed() < FAILED_FOR);
            let now = Instant::now();
            let degraded: Vec<SocketAddr> = (g.paths.iter_mut())
                .filter_map(|(a, p)| p.degraded(now).map(|_| *a))
                .collect();
            (g.failed.clone(), degraded)
        };
        ranked(
            &addrs,
            &self.dir.direct(key),
            &self.dir.heard_direct(key),
            &self.dir.vpn(key),
            &(self.ifs)(),
            &|a| failed.contains_key(a) || degraded.contains(a),
        )
    }

    /// Order the targets of `keyed` that have measures among themselves by score, keeping
    /// the ranks where they stand: a path measured worse than another gives up its place. The
    /// addresses of a VPN keep theirs after those on a local network, which the VPN goes over
    /// too.
    fn by_measure(&self, keyed: &mut [((bool, u8), Target)]) {
        let now = Instant::now();
        let over = |t: &Target, r: Route| match t {
            Target::Addr(a) | Target::Via(a, _) => self.route(*a) == r,
            Target::Name(..) => false,
        };
        let vpn: Vec<bool> = (keyed.iter()).map(|(_, t)| over(t, Route::Vpn)).collect();
        let local =
            [false, true].map(|f| (keyed.iter()).any(|(k, t)| k.0 == f && over(t, Route::Local)));
        let g = self.shared.lock();
        let scoring = paths::Scoring::of(now, g.paths.values());
        let score = |t: &Target| match t {
            Target::Addr(a) | Target::Via(a, _) => (g.paths.get(a))
                .filter(|p| p.measured())
                .map(|p| p.score(now, &scoring)),
            Target::Name(..) => None,
        };
        for failed in [false, true] {
            let slots: Vec<usize> = (0..keyed.len())
                .filter(|&i| keyed[i].0.0 == failed && score(&keyed[i].1).is_some())
                .filter(|&i| !(vpn[i] && local[usize::from(failed)]))
                .collect();
            let mut targets: Vec<(f64, Target)> = slots
                .iter()
                .map(|&i| (score(&keyed[i].1).unwrap_or(f64::MAX), keyed[i].1.clone()))
                .collect();
            targets.sort_by(|a, b| a.0.total_cmp(&b.0));
            for (slot, (_, t)) in slots.iter().zip(targets) {
                keyed[*slot].1 = t;
            }
        }
    }

    /// A TLS connection proving the member, for `intent`, within `timeout`: the addresses are
    /// tried as [`ranked`] says, each next one when the one before failed or after
    /// [`STAGGER`] ([`STAGGER_ALIVE`]). Those still trying when another proves the member go
    /// after the others from then on, until one is found to work after all
    /// ([`Link::try_again`]). A refusal is the answer only if nothing proves the member within
    /// [`AFTER_REFUSAL`].
    pub fn dial(&self, intent: tls::Intent, timeout: Duration) -> Result<Dialed, ConnectError> {
        let targets = self.candidates();
        if targets.is_empty() {
            return Err(ConnectError::Unavailable(format!(
                "no address is known for {}",
                self.target.name
            )));
        }
        let mut deadline = Instant::now() + timeout;
        // The first refusal, the answer unless another address proves the member.
        let mut refused: Option<String> = None;
        let skip: Arc<[SocketAddr]> = targets
            .iter()
            .filter_map(|t| match t {
                Target::Addr(a) | Target::Via(a, _) => Some(*a),
                Target::Name(..) => None,
            })
            .collect();
        let (tx, rx) = mpsc::channel::<Tried>();
        let attempts = Arc::new(Attempts::of(targets.len()));
        let _end = EndAttempts(attempts.clone());
        let mut next = targets.iter();
        let mut left = targets.len();
        let mut running = 0usize;
        let mut errors: Vec<String> = Vec::new();
        // The addresses tried so far, and how long the last one has before the next is tried.
        let mut started: Vec<SocketAddr> = Vec::new();
        let mut head = STAGGER;
        let on = |t: &Target, r: Route| match t {
            Target::Addr(a) | Target::Via(a, _) => self.route(*a) == r,
            Target::Name(..) => r == Route::Vpn,
        };
        // Until when the targets on a VPN wait for those on a local network, once one is tried.
        let mut locals: Option<Instant> = None;
        loop {
            let vpn_waits = (next.as_slice().first()).is_some_and(|t| {
                running > 0
                    && locals.is_some_and(|until| Instant::now() < until)
                    && on(t, Route::Vpn)
            });
            if !vpn_waits && let Some(t) = next.next() {
                left -= 1;
                if locals.is_none() && on(t, Route::Local) {
                    locals = Some(Instant::now() + LOCAL_FIRST);
                }
                head = STAGGER;
                if let Target::Addr(a) | Target::Via(a, _) = t {
                    started.push(*a);
                    let now = Instant::now();
                    if (self.shared.lock().paths.get_mut(a)).is_some_and(|p| p.alive(now)) {
                        head = STAGGER_ALIVE;
                    }
                }
                let (t, tx, me, want, skip, shared, theirs) = (
                    t.clone(),
                    tx.clone(),
                    self.me.clone(),
                    self.target.key,
                    skip.clone(),
                    self.shared.clone(),
                    attempts.clone(),
                );
                let label = t.to_string();
                let spawned =
                    std::thread::Builder::new()
                        .name("mmrc-dial".into())
                        .spawn(move || {
                            let r =
                                attempt(&t, &me, intent, deadline, &want, &skip, &shared, &theirs);
                            let _ = tx.send(r);
                        });
                match spawned {
                    Ok(_) => running += 1,
                    Err(e) => {
                        attempts.count(-1);
                        errors.push(format!("{label}: starting its thread: {e}"));
                    }
                }
            }
            if running == 0 {
                if left > 0 {
                    continue;
                }
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                errors.push(format!("no answer within {timeout:?}"));
                break;
            }
            let wait = if left > 0 {
                head.min(deadline - now)
            } else {
                deadline - now
            };
            match rx.recv_timeout(wait) {
                Ok(Tried::Proved(s, a, cable)) => {
                    let lost: Vec<(SocketAddr, bool)> = {
                        let mut g = self.shared.lock();
                        g.good = Some(a);
                        g.failed.remove(&a);
                        g.doubted.remove(&a);
                        let now = Instant::now();
                        started.retain(|x| *x != a);
                        (started.into_iter())
                            .filter_map(|x| {
                                let slow = !g.failed.contains_key(&x);
                                g.fail(x, now, false);
                                if slow {
                                    g.beaten.insert(x);
                                }
                                g.retrying.insert(x).then_some((x, slow))
                            })
                            .collect()
                    };
                    self.try_again(lost);
                    self.dir.reached(&self.target.key, a);
                    return Ok(Dialed {
                        stream: *s,
                        at: a,
                        cable,
                    });
                }
                Ok(Tried::Refused(why)) => {
                    running -= 1;
                    if refused.is_none() {
                        refused = Some(why);
                        deadline = deadline.min(Instant::now() + AFTER_REFUSAL);
                    }
                }
                Ok(Tried::Failed(why)) => {
                    running -= 1;
                    errors.push(why);
                }
                Err(_) => {}
            }
        }
        let known = self.dir.addresses(&self.target.key);
        if self.shared.lock().good.is_some_and(|g| !known.contains(&g)) {
            self.shared.lock().good = None;
        }
        if let Some(why) = refused {
            return Err(ConnectError::Refused(Refusal::Farm(why)));
        }
        Err(ConnectError::Unavailable(format!(
            "{} does not answer: {}",
            self.target.name,
            errors.join("; ")
        )))
    }

    /// Probe ([`Link::probe`]) the addresses `lost`, which another one beat in a dial, after each
    /// wait of [`TRY_AGAIN`], but for metered ones, on a thread of its own. One that proves the
    /// member counts as failed no more; nor is it doubted if it was only slow (paired with
    /// `true`).
    fn try_again(&self, mut lost: Vec<(SocketAddr, bool)>) {
        if lost.is_empty() {
            return;
        }
        let all: Vec<SocketAddr> = lost.iter().map(|(a, _)| *a).collect();
        let (link, theirs) = (self.this.clone(), all.clone());
        let spawned = std::thread::Builder::new()
            .name("mmrc-retry".into())
            .spawn(move || {
                for wait in TRY_AGAIN {
                    if lost.is_empty() {
                        break;
                    }
                    std::thread::sleep(wait);
                    let Some(l) = link.upgrade().filter(|l| !l.shared.lock().stopping) else {
                        return;
                    };
                    lost.retain(|(a, _)| !l.path_metered(*a));
                    lost.retain(|&(a, slow)| match l.probe(a, l.node(), l.opts.ready) {
                        Ok(_) => {
                            let mut g = l.shared.lock();
                            g.failed.remove(&a);
                            if slow {
                                g.doubted.remove(&a);
                            }
                            false
                        }
                        Err(e) => {
                            tracing::debug!("{} at {a}, tried again: {e}", l.target.name);
                            true
                        }
                    });
                }
                if let Some(l) = link.upgrade() {
                    l.shared.lock().retrying.retain(|a| !all.contains(a));
                }
            });
        if let Err(e) = spawned {
            tracing::debug!("trying addresses again: starting their thread: {e}");
            self.shared.lock().retrying.retain(|a| !theirs.contains(a));
        }
    }

    /// Open a `purpose` session to the member as node `node`, within `timeout`. A link still
    /// starting is waited for; one that is down is `Unavailable`.
    pub fn connect(
        &self,
        purpose: Purpose,
        node: NodeId,
        timeout: Duration,
    ) -> Result<(Session, Welcome), ConnectError> {
        let deadline = Instant::now() + timeout;
        {
            let mut g = self.shared.lock();
            loop {
                if g.stopping {
                    return Err(ConnectError::Unavailable(format!(
                        "the link to {} is stopped",
                        self.target.name
                    )));
                }
                match &g.state {
                    LinkState::Up => break,
                    LinkState::Down { error } => {
                        return Err(ConnectError::Unavailable(format!(
                            "{} is unreachable: {error}",
                            self.target.name
                        )));
                    }
                    LinkState::Starting => {}
                }
                let now = Instant::now();
                if now >= deadline {
                    return Err(ConnectError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{} is not reachable after {timeout:?}", self.target.name),
                    )));
                }
                g = self
                    .shared
                    .cv
                    .wait_timeout(g, deadline - now)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let dialed = match self.dial(tls::Intent::Peer, left.max(Duration::from_millis(1))) {
            Ok(x) => x,
            Err(ConnectError::Unavailable(m)) => {
                self.drop_ahead();
                self.shared.set(LinkState::Down { error: m.clone() });
                return Err(ConnectError::Unavailable(m));
            }
            Err(e) => return Err(e),
        };
        self.open(dialed, purpose, node, deadline, timeout)
    }

    /// A `purpose` session as node `node` over `dialed`, its hello answered by `deadline`
    /// (each read within `timeout`).
    fn open(
        &self,
        dialed: Dialed,
        purpose: Purpose,
        node: NodeId,
        deadline: Instant,
        timeout: Duration,
    ) -> Result<(Session, Welcome), ConnectError> {
        let Dialed {
            stream: s,
            at,
            cable,
        } = dialed;
        let local = s.sock.local_addr().ok();
        let tcp = s.sock.try_clone().ok();
        let kind_metered = self.path_kind(at).1;
        let metered = kind_metered
            || self
                .opts
                .metered
                .here(Some(self.route(at)), local, Some(at));
        let stream = bridge::spawn_dialed(
            rustls::Connection::Client(s.conn),
            s.sock,
            Vec::new(),
            cable,
        )
        .map_err(ConnectError::Io)?;
        let port = self.opts.port.load(Ordering::Relaxed);
        let vpn = self.opts.vpn.own();
        let direct = (self.opts.direct.lock())
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let told = Told {
            port,
            vpn,
            direct,
            metered,
        };
        let (mut session, welcome) = handshake(stream, purpose, node, told, deadline, timeout)
            .map_err(|f| f.into_error(&self.target.name))?;
        session.at = Some(at);
        session.local = local;
        session.tcp = tcp;
        session.metered = metered || welcome.metered;
        session.metered_here = metered;
        self.with_path(at, |p| p.metered = session.metered);
        self.dir.told(&self.target.key, &welcome.vpn, at.port());
        self.dir.told_direct(&self.target.key, &welcome.direct);
        Ok((session, welcome))
    }
}

#[cfg(test)]
impl Link {
    /// Set the job sessions opened ahead, each with when it was welcomed.
    pub fn set_ahead(&self, idle: Vec<(Session, Instant)>) {
        self.warm().idle = idle;
    }

    /// The job sessions opened ahead still open.
    pub fn ahead_open(&self) -> usize {
        self.warm().idle.len()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A job session a link keeps a handle on ([`Link::track`]); dropped, the handle goes.
pub struct Tracked {
    link: std::sync::Weak<Link>,
    id: u64,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(l) = self.link.upgrade() {
            l.shared.lock().jobs.remove(&self.id);
        }
    }
}

/// One path as [`Link::paths`] shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct PathView {
    pub at: SocketAddr,
    pub kind: PathKind,
    pub rtt_p90: Option<Duration>,
    pub loss: f64,
    /// Wire bytes per second it is taken to carry.
    pub bandwidth: f64,
    /// Why it is degraded, if it is.
    pub degraded: Option<String>,
}

/// The supervisor: probe while not `Up`, with a doubling backoff; wait while `Up`.
fn supervise(link: std::sync::Weak<Link>) {
    let mut backoff = None;
    loop {
        let Some(l) = link.upgrade() else { return };
        let (state, nudges) = {
            let g = l.shared.lock();
            if g.stopping {
                return;
            }
            (g.state.clone(), g.nudges)
        };
        if state == LinkState::Up {
            // Woken by a change (a connect that failed sets `Down`), a nudge or a stop; and
            // every minute, so a dropped `Link` ends its supervisor.
            drop(l.wait_change(&state, Some(Duration::from_secs(60))));
            continue;
        }
        let began = Instant::now();
        match l.dial(tls::Intent::Peer, l.opts.ready) {
            Ok(d) => {
                l.warm().dial = Some(began.elapsed());
                l.shared.lock().local = d.stream.sock.local_addr().ok();
                drop(d);
                backoff = None;
                l.shared.set(LinkState::Up);
            }
            Err(e) => {
                let wait = backoff.map_or(l.opts.backoff, |b: Duration| {
                    b.saturating_mul(2).min(l.opts.backoff_max)
                });
                backoff = Some(wait);
                let error = e.to_string();
                if l.state()
                    != (LinkState::Down {
                        error: error.clone(),
                    })
                {
                    l.shared.set(LinkState::Down { error });
                }
                let mut g = l.shared.lock();
                let until = Instant::now() + wait;
                while !g.stopping && g.nudges == nudges {
                    let now = Instant::now();
                    if now >= until {
                        break;
                    }
                    g = l
                        .shared
                        .cv
                        .wait_timeout(g, until - now)
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
                if g.nudges != nudges {
                    backoff = None;
                }
            }
        }
    }
}

/// Where this machine may be reached, as a hello tells it.
struct Told {
    port: u16,
    vpn: Endpoints,
    direct: Vec<SocketAddr>,
    /// This machine's end of the session is metered.
    metered: bool,
}

/// The peer protocol's handshake on `stream`, answered by `deadline`. The session's writes then fail
/// after making no progress for `stall` (the caller's connect timeout).
fn handshake(
    stream: UnixStream,
    purpose: Purpose,
    node: NodeId,
    told: Told,
    deadline: Instant,
    stall: Duration,
) -> Result<(Session, Welcome), Fail> {
    if Instant::now() >= deadline || stall.is_zero() {
        return Err(Fail::Io(io::ErrorKind::TimedOut, "no time left".into()));
    }
    timeout_set(stream.set_write_timeout(Some(stall))).map_err(Fail::io)?;
    let mut s = Session {
        stream,
        sent: 0,
        received: 0,
        poisoned: false,
        at: None,
        local: None,
        metered: false,
        metered_here: false,
        theirs: None,
        tcp: None,
        wire: (0, Duration::ZERO),
        _flight: None,
    };
    // A job or transfer session (opened while the link is up, so with a peer that took this
    // build's hello) sends its peer hello right after the byte hello, not an answer later.
    let together = matches!(purpose, Purpose::Job | Purpose::Push | Purpose::Pull);
    let hello = PeerHello {
        version: env!("CARGO_PKG_VERSION").to_string(),
        node,
        purpose,
        port: told.port,
        vpn: told.vpn,
        direct: told.direct,
        metered: told.metered,
    };
    let mut first = Vec::new();
    write_hello(&mut first, &Hello::ours(Channel::Peer)).map_err(Fail::io)?;
    let mut hello = Some(hello);
    if together && let Some(h) = hello.take() {
        crate::protocol::write_frame(&mut first, &ClientMsg::Peer(h)).map_err(Fail::io)?;
    }
    s.writer().write_all(&first).map_err(Fail::io)?;
    let (reply, theirs) =
        read_hello_answer(&mut s.reader(deadline, None), Channel::Peer).map_err(Fail::io)?;
    s.theirs = Some(theirs);
    match reply {
        HelloReply::Accept => {}
        HelloReply::Mismatch(theirs) => {
            return Err(Fail::Refused(Refusal::Protocol {
                peer: theirs.protocol,
                build: theirs.build,
                time: theirs.time,
            }));
        }
    }
    if let Some(h) = hello {
        s.send_frame(&ClientMsg::Peer(h)).map_err(Fail::io)?;
    }
    loop {
        match s.recv_until(deadline, None).map_err(Fail::io)? {
            PeerReply::Welcome(w) => return Ok((s, w)),
            PeerReply::Refuse(r) => return Err(Fail::Refused(r)),
            PeerReply::Heartbeat => {}
            other => {
                return Err(Fail::Io(
                    io::ErrorKind::InvalidData,
                    format!("unexpected first reply {}", what(&other)),
                ));
            }
        }
    }
}

/// A reply, briefly (a blob's data is not printed).
fn what(r: &PeerReply) -> String {
    match r {
        PeerReply::Blob {
            digest,
            offset,
            last,
            ..
        } => format!("Blob({}, offset: {offset}, last: {last})", hex(digest)),
        PeerReply::Blobs { items, .. } => format!("Blobs({} blobs)", items.len()),
        other => format!("{other:?}"),
    }
}

/// One session with a peer daemon: a Unix stream bridged to its TLS connection. Every `recv` has a
/// deadline; a timed-out or failed `recv` or `send` may leave the stream mid-frame, so it
/// poisons the session (every later call fails). A write that makes no progress for the
/// connect timeout fails.
pub struct Session {
    stream: UnixStream,
    sent: u64,
    received: u64,
    poisoned: bool,
    /// The member's address it was opened to, if it went over the network.
    at: Option<SocketAddr>,
    /// This machine's address it was opened from, if it went over the network.
    local: Option<SocketAddr>,
    /// Either end of it is metered.
    metered: bool,
    /// This machine's end of it is metered.
    metered_here: bool,
    /// The peer daemon's hello, if the session began with one.
    theirs: Option<Hello>,
    /// The TCP connection under it, for the kernel's view of the path.
    tcp: Option<std::net::TcpStream>,
    /// Bytes of the frames of [`WIRE_FRAME`] or more received, and the time from the first
    /// byte of each to its last.
    wire: (u64, Duration),
    /// Held while a job has it ([`Link::connect_job`]): counts the link's jobs in flight.
    _flight: Option<Arc<()>>,
}

/// A frame this large or larger is timed as it arrives ([`Session::wire_time`]).
pub const WIRE_FRAME: u64 = 1 << 20;

/// The result of setting a socket timeout. macOS fails it with `EINVAL` once the other end has
/// closed; such a socket never blocks (reads drain what is buffered, then see EOF), so that is
/// no error here.
pub(crate) fn timeout_set(r: io::Result<()>) -> io::Result<()> {
    match r {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        r => r,
    }
}

/// Reads from a session's stream until a deadline, counting bytes. With `silence`, every read
/// that gets bytes moves the deadline to `silence` from then: only a peer that
/// sends nothing for that long times out, however long a large frame takes to arrive.
struct Reader<'a> {
    stream: &'a UnixStream,
    /// The connection under it: what waits there came, whether or not this process got to it.
    tcp: Option<&'a std::net::TcpStream>,
    deadline: Instant,
    silence: Option<Duration>,
    n: &'a mut u64,
    /// The socket's read timeout is set (once is enough with `silence`: see `read`).
    armed: bool,
    /// When the first bytes came.
    first: Option<Instant>,
    /// How often the peer looked silent and was not ([`Reader::spoke`]).
    late: u32,
}

/// How often a read waits on for bytes that came but were not passed on yet.
const LATE_MAX: u32 = 5;

impl Reader<'_> {
    /// Whether the peer, silent as far as this stream tells, did send something: this machine
    /// was too busy (a full disk, memory short, a pause) to pass it on. The read goes on then.
    fn spoke(&mut self) -> bool {
        use crate::sys::net::{POLLIN, entry, poll, raw};
        let Some((silence, tcp)) = self.silence.zip(self.tcp) else {
            return false;
        };
        // The stream first: what was passed on after the read gave up.
        let mut fds = [entry(raw(self.stream), POLLIN), entry(raw(tcp), POLLIN)];
        let came = poll(&mut fds, 0).is_ok_and(|n| n > 0);
        if !came || self.late >= LATE_MAX {
            return false;
        }
        self.late += 1;
        self.deadline = Instant::now() + silence;
        true
    }
}

/// Whether a read or write ended at the socket's timeout: Unix says `WouldBlock`, Windows
/// `TimedOut`.
fn out_of_time(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            if !self.spoke() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "peer silent"));
            }
            left = self.deadline.saturating_duration_since(Instant::now());
        }
        // Not a syscall per read (a 4 MiB chunk comes in many). With `silence`,
        // every read that gets bytes moves the deadline to `silence` from then, so the timeout
        // set at the first read stays right to within the time between two reads; a fixed
        // deadline (the handshake's) is set again for each read.
        if !self.armed || self.silence.is_none() {
            timeout_set(self.stream.set_read_timeout(Some(left)))?;
            self.armed = true;
        }
        match (&mut &*self.stream).read(buf) {
            Ok(k) => {
                *self.n += k as u64;
                if k > 0 && self.first.is_none() {
                    self.first = Some(Instant::now());
                }
                if let Some(s) = self.silence
                    && k > 0
                {
                    self.deadline = Instant::now() + s;
                }
                Ok(k)
            }
            Err(e) if out_of_time(&e) => {
                if self.spoke() {
                    // `read_exact` reads on after this one.
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Err(io::Error::new(io::ErrorKind::TimedOut, "peer silent"))
            }
            Err(e) => Err(e),
        }
    }
}

/// Writes to a session's stream, counting bytes.
struct Writer<'a> {
    stream: &'a UnixStream,
    n: &'a mut u64,
}

impl Write for Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match (&mut &*self.stream).write(buf) {
            Ok(k) => {
                *self.n += k as u64;
                Ok(k)
            }
            Err(e) if out_of_time(&e) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, "peer not reading"))
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Session {
    /// A session over `stream`, already past the handshake (unit tests play the peer).
    #[cfg(test)]
    pub(crate) fn over(stream: UnixStream) -> Session {
        Session {
            stream,
            sent: 0,
            received: 0,
            poisoned: false,
            at: None,
            local: None,
            metered: false,
            metered_here: false,
            theirs: None,
            tcp: None,
            wire: (0, Duration::ZERO),
            _flight: None,
        }
    }

    /// From now on a write waits as long as the peer takes to read on. The end of the
    /// connection still ends it.
    pub fn patient(&self) -> io::Result<()> {
        timeout_set(self.stream.set_write_timeout(None))
    }

    /// What the kernel knows of the TCP connection under the session, if it went over the
    /// network.
    pub fn tcp_info(&self) -> Option<crate::sys::net::TcpInfo> {
        crate::sys::net::tcp_info(self.tcp.as_ref()?)
    }

    /// The member's address the session was opened to, if it went over the network.
    pub fn at(&self) -> Option<SocketAddr> {
        self.at
    }

    /// This machine's address the session was opened from, if it went over the network.
    pub fn local(&self) -> Option<SocketAddr> {
        self.local
    }

    /// Whether either end of the session is metered (as each said at its start).
    pub fn metered(&self) -> bool {
        self.metered
    }

    /// Whether this machine's end of the session is metered.
    pub fn metered_here(&self) -> bool {
        self.metered_here
    }

    /// The peer daemon's hello (its protocol, build and build time), if the session began
    /// with one.
    pub fn theirs(&self) -> Option<&Hello> {
        self.theirs.as_ref()
    }

    fn reader(&mut self, deadline: Instant, silence: Option<Duration>) -> Reader<'_> {
        Reader {
            stream: &self.stream,
            tcp: self.tcp.as_ref(),
            deadline,
            silence,
            n: &mut self.received,
            armed: false,
            first: None,
            late: 0,
        }
    }

    fn writer(&mut self) -> Writer<'_> {
        Writer {
            stream: &self.stream,
            n: &mut self.sent,
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "peer session ended by an earlier error",
            ));
        }
        Ok(())
    }

    fn send_frame<T: Serialize>(&mut self, m: &T) -> io::Result<()> {
        self.check()?;
        let res = write_frame(&mut self.writer(), m);
        self.poisoned |= res.is_err();
        res
    }

    /// The next frame, whole by `deadline`; with `silence`, a deadline each read that gets
    /// bytes moves to `silence` from then.
    fn recv_until(
        &mut self,
        deadline: Instant,
        silence: Option<Duration>,
    ) -> io::Result<PeerReply> {
        self.check()?;
        let before = self.received;
        let mut r = self.reader(deadline, silence);
        let res = read_frame_bounded(&mut r, PEER_MAX_FRAME, super::proto::PEER_MAX_DECODED);
        let first = r.first;
        let n = self.received - before;
        if let (Ok(_), Some(first)) = (&res, first)
            && n >= WIRE_FRAME
        {
            self.wire.0 += n;
            self.wire.1 += first.elapsed();
        }
        self.poisoned |= res.is_err();
        res
    }

    /// Send one frame to the peer.
    pub fn send(&mut self, m: &PeerMsg) -> io::Result<()> {
        self.send_frame(m)
    }

    /// The next frame from the peer: `TimedOut` if the peer sends nothing for `timeout` (a
    /// frame whose bytes keep coming may take longer), `UnexpectedEof` once the peer has
    /// closed the session.
    pub fn recv(&mut self, timeout: Duration) -> io::Result<PeerReply> {
        self.recv_until(Instant::now() + timeout, Some(timeout))
    }

    /// Bytes sent to and received from the peer so far (the hello and frames).
    pub fn bytes(&self) -> (u64, u64) {
        (self.sent, self.received)
    }

    /// Bytes of the large frames received so far, and the time they took from their first
    /// byte to their last: what the way carries when it, not either end, is the limit.
    pub fn wire_time(&self) -> Option<(u64, Duration)> {
        (self.wire.0 > 0).then_some(self.wire)
    }

    /// Another handle on the same session, counting its own bytes from zero: one thread
    /// reads while another writes (a control session).
    pub fn try_clone(&self) -> io::Result<Session> {
        Ok(Session {
            stream: self.stream.try_clone()?,
            sent: 0,
            received: 0,
            poisoned: self.poisoned,
            at: self.at,
            local: self.local,
            metered: self.metered,
            metered_here: self.metered_here,
            theirs: self.theirs.clone(),
            tcp: self.tcp.as_ref().and_then(|t| t.try_clone().ok()),
            wire: (0, Duration::ZERO),
            _flight: None,
        })
    }

    /// End the session both ways: a `recv` blocked on any of its handles returns.
    pub fn shutdown(&self) {
        crate::sys::net::end(&self.stream);
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("sent", &self.sent)
            .field("received", &self.received)
            .field("poisoned", &self.poisoned)
            .finish_non_exhaustive()
    }
}

/// Why a [`pull`] failed.
#[derive(Debug)]
pub enum PullError {
    /// The peer lacks this blob (the first one missing). The others were still received; the
    /// session can be used again.
    Missing(Digest),
    /// Anything else, including a blob whose bytes don't match its digest (`InvalidData`,
    /// nothing stored), and a pull no longer wanted (`Interrupted`, [`pull_while`]). The
    /// session is then unusable (poisoned).
    Io(io::Error),
}

impl From<io::Error> for PullError {
    fn from(e: io::Error) -> Self {
        PullError::Io(e)
    }
}

impl std::fmt::Display for PullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PullError::Missing(d) => write!(f, "the peer lacks blob {}", hex(d)),
            PullError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PullError {}

/// Pull `blobs`, each a digest and its size, over `s` (a [`Purpose::Pull`] session, or a
/// job's) into `store`, in order, each verified against its digest before it is stored, asking
/// the peer to encode them as `wire` says. Returns the plaintext blob bytes received. A blob
/// the peer lacks is `Missing` (after the rest were received); nothing from the peer for
/// `timeout` is `Io(TimedOut)`. Blobs larger in all than the store's cap are not asked for,
/// and a blob that comes with more bytes than its size, or a frame that does not decode within
/// its bounds, is refused at that frame (both `Io(InvalidData)`).
pub fn pull(
    s: &mut Session,
    blobs: &[(Digest, u64)],
    store: &Store,
    timeout: Duration,
    wire: Wire,
) -> Result<u64, PullError> {
    pull_while(s, blobs, store, timeout, wire, &mut |_, _| true)
}

/// [`pull`], asking `wanted` after each frame (given the bytes the session has received so
/// far, and the plaintext bytes of `blobs` that came) whether the blobs are still wanted: once
/// it says no, the pull ends at once with `Io(Interrupted)`. Any `Io` failure poisons the session: the rest of the
/// request's frames may still come.
pub fn pull_while(
    s: &mut Session,
    blobs: &[(Digest, u64)],
    store: &Store,
    timeout: Duration,
    wire: Wire,
    wanted: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64, PullError> {
    let res = within_cap(blobs, store)
        .and_then(|()| pull_frames(s, blobs, store, timeout, Some(wire), wanted));
    if matches!(res, Err(PullError::Io(_))) {
        s.poisoned = true;
    }
    res
}

/// Receive the blobs the peer pushes unasked ([`PeerReply::Pushed`]'s list, each whole, with
/// its size), as [`pull_while`] receives pulled ones.
pub fn take_pushed(
    s: &mut Session,
    blobs: &[(Digest, u64)],
    store: &Store,
    timeout: Duration,
    wanted: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64, PullError> {
    let res =
        within_cap(blobs, store).and_then(|()| pull_frames(s, blobs, store, timeout, None, wanted));
    if matches!(res, Err(PullError::Io(_))) {
        s.poisoned = true;
    }
    res
}

/// [`pull`] of files the user asked for, however much the store may hold: the caller holds them
/// there ([`Store::pending`]) until they are where they go.
pub fn pull_asked(
    s: &mut Session,
    blobs: &[(Digest, u64)],
    store: &Store,
    timeout: Duration,
    wire: Wire,
) -> Result<u64, PullError> {
    let res = pull_frames(s, blobs, store, timeout, Some(wire), &mut |_, _| true);
    if matches!(res, Err(PullError::Io(_))) {
        s.poisoned = true;
    }
    res
}

/// An error where `blobs` are more in all than `store` may hold.
fn within_cap(blobs: &[(Digest, u64)], store: &Store) -> Result<(), PullError> {
    let all = blobs
        .iter()
        .fold(0u64, |n, (_, size)| n.saturating_add(*size));
    if all <= store.cap_bytes() {
        return Ok(());
    }
    let why = format!(
        "{all} bytes of blobs exceed the store's cap of {}",
        store.cap_bytes()
    );
    Err(PullError::Io(io::Error::new(
        io::ErrorKind::InvalidData,
        why,
    )))
}

/// Receive `blobs` (each with its size), asking for them first with `wire`
/// unless they come unasked (`None`).
fn pull_frames(
    s: &mut Session,
    blobs: &[(Digest, u64)],
    store: &Store,
    timeout: Duration,
    wire: Option<Wire>,
    wanted: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<u64, PullError> {
    let wants: Vec<Want> = blobs
        .iter()
        .map(|(d, size)| Want {
            digest: *d,
            size: *size,
            from: match wire {
                Some(_) => store.partial_len(d, *size, None),
                None => 0,
            },
        })
        .collect();
    if let Some(wire) = wire {
        s.send(&PeerMsg::Pull {
            list: wants.iter().map(|w| (w.digest, w.from)).collect(),
            wire,
        })?;
    }
    let mut incoming = Incoming::new(store, wants);
    let mut missing = None;
    while !incoming.done() {
        let r = s.recv(timeout)?;
        if !wanted(s.received, incoming.plain) {
            return Err(PullError::Io(io::Error::new(
                io::ErrorKind::Interrupted,
                "the blobs are no longer wanted",
            )));
        }
        if r == PeerReply::Heartbeat {
            continue;
        }
        let frame = r.into_frame().map_err(|other| {
            let d = incoming
                .expected()
                .map(|w| hex(&w.digest))
                .unwrap_or_default();
            PullError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected blob {d}, got {}", what(&other)),
            ))
        })?;
        if let Frame::Missing(m) = frame {
            incoming.skip(&m)?;
            missing.get_or_insert(m);
            continue;
        }
        incoming.take(frame)?;
    }
    match missing {
        Some(d) => Err(PullError::Missing(d)),
        None => Ok(incoming.plain),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    /// This machine on a home network, its loopback, its own address on Tailscale's range,
    /// and its addresses on a ZeroTier network and a WireGuard tunnel.
    fn ifs() -> Vec<IfAddr> {
        let i = |name: &str, addr: &str, prefix, loopback| IfAddr {
            name: name.into(),
            addr: addr.parse().unwrap(),
            prefix,
            loopback,
            direct: false,
            index: 0,
            vpn: crate::net::vpn::classify::by_name(name),
        };
        vec![
            i("en0", "192.168.1.20", 24, false),
            i("lo0", "127.0.0.1", 8, true),
            i("utun4", "100.64.0.1", 32, false),
            i("zt3jnf7l2k", "10.147.17.5", 24, false),
            i("wg0", "10.8.0.2", 24, false),
        ]
    }

    #[test]
    fn routes_tell_local_vpn_and_routed_apart() {
        let told = [at("127.0.0.1:5000")];
        let r = |a: &str| Route::of(at(a), &told, &ifs());
        assert_eq!(r("192.168.1.9:47811"), Route::Local);
        assert_eq!(r("100.64.0.9:47811"), Route::Vpn);
        assert_eq!(r("[fd7a:115c:a1e0::9]:47811"), Route::Vpn);
        // An address the member told as its VPN address is one, wherever it is.
        assert_eq!(r("127.0.0.1:5000"), Route::Vpn);
        assert_eq!(r("127.0.0.1:5001"), Route::Local);
        assert_eq!(r("10.0.0.9:47811"), Route::Routed);
        // On the subnet of a VPN's interface here, whatever its range.
        assert_eq!(r("10.147.17.9:47811"), Route::Vpn);
        assert_eq!(r("10.8.0.1:47811"), Route::Vpn);
        assert_eq!(Route::Vpn.word(), "vpn");
    }

    #[test]
    fn dials_try_this_network_then_the_vpn_then_the_rest() {
        let reach = Reach {
            addrs: vec![at("100.64.0.9:47811")],
            name: Some(("desk.example.ts.net".into(), 47811)),
        };
        // The last good address first in its group.
        let addrs = [
            at("100.64.0.9:47811"),
            at("10.0.0.9:47811"),
            at("192.168.1.9:47811"),
            at("192.168.1.10:47811"),
        ];
        let order = dial_order(&addrs, &[], &reach, &ifs(), &|_| false);
        assert_eq!(
            order,
            vec![
                Target::Addr(at("192.168.1.9:47811")),
                Target::Addr(at("192.168.1.10:47811")),
                Target::Addr(at("100.64.0.9:47811")),
                Target::Name("desk.example.ts.net".into(), 47811),
                Target::Addr(at("10.0.0.9:47811")),
            ]
        );
        // Addresses that failed lately go last.
        let order = dial_order(&addrs, &[], &reach, &ifs(), &|a| {
            a.ip().to_string().starts_with("192.")
        });
        assert_eq!(
            order,
            vec![
                Target::Addr(at("100.64.0.9:47811")),
                Target::Name("desk.example.ts.net".into(), 47811),
                Target::Addr(at("10.0.0.9:47811")),
                Target::Addr(at("192.168.1.9:47811")),
                Target::Addr(at("192.168.1.10:47811")),
            ]
        );
        // No VPN: what was known, in its order.
        let plain = dial_order(&addrs[1..], &[], &Reach::default(), &ifs(), &|_| false);
        assert_eq!(
            plain,
            vec![
                Target::Addr(at("192.168.1.9:47811")),
                Target::Addr(at("192.168.1.10:47811")),
                Target::Addr(at("10.0.0.9:47811")),
            ]
        );
    }

    /// [`ifs`], plus direct interfaces: `bridge0` (index 9) with IPv6 and IPv4 link-local
    /// addresses, and a Thunderbolt port (index 12) with an IPv6 one; and a LAN port (index 4)
    /// that gave itself link-local addresses too.
    fn cabled() -> Vec<IfAddr> {
        let i = |name: &str, addr: &str, prefix, direct, index| IfAddr {
            name: name.into(),
            addr: addr.parse().unwrap(),
            prefix,
            loopback: false,
            direct,
            index,
            vpn: None,
        };
        let mut v = ifs();
        v.extend([
            i("en0", "fe80::a", 64, false, 4),
            i("en0", "169.254.1.1", 16, false, 4),
            i("bridge0", "fe80::1", 64, true, 9),
            i("bridge0", "169.254.3.4", 16, true, 9),
            i("en9", "fe80::5", 64, true, 12),
        ]);
        v
    }

    /// A VPN name is dialed at the addresses of one machine it resolves to, not those
    /// already tried.
    #[test]
    fn a_name_is_dialed_at_the_machine_addresses_it_resolves_to() {
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let found = [
            at("10.147.17.9:47811"),
            at("100.64.0.7:47811"),
            at("224.0.0.1:47811"),
            at("100.64.0.8:47811"),
            at("[fe80::1]:47811"),
            at("[fd7a:115c:a1e0::7]:47811"),
        ];
        assert_eq!(
            name_targets(found.into_iter(), &[at("100.64.0.8:47811")]),
            vec![
                at("10.147.17.9:47811"),
                at("100.64.0.7:47811"),
                at("[fd7a:115c:a1e0::7]:47811")
            ]
        );
    }

    #[test]
    fn direct_addresses_are_dialed_first() {
        let reach = Reach {
            addrs: vec![at("100.64.0.9:47811")],
            name: None,
        };
        let addrs = [at("100.64.0.9:47811"), at("192.168.1.9:47811")];
        let direct = [at("[fe80::2%3]:50001"), at("169.254.7.8:50001")];
        let order = dial_order(&addrs, &direct, &reach, &cabled(), &|_| false);
        assert_eq!(
            order,
            vec![
                Target::Addr(at("[fe80::2%9]:50001")),
                Target::Addr(at("[fe80::2%12]:50001")),
                Target::Via(at("169.254.7.8:50001"), 9),
                Target::Addr(at("192.168.1.9:47811")),
                Target::Addr(at("100.64.0.9:47811")),
            ]
        );
        let r = |a: &str| Route::of(at(a), &reach.addrs, &cabled());
        assert_eq!(r("[fe80::2%9]:50001"), Route::Direct);
        assert_eq!(r("169.254.7.8:50001"), Route::Direct);
        assert_eq!(r("192.168.1.9:47811"), Route::Local);
        assert_eq!(Route::Direct.word(), "direct");
        assert!(Route::Direct < Route::Local);
        // Failed lately: last, as any other address.
        let order = dial_order(&addrs, &direct, &reach, &cabled(), &|a| {
            a.ip().is_ipv6() || a.ip().to_string().starts_with("169.")
        });
        assert_eq!(order[0], Target::Addr(at("192.168.1.9:47811")));
    }

    /// Where the member proved itself over a direct link (its farm port) is dialed after its
    /// direct listeners and before its other addresses; one session there is moved to a
    /// listener once one is told.
    #[test]
    fn addresses_heard_over_a_direct_link_come_after_its_listeners() {
        let reach = Reach::default();
        let addrs = [at("192.168.1.9:47811")];
        let told = [at("[fe80::2]:50001")];
        let heard = [at("[fe80::2]:47811"), at("[fe80::2]:50001")];
        let order: Vec<_> = ranked(&addrs, &told, &heard, &reach, &cabled(), &|_| false);
        assert_eq!(
            order,
            vec![
                ((false, 0), Target::Addr(at("[fe80::2%9]:50001"))),
                ((false, 0), Target::Addr(at("[fe80::2%12]:50001"))),
                ((false, 1), Target::Addr(at("[fe80::2%9]:47811"))),
                ((false, 1), Target::Addr(at("[fe80::2%12]:47811"))),
                ((false, 2), Target::Addr(at("192.168.1.9:47811"))),
            ]
        );
        let alone: Vec<_> = ranked(&addrs, &[], &heard[..1], &reach, &cabled(), &|_| false);
        assert_eq!(
            alone[0],
            ((false, 1), Target::Addr(at("[fe80::2%9]:47811")))
        );
    }

    #[test]
    fn a_foreign_scope_is_replaced_by_each_local_direct_interface() {
        let got = dial_targets(&[at("[fe80::2%7]:50001")], &cabled());
        assert_eq!(
            got,
            vec![
                (at("[fe80::2%9]:50001"), None),
                (at("[fe80::2%12]:50001"), None)
            ]
        );
        // Without a scope too; a direct address that isn't link-local, through the direct
        // interface on its subnet, and left out with none.
        let told = [at("[fe80::2]:50001"), at("10.0.0.2:50001")];
        assert_eq!(
            dial_targets(&told, &cabled()),
            vec![
                (at("[fe80::2%9]:50001"), None),
                (at("[fe80::2%12]:50001"), None),
            ]
        );
        let mut fixed = cabled();
        fixed.push(IfAddr {
            name: "bridge0".into(),
            addr: "10.0.0.1".parse().unwrap(),
            prefix: 30,
            loopback: false,
            direct: true,
            index: 9,
            vpn: None,
        });
        assert_eq!(
            dial_targets(&told, &fixed),
            vec![
                (at("[fe80::2%9]:50001"), None),
                (at("[fe80::2%12]:50001"), None),
                (at("10.0.0.2:50001"), Some(9)),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn ipv4_link_local_is_bound_to_the_direct_interface() {
        let got = dial_targets(&[at("169.254.7.8:50001")], &cabled());
        assert_eq!(got, vec![(at("169.254.7.8:50001"), Some(9))]);
        // A dial through an interface goes out on it, and only on it.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = l.local_addr().unwrap();
        let lo = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let ok = crate::net::direct::tcp_via(
            to,
            crate::net::direct::index_of(lo),
            Duration::from_secs(1),
        );
        match ok {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            other => {
                other.unwrap();
            }
        }
        let other = crate::net::netif::addresses()
            .into_iter()
            .find(|a| !a.loopback && a.index != 0 && a.addr.is_ipv4());
        if let Some(o) = other {
            assert!(crate::net::direct::tcp_via(to, o.index, Duration::from_secs(1)).is_err());
        }
    }

    #[test]
    fn no_direct_interface_changes_nothing() {
        let reach = Reach {
            addrs: vec![at("100.64.0.9:47811")],
            name: Some(("desk.example.ts.net".into(), 47811)),
        };
        let addrs = [
            at("100.64.0.9:47811"),
            at("10.0.0.9:47811"),
            at("192.168.1.9:47811"),
        ];
        let direct = [
            at("[fe80::2%3]:50001"),
            at("169.254.7.8:50001"),
            at("10.0.0.2:50001"),
        ];
        assert_eq!(
            dial_order(&addrs, &direct, &reach, &ifs(), &|_| false),
            dial_order(&addrs, &[], &reach, &ifs(), &|_| false),
        );
        assert!(dial_targets(&direct, &ifs()).is_empty());
        assert!(crate::daemon::listen::advertised(&ifs(), |_| Some(50001)).is_empty());
    }

    /// A connection this machine may not make (Linux before 5.7 refuses an unprivileged
    /// interface binding) is a failed address, tried after the others; only the member
    /// refuses.
    #[test]
    fn a_binding_this_machine_may_not_make_is_no_refusal() {
        let denied = at("169.254.77.1:41001");
        DENIED_HERE.lock().unwrap().push(denied);
        let shared = Shared {
            inner: Mutex::new(Inner::new()),
            cv: Condvar::new(),
        };
        let me = Identity::generate();
        let want = Identity::generate().public();
        let deadline = Instant::now() + Duration::from_secs(1);
        for t in [Target::Via(denied, 9), Target::Addr(denied)] {
            let tried = attempt(
                &t,
                &me,
                tls::Intent::Peer,
                deadline,
                &want,
                &[],
                &shared,
                &Attempts::default(),
            );
            assert!(matches!(tried, Tried::Failed(_)), "{t}");
        }
        assert!(shared.lock().failed.contains_key(&denied));
    }

    /// The loopback interface as a direct interface (its IPv4 address) and as a LAN port (its
    /// IPv6 address).
    fn loopback_cabled() -> Vec<IfAddr> {
        let lo = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let index = crate::net::direct::index_of(lo);
        let i = |addr: &str, prefix, direct| IfAddr {
            name: lo.into(),
            addr: addr.parse().unwrap(),
            prefix,
            loopback: false,
            direct,
            index,
            vpn: None,
        };
        vec![i("127.0.0.1", 8, true), i("::1", 128, false)]
    }

    /// A member known at `addrs`, its direct listeners told at `direct`, its addresses on a
    /// VPN at `vpn`.
    #[derive(Default)]
    struct Told {
        addrs: Vec<SocketAddr>,
        direct: Vec<SocketAddr>,
        vpn: Vec<SocketAddr>,
    }

    impl Directory for Told {
        fn addresses(&self, _: &PublicKey) -> Vec<SocketAddr> {
            self.addrs.clone()
        }

        fn reached(&self, _: &PublicKey, _: SocketAddr) {}

        fn direct(&self, _: &PublicKey) -> Vec<SocketAddr> {
            self.direct.clone()
        }

        fn vpn(&self, _: &PublicKey) -> Reach {
            Reach {
                addrs: self.vpn.clone(),
                name: None,
            }
        }
    }

    /// `member` proving itself to every connection to `l`, while `run` is set.
    fn serve_as(
        member: Identity,
        l: std::net::TcpListener,
        run: Arc<std::sync::atomic::AtomicBool>,
    ) {
        l.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while run.load(Ordering::Relaxed) {
                match l.accept() {
                    Ok((tcp, _)) => {
                        let m = member.clone();
                        std::thread::spawn(move || {
                            let _ = tcp.set_nonblocking(false);
                            let _ = tls::accept(tcp, &m, Duration::from_secs(5), &|_, _| {
                                tls::Admit::Yes
                            });
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
    }

    /// A direct listener the member told that this machine can't reach fails every dial, and
    /// a control session on the next best way is not ended for it again: not when its failure
    /// is forgotten (after `FAILED_FOR`, or on a network change elsewhere), only once this
    /// machine's direct interfaces change, and when a dial proves the member there.
    #[cfg(unix)]
    #[test]
    fn an_address_that_keeps_failing_ends_no_working_session_again() {
        let member = Identity::generate();
        let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let lan = std::net::TcpListener::bind("[::1]:0").unwrap();
        let good = lan.local_addr().unwrap();
        serve_as(member.clone(), lan, run.clone());
        let dead = (std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .local_addr()
            .unwrap();
        let told = Told {
            addrs: vec![good],
            direct: vec![dead],
            ..Told::default()
        };
        let opts = LinkOpts {
            metered: Default::default(),
            hooks: Default::default(),
            ready: Duration::from_secs(5),
            backoff: Duration::from_millis(50),
            backoff_max: Duration::from_secs(1),
            port: Arc::default(),
            vpn: Arc::default(),
            direct: Arc::default(),
        };
        let target = LinkTarget {
            key: member.public(),
            name: "member".into(),
        };
        let link = Link::start_on(
            target,
            Identity::generate(),
            Arc::new(told),
            opts,
            loopback_cabled,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while link.state() != LinkState::Up {
            assert!(Instant::now() < deadline, "{:?}", link.state());
            std::thread::sleep(Duration::from_millis(10));
        }
        let cable = Target::Via(dead, loopback_cabled()[0].index);
        assert_eq!(link.address(), Some(good));
        assert!(link.preferred(good));
        // What the control loop does every `PREFER_EVERY`, with a job's dial in between.
        let mut moves = 0;
        for round in 0..6 {
            if round % 2 == 0 {
                link.shared.lock().failed.clear();
            } else {
                link.nudge();
            }
            assert_eq!(link.candidates()[0], cable, "tried first again");
            if !link.preferred(good) {
                moves += 1;
            }
            let at = link
                .dial(tls::Intent::Peer, Duration::from_secs(5))
                .unwrap()
                .at;
            assert_eq!(at, good);
        }
        assert_eq!(
            moves, 0,
            "a working session was ended for an address that keeps failing"
        );
        // This machine's direct interfaces change: worth one more try, then no more.
        crate::net::direct::changed();
        link.nudge();
        assert!(!link.preferred(good));
        let at = link
            .dial(tls::Intent::Peer, Duration::from_secs(5))
            .unwrap()
            .at;
        assert_eq!(at, good);
        link.nudge();
        assert!(link.preferred(good));
        // The member answers there now: a job's dial proves it, and the session moves to it.
        if let Ok(l) = std::net::TcpListener::bind(dead) {
            serve_as(member.clone(), l, run.clone());
            link.nudge();
            let at = link
                .dial(tls::Intent::Peer, Duration::from_secs(5))
                .unwrap()
                .at;
            if at == dead {
                assert!(!link.preferred(good));
                assert!(link.preferred(dead));
            }
        }
        run.store(false, Ordering::Relaxed);
    }

    /// A link to a member at `addrs` (no interfaces of this machine count as direct).
    fn link_to_addrs(member: &Identity, addrs: Vec<SocketAddr>) -> Arc<Link> {
        link_as_told(
            member,
            Told {
                addrs,
                ..Told::default()
            },
        )
    }

    /// [`link_to_addrs`], the member known as `told` says.
    fn link_as_told(member: &Identity, told: Told) -> Arc<Link> {
        link_as_told_on(member, told, Vec::new)
    }

    /// [`link_as_told`], this machine's interfaces being `ifs`.
    fn link_as_told_on(member: &Identity, told: Told, ifs: fn() -> Vec<IfAddr>) -> Arc<Link> {
        let opts = LinkOpts {
            metered: Default::default(),
            hooks: Default::default(),
            ready: Duration::from_secs(5),
            backoff: Duration::from_secs(60),
            backoff_max: Duration::from_secs(60),
            port: Arc::default(),
            vpn: Arc::default(),
            direct: Arc::default(),
        };
        let target = LinkTarget {
            key: member.public(),
            name: "member".into(),
        };
        Link::start_on(target, Identity::generate(), Arc::new(told), opts, ifs)
    }

    /// How often a control session moves between two addresses of a member while the one it is
    /// on is always the one measured in a bad moment and the other's measures are from a good
    /// one, over 6 such rounds of [`paths::SWITCH_CHECKS`] checks; and the link, with the
    /// address the session ends on. The addresses are on Tailscale, or not on a VPN; `ifs`:
    /// this machine's interfaces.
    fn moves_between(tailscale: bool, ifs: fn() -> Vec<IfAddr>) -> (usize, Arc<Link>, SocketAddr) {
        let member = Identity::generate();
        let run = Arc::new(AtomicBool::new(true));
        let ways = ["127.0.0.1:0", "[::1]:0"].map(|a| {
            let l = std::net::TcpListener::bind(a).unwrap();
            let at = l.local_addr().unwrap();
            serve_as(member.clone(), l, run.clone());
            at
        });
        let told = Told {
            addrs: ways.to_vec(),
            vpn: if tailscale { ways.to_vec() } else { Vec::new() },
            ..Told::default()
        };
        let link = link_as_told_on(&member, told, ifs);
        if tailscale {
            let seen = crate::net::vpn::Seen {
                kind: Kind::Tailscale,
                via: None,
            };
            *link.opts.vpn.seen.lock().unwrap() = ways.map(|a| (a.ip(), seen)).into();
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while link.state() != LinkState::Up {
            assert!(Instant::now() < deadline, "{:?}", link.state());
            std::thread::sleep(Duration::from_millis(10));
        }
        let measured = |at: SocketAddr, rate: f64| {
            let now = Instant::now();
            let mut p = PathStats::new(PathKind::VpnDirect, false);
            p.rtt(now, Duration::from_millis(70));
            p.bandwidth(now, 8_000_000, Duration::from_secs_f64(8e6 / rate));
            link.shared.lock().paths.insert(at, p);
        };
        let (mut on, mut moves) = (0, 0);
        for _ in 0..6 {
            measured(ways[on], 0.5e6);
            measured(ways[1 - on], 4e6);
            for _ in 0..paths::SWITCH_CHECKS {
                {
                    let mut g = link.shared.lock();
                    g.failed.clear();
                    g.doubted.clear();
                }
                if !link.preferred(ways[on]) {
                    on = 1 - on;
                    moves += 1;
                    break;
                }
            }
        }
        run.store(false, Ordering::Relaxed);
        (moves, link, ways[on])
    }

    /// The IPv4 and the IPv6 address of a member on one VPN are the same way to it: whatever
    /// was measured on each, no session moves from one to the other, nor is a job ended for it
    /// or the other probed.
    #[test]
    fn two_addresses_on_one_vpn_are_one_way() {
        let (moves, link, at) = moves_between(true, Vec::new);
        assert_eq!(moves, 0);
        assert!(!link.alternative(at));
        link.observe_stall(at, paths::SILENT_FOR);
        assert!(link.preferred(at), "the tunnel is silent for the other too");
    }

    /// A session goes to a way measured better, and not back to the one it left for what that
    /// one was measured at before; it does once the way it is on degrades.
    #[test]
    fn a_session_does_not_go_back_and_forth_between_two_ways() {
        let (moves, link, at) = moves_between(false, Vec::new);
        assert_eq!(moves, 1);
        assert!(link.alternative(at));
        link.observe_stall(at, paths::SILENT_FOR);
        assert!(!link.preferred(at));
    }

    /// One interface with an IPv4 and an IPv6 network, which hold the addresses of
    /// [`moves_between`].
    fn one_network() -> Vec<IfAddr> {
        [("127.0.0.2", 8), ("::2", 64)]
            .map(|(a, prefix)| IfAddr {
                name: "en0".into(),
                addr: a.parse().unwrap(),
                prefix,
                loopback: false,
                direct: false,
                index: 7,
                vpn: None,
            })
            .to_vec()
    }

    /// The addresses of a member on one local network are as good as each other but for how
    /// each was measured: a session goes to another once at most in a while, and one that
    /// degrades keeps its jobs, as the others are no way around it, nor is a VPN over it.
    #[test]
    fn addresses_on_one_local_network_are_no_way_around_each_other() {
        let (moves, link, at) = moves_between(false, one_network);
        assert!(moves <= 1, "{moves}");
        assert!(!link.alternative(at));
        assert!(link.comparable(at), "wired beside Wi-Fi is still found");
        let vpn: SocketAddr = "[fd7a:115c:a1e0::9]:47811".parse().unwrap();
        assert_eq!(link.beside(at, vpn), Beside::Same);
        assert_eq!(link.beside(vpn, at), Beside::Other);
        link.observe_stall(at, paths::SILENT_FOR);
        assert!(link.preferred(at));
    }

    /// An address on the local network measured slower than a VPN's keeps its place before it,
    /// and the member's other addresses on that network, not measured yet, are no better.
    #[test]
    fn a_slow_local_address_ranks_with_the_others_of_its_network() {
        let member = Identity::generate();
        let [at, other] = ["127.0.0.8:47811", "127.0.0.9:47811"].map(|a| a.parse().unwrap());
        let vpn: SocketAddr = "[fd7a:115c:a1e0::9]:47811".parse().unwrap();
        let told = Told {
            addrs: vec![at, other],
            vpn: vec![vpn],
            ..Told::default()
        };
        let link = link_as_told_on(&member, told, one_network);
        for (a, rate) in [(at, 0.5e6), (vpn, 8e6)] {
            let now = Instant::now();
            let mut p = PathStats::new(PathKind::VpnDirect, false);
            p.rtt(now, Duration::from_millis(20));
            p.bandwidth(now, 8_000_000, Duration::from_secs_f64(8e6 / rate));
            link.shared.lock().paths.insert(a, p);
        }
        for _ in 0..paths::SWITCH_CHECKS * 2 {
            link.shared.lock().failed.clear();
            assert!(link.preferred(at));
        }
        link.shared.lock().failed.clear();
        let last = link.ranked().pop().unwrap();
        assert_eq!(last, ((false, 3), Target::Addr(vpn)));
    }

    /// A member slow to answer on the local network, as on a busy Wi-Fi, is still reached there
    /// and not over a VPN that answers at once; one that does not answer there is reached over
    /// the VPN.
    #[test]
    fn a_vpn_waits_for_the_local_network() {
        let member = Identity::generate();
        let run = Arc::new(AtomicBool::new(true));
        let [near, far] =
            ["127.0.0.1:0", "[::1]:0"].map(|a| std::net::TcpListener::bind(a).unwrap());
        let (local, vpn) = (near.local_addr().unwrap(), far.local_addr().unwrap());
        serve_as(member.clone(), far, run.clone());
        let told = || Told {
            addrs: vec![local],
            vpn: vec![vpn],
            ..Told::default()
        };
        let dial = || {
            let link = link_as_told_on(&member, told(), one_network);
            assert_eq!(link.route(local), Route::Local);
            assert_eq!(link.route(vpn), Route::Vpn);
            let began = Instant::now();
            let at = link
                .dial(tls::Intent::Peer, Duration::from_secs(20))
                .unwrap()
                .at;
            (at, began.elapsed())
        };
        // Its listener takes connections and nobody answers them.
        let (at, took) = dial();
        assert_eq!(at, vpn);
        assert!(took >= LOCAL_FIRST - STAGGER, "{took:?}");
        let (m, r) = (member.clone(), run.clone());
        let late = std::thread::spawn(move || {
            std::thread::sleep(STAGGER * 3);
            serve_as(m, near, r);
        });
        assert_eq!(dial().0, local);
        late.join().unwrap();
        run.store(false, Ordering::Relaxed);
    }

    /// A port of this machine nothing listens on: connections to it are refused.
    fn refusing() -> SocketAddr {
        (std::net::TcpListener::bind("127.0.0.1:0").unwrap())
            .local_addr()
            .unwrap()
    }

    /// A member whose daemon restarts: one of its addresses refuses until its listener is
    /// back, another takes connections and never answers. The dial connects to the refusing
    /// one again and proves the member there as soon as it listens, long before the silent
    /// one would time out. A member that refuses at every address fails the dial at once.
    #[cfg(unix)]
    #[test]
    fn a_refusing_address_is_tried_again_while_another_still_may_answer() {
        let member = Identity::generate();
        let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let quiet = silent.local_addr().unwrap();
        let restarting = refusing();
        let link = link_to_addrs(&member, vec![restarting, quiet]);
        let (m, r) = (member.clone(), run.clone());
        let back = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            serve_as(m, std::net::TcpListener::bind(restarting).unwrap(), r);
        });
        let began = Instant::now();
        let dialed = link.dial(tls::Intent::Peer, Duration::from_secs(20));
        let took = began.elapsed();
        back.join().unwrap();
        assert_eq!(dialed.expect("the member proved").at, restarting);
        assert!(took < Duration::from_secs(5), "{took:?}");
        drop(silent);
        run.store(false, Ordering::Relaxed);

        let gone = link_to_addrs(&member, vec![refusing(), refusing()]);
        let began = Instant::now();
        assert!(
            gone.dial(tls::Intent::Peer, Duration::from_secs(20))
                .is_err()
        );
        let took = began.elapsed();
        assert!(took < Duration::from_secs(15), "{took:?}");
    }

    /// A name that resolves to addresses where nothing listens and to the member's: the member
    /// is proved at its own while another attempt of the dial still waits for an answer.
    #[cfg(all(unix, feature = "test-hooks"))]
    #[test]
    fn a_names_address_that_refuses_holds_up_none_of_its_others() {
        let member = Identity::generate();
        let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let there = l.local_addr().unwrap();
        serve_as(member.clone(), l, run.clone());
        let name = "refuses-first.example.ts.net";
        (NAMED_HERE.lock().unwrap()).push((name.into(), vec![refusing(), refusing(), there]));
        let shared = Shared {
            inner: Mutex::new(Inner::new()),
            cv: Condvar::new(),
        };
        // This attempt and one that never ends.
        let attempts = Attempts::of(2);
        let tried = attempt(
            &Target::Name(name.into(), there.port()),
            &Identity::generate(),
            tls::Intent::Peer,
            Instant::now() + Duration::from_secs(20),
            &member.public(),
            &[],
            &shared,
            &attempts,
        );
        run.store(false, Ordering::Relaxed);
        assert!(matches!(tried, Tried::Proved(_, at, _) if at == there));
    }

    /// A machine of another farm at an address the member had once refuses every connection:
    /// the dial goes on to the member's other address, and says why only when none proves the
    /// member.
    #[cfg(unix)]
    #[test]
    fn a_stranger_that_refuses_ends_no_dial() {
        let stranger = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let theirs = stranger.local_addr().unwrap();
        let other = Identity::generate();
        std::thread::spawn(move || {
            for tcp in stranger.incoming().flatten() {
                let _ = tls::accept(tcp, &other, Duration::from_secs(5), &|_, _| {
                    tls::Admit::No("not in your farm".into())
                });
            }
        });
        let member = Identity::generate();
        let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let good = l.local_addr().unwrap();
        serve_as(member.clone(), l, run.clone());
        let link = link_to_addrs(&member, vec![theirs, good]);
        let dialed = link.dial(tls::Intent::Peer, Duration::from_secs(20));
        assert_eq!(dialed.expect("the member proved").at, good);
        run.store(false, Ordering::Relaxed);

        // Alone, or with an address that never answers: refused, soon.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let link = link_to_addrs(&member, vec![theirs, silent.local_addr().unwrap()]);
        let began = Instant::now();
        match link.dial(tls::Intent::Peer, Duration::from_secs(60)) {
            Err(ConnectError::Refused(Refusal::Farm(why))) => assert_eq!(why, "not in your farm"),
            Err(e) => panic!("{e}"),
            Ok(d) => panic!("proved at {}", d.at),
        }
        assert!(began.elapsed() < Duration::from_secs(20));
    }

    /// A session over one end of a socket pair (the other is the peer).
    fn session_pair() -> (Session, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        (Session::over(a), b)
    }

    /// `recv`'s timeout is silence, no bytes for that long, not a bound on the
    /// whole frame: a frame that takes longer to arrive than the timeout, its bytes flowing
    /// all along (a large `.rmeta` on a slow link), is received. A peer that goes quiet
    /// mid-frame still times out.
    #[test]
    fn recv_timeout_is_silence_not_frame_time() {
        let (mut s, peer) = session_pair();
        let mut frame = Vec::new();
        crate::protocol::write_frame(&mut frame, &PeerReply::Stdout(vec![7; 400])).unwrap();
        let bytes = frame.clone();
        let w = std::thread::spawn(move || {
            for chunk in bytes.chunks(20) {
                (&peer).write_all(chunk).unwrap();
                std::thread::sleep(Duration::from_millis(40));
            }
            peer
        });
        let began = Instant::now();
        let got = s.recv(Duration::from_millis(300)).unwrap();
        assert!(
            began.elapsed() > Duration::from_millis(300),
            "it took longer"
        );
        assert_eq!(got, PeerReply::Stdout(vec![7; 400]));
        let peer = w.join().unwrap();
        // Half a frame, then nothing: silence.
        (&peer).write_all(&frame[..frame.len() / 2]).unwrap();
        let began = Instant::now();
        let e = s.recv(Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert!(began.elapsed() < Duration::from_secs(3));
    }

    /// A peer whose bytes are on this machine already is not silent, however long this machine
    /// takes to pass them on.
    #[test]
    fn a_peer_is_not_silent_while_its_bytes_wait_here() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut far = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut s, passes_on) = session_pair();
        s.tcp = Some(listener.accept().unwrap().0);
        far.write_all(b"what the peer sent").unwrap();
        let slow = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(900));
            crate::protocol::write_frame(&mut &passes_on, &PeerReply::Heartbeat).unwrap();
            passes_on
        });
        assert_eq!(
            s.recv(Duration::from_millis(300)).unwrap(),
            PeerReply::Heartbeat
        );
        // Not for ever.
        let _open = slow.join().unwrap();
        let e = s.recv(Duration::from_millis(100)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    }

    /// A pull that fails on a frame (here a blob whose bytes are not its
    /// digest's) leaves the rest of the request's frames unread, so the session is poisoned:
    /// a later request is never answered by the earlier one's frames.
    #[test]
    fn failed_pull_poisons_the_session() {
        use crate::protocol::{read_frame, write_frame};
        let (mut s, peer) = session_pair();
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let (a, b) = (b"blob a".to_vec(), b"blob b".to_vec());
        let (da, db) = (*blake3::hash(&a).as_bytes(), *blake3::hash(&b).as_bytes());
        let w = std::thread::spawn(move || {
            let Ok(PeerMsg::Pull { list, .. }) = read_frame::<_, PeerMsg>(&mut &peer) else {
                panic!("no Pull");
            };
            assert_eq!(list, [(da, 0), (db, 0)]);
            for (digest, data) in [(da, b"not blob a".to_vec()), (db, b)] {
                let blob = PeerReply::Blob {
                    digest,
                    offset: 0,
                    enc: crate::remote::proto::Enc::Raw,
                    data,
                    last: true,
                };
                write_frame(&mut &peer, &blob).unwrap();
            }
            peer
        });
        match pull(
            &mut s,
            &[(da, 10), (db, 6)],
            &store,
            Duration::from_secs(60),
            Wire::default(),
        ) {
            Err(PullError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}"),
            other => panic!("{other:?}"),
        }
        let _peer = w.join().unwrap();
        // `b`'s frame is still queued: pulling `b` again must not take it as the answer.
        match pull(
            &mut s,
            &[(db, 6)],
            &store,
            Duration::from_secs(60),
            Wire::default(),
        ) {
            Err(PullError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(!store.has_blob(&db));
    }

    /// A blob that comes with more bytes than its size is refused at the first chunk past it,
    /// its temp file gone, without waiting for the rest; blobs larger in all than the store's
    /// cap are never asked for.
    #[test]
    fn pull_refuses_a_blob_past_its_size() {
        use crate::protocol::{read_frame, write_frame};
        let (mut s, peer) = session_pair();
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let want = *blake3::hash(b"ten bytes!").as_bytes();
        let w = std::thread::spawn(move || {
            let Ok(PeerMsg::Pull { list, .. }) = read_frame::<_, PeerMsg>(&mut &peer) else {
                panic!("no Pull");
            };
            assert_eq!(list, [(want, 0)]);
            for i in 0..2 {
                let blob = PeerReply::Blob {
                    digest: want,
                    offset: i * 8,
                    enc: crate::remote::proto::Enc::Raw,
                    data: vec![0; 8],
                    last: false,
                };
                write_frame(&mut &peer, &blob).unwrap();
            }
            // More would follow; the client must not wait for it.
            peer
        });
        let began = Instant::now();
        match pull(
            &mut s,
            &[(want, 10)],
            &store,
            Duration::from_secs(30),
            Wire::default(),
        ) {
            Err(PullError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(began.elapsed() < Duration::from_secs(10));
        let _peer = w.join().unwrap();
        assert!(!store.has_blob(&want));
        let tmp: Vec<_> = std::fs::read_dir(td.path().join("store/tmp"))
            .map(|rd| rd.flatten().collect())
            .unwrap_or_default();
        assert!(tmp.is_empty(), "{tmp:?}");

        let (mut s, peer) = session_pair();
        let small = Store::open(&td.path().join("small"), 100).unwrap();
        match pull(
            &mut s,
            &[(want, 60), (want, 60)],
            &small,
            Duration::from_secs(30),
            Wire::default(),
        ) {
            Err(PullError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}"),
            other => panic!("{other:?}"),
        }
        peer.set_nonblocking(true).unwrap();
        let mut b = [0u8; 1];
        assert!(
            matches!(std::io::Read::read(&mut &peer, &mut b), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
            "nothing asked for"
        );
    }
}
