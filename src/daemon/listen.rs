//! The farm's TCP listener: every interface, `farm_port` (a free port when it is taken).
//! Each connection gets [`PROOF_TIME`] for the TLS handshake and the client's identity proof,
//! with at most 64 connections in their handshake at once, 8 from one address; the others wait
//! their turn (at most 1024, 256 from one address), within the same time from their accept. A
//! join, token or question exchange keeps its turn until it ends, within [`EXCHANGE_TIME`] of
//! its proof. A proven member's peer session is relayed into the daemon
//! ([`crate::daemon::control::handle_relayed`]); the other intents go to their exchanges. The
//! listener closes when the daemon starts draining.
//!
//! Each direct interface ([`crate::net::direct`]) with an address also gets a listener of its
//! own, bound to that interface on a port of its own, so the kernel gives it only connections
//! that arrived on that interface: those from its link ([`on_link`]) are [`Arrival::direct`].
//! They open and close with [`refresh_direct`], which a watcher calls whenever the interfaces
//! change (looked at every [`WATCH_EVERY`]); the connections a direct listener took end when it
//! closes.

use crate::daemon::state::State;
use crate::net::netif::IfAddr;
use crate::net::tls::{self, Intent};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Time for the TLS handshake and the identity proof: what the member at the other end gives
/// them. Cut earlier, a machine too busy to answer at once would look down to its members.
pub const PROOF_TIME: Duration = crate::daemon::server::PEER_CONNECT;
/// Time for a join, token or question exchange after the proof, which it holds its
/// handshake's turn for.
pub const EXCHANGE_TIME: Duration = Duration::from_secs(15);
/// Connections not yet proven, in total.
pub const UNPROVEN_MAX: usize = 64;
/// Connections not yet proven, from one address.
pub const UNPROVEN_PER_ADDRESS: usize = 8;
/// Connections waiting for their handshake's turn, in total.
pub const WAITING_MAX: usize = 1024;
/// Connections waiting for their handshake's turn, from one address.
pub const WAITING_PER_ADDRESS: usize = 256;
/// The port the listener took, in the state dir (for the CLI).
pub const PORT_FILE: &str = "farm-port";
/// The direct listeners, in the state dir: a line `<interface> <port>` each (the interface's
/// name may hold spaces; the port is the last word).
pub const DIRECT_PORTS_FILE: &str = "farm-direct-ports";
/// How often the accept loop looks at the deadlines while a connection has one.
const TICK: Duration = Duration::from_millis(250);
/// How often the watcher looks at the interfaces.
pub const WATCH_EVERY: Duration = Duration::from_secs(2);

/// How a connection reached this machine, as this machine saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Arrival {
    /// It came in on a direct interface's own listener, to one of that interface's addresses,
    /// from an address on its link.
    pub direct: bool,
    /// That interface's index (0: not direct).
    pub index: u32,
    /// This machine's address the connection came to, and the address it came from.
    pub local: Option<SocketAddr>,
    pub from: Option<SocketAddr>,
}

/// A direct listener: its interface's name and index, its port, the flag its accept loop
/// runs while set, and its interface's addresses and prefix lengths.
struct Open {
    name: String,
    index: u32,
    port: u16,
    run: Arc<AtomicBool>,
    nets: Arc<Mutex<Vec<(IpAddr, u8)>>>,
    /// The addresses it listens on (Windows: the interface's; elsewhere none, every address
    /// of the interface).
    bound: Vec<IpAddr>,
    /// Dropped with it: its accept loop wakes and ends.
    _wake: Option<Waker>,
}

/// Wakes the `poll` of an accept loop, once, when dropped.
struct Waker(crate::sys::net::UnixStream);

impl Waker {
    /// One, and the end to poll. `None` if there can't be one: the loop then looks every
    /// [`TICK`].
    fn pair() -> (Option<Waker>, Option<crate::sys::net::UnixStream>) {
        match crate::sys::net::UnixStream::pair() {
            Ok((ours, theirs)) => (Some(Waker(ours)), Some(theirs)),
            Err(e) => {
                tracing::debug!("farm listener: no wake pipe: {e}");
                (None, None)
            }
        }
    }
}

impl Drop for Waker {
    fn drop(&mut self) {
        let _ = io::Write::write(&mut &self.0, &[1u8]);
    }
}

/// The connections the direct listeners took, while served.
#[derive(Default)]
struct Conns {
    next: u64,
    /// Each one's id, its interface's index, and a handle to end it by.
    list: Vec<(u64, u32, TcpStream)>,
}

/// The direct interfaces' listeners.
#[derive(Default)]
pub struct DirectListeners {
    /// The farm's main listener is open: set once it is bound, cleared once its sockets are
    /// closed.
    main_open: AtomicBool,
    /// Ends the main listener's accept loop.
    main_wake: Mutex<Option<Waker>>,
    open: Mutex<Vec<Open>>,
    conns: Mutex<Conns>,
    /// Interfaces a listener could not be bound to (said once each).
    told: Mutex<HashSet<String>>,
    /// Where they may be reached ([`advertised`]).
    advertised: Arc<Mutex<Vec<SocketAddr>>>,
}

impl std::fmt::Debug for DirectListeners {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.all()).finish()
    }
}

impl DirectListeners {
    /// The port of interface `name`'s listener, if it has one.
    pub fn port(&self, name: &str) -> Option<u16> {
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        open.iter().find(|o| o.name == name).map(|o| o.port)
    }

    /// Keep a handle on `tcp`, which arrived on interface `index`, until the guard drops;
    /// `None` if that interface's listener is closed (or no handle could be made).
    fn track(&self, index: u32, tcp: &TcpStream) -> Option<Tracked<'_>> {
        let handle = tcp.try_clone().ok()?;
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        if !open.iter().any(|o| o.index == index) {
            return None;
        }
        let mut c = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        c.next += 1;
        let id = c.next;
        c.list.push((id, index, handle));
        Some(Tracked { ls: self, id })
    }

    /// End every connection that arrived on interface `index`.
    fn cut(&self, index: u32) {
        let mut c = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        c.list.retain(|(_, i, tcp)| {
            if *i == index {
                crate::sys::net::end(tcp);
            }
            *i != index
        });
    }

    /// Where the direct listeners may be reached, as told in hellos and welcomes.
    pub fn addresses(&self) -> Vec<SocketAddr> {
        self.advertised
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// [`DirectListeners::addresses`], kept up to date, for links' hellos.
    pub fn shared(&self) -> Arc<Mutex<Vec<SocketAddr>>> {
        self.advertised.clone()
    }

    /// Every direct listener: its interface's name and its port.
    pub fn all(&self) -> Vec<(String, u16)> {
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        open.iter().map(|o| (o.name.clone(), o.port)).collect()
    }
}

/// A connection a direct listener took, tracked while it is served.
struct Tracked<'a> {
    ls: &'a DirectListeners,
    id: u64,
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        let mut c = self.ls.conns.lock().unwrap_or_else(|p| p.into_inner());
        c.list.retain(|(id, _, _)| *id != self.id);
    }
}

/// Connections not yet proven: per address, and each one's deadline; and those waiting for
/// their turn.
#[derive(Default)]
struct Unproven {
    per_ip: HashMap<IpAddr, usize>,
    total: usize,
    /// Deadline, a handle to close it by, and its id.
    open: Vec<(Instant, TcpStream, u64)>,
    next: u64,
    /// Accepted, in accept order: when, the connection, where from, and how it arrived.
    waiting: VecDeque<(Instant, TcpStream, SocketAddr, Arrival)>,
    waiting_per_ip: HashMap<IpAddr, usize>,
}

impl Unproven {
    fn admit(&mut self, ip: IpAddr) -> bool {
        let n = self.per_ip.get(&ip).copied().unwrap_or(0);
        if self.total >= UNPROVEN_MAX || n >= UNPROVEN_PER_ADDRESS {
            return false;
        }
        self.total += 1;
        self.per_ip.insert(ip, n + 1);
        true
    }

    fn done(&mut self, ip: IpAddr, id: u64) {
        self.total = self.total.saturating_sub(1);
        if let Some(n) = self.per_ip.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                self.per_ip.remove(&ip);
            }
        }
        self.open.retain(|(_, _, i)| *i != id);
    }

    /// Close every connection past its deadline (its thread then fails and calls `done`),
    /// and every waiting one whose time is up.
    fn sweep(&mut self) {
        let now = Instant::now();
        for (at, s, _) in &self.open {
            if *at <= now {
                crate::sys::net::end(s);
            }
        }
        while self
            .waiting
            .front()
            .is_some_and(|(at, _, _, _)| *at + PROOF_TIME <= now)
        {
            if let Some((_, _, from, _)) = self.waiting.pop_front() {
                self.unwait(from.ip());
            }
        }
    }

    /// Queue a connection over the caps for its turn; `false` when the queue is full.
    fn wait(&mut self, tcp: TcpStream, from: SocketAddr, arrival: Arrival) -> bool {
        let n = self.waiting_per_ip.get(&from.ip()).copied().unwrap_or(0);
        if self.waiting.len() >= WAITING_MAX || n >= WAITING_PER_ADDRESS {
            return false;
        }
        self.waiting_per_ip.insert(from.ip(), n + 1);
        self.waiting.push_back((Instant::now(), tcp, from, arrival));
        true
    }

    fn unwait(&mut self, ip: IpAddr) {
        if let Some(n) = self.waiting_per_ip.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                self.waiting_per_ip.remove(&ip);
            }
        }
    }

    /// The first waiting connection whose time is not up and whose address may start a
    /// handshake now, admitted, with how it arrived and its id.
    fn next_waiting(&mut self) -> Option<(TcpStream, SocketAddr, Arrival, u64)> {
        let now = Instant::now();
        let i = self.waiting.iter().position(|(at, _, from, _)| {
            *at + PROOF_TIME > now
                && self.total < UNPROVEN_MAX
                && self.per_ip.get(&from.ip()).copied().unwrap_or(0) < UNPROVEN_PER_ADDRESS
        })?;
        let (_, tcp, from, arrival) = self.waiting.remove(i)?;
        self.unwait(from.ip());
        if !self.admit(from.ip()) {
            return None;
        }
        let id = self.opened(&tcp);
        Some((tcp, from, arrival, id))
    }

    /// Move connection `id`'s deadline to `until`.
    fn extend(&mut self, id: u64, until: Instant) {
        for (at, _, i) in &mut self.open {
            if *i == id {
                *at = until;
            }
        }
    }

    /// Track an admitted connection's deadline; its id.
    fn opened(&mut self, tcp: &TcpStream) -> u64 {
        let id = self.next;
        self.next += 1;
        if let Ok(c) = tcp.try_clone() {
            self.open.push((Instant::now() + PROOF_TIME, c, id));
        }
        id
    }
}

/// A listener on `port` at every address of `ip`'s family, that family's only. With `reuse`
/// (Unix), connections of an earlier daemon still closing don't hold the port, nor does a
/// program listening on it at one address only. Linux always reuses: there a listener at one
/// address holds the port all the same, and a closing connection lets go of it only if the
/// listener that took it was made to reuse too.
fn wildcard(ip: IpAddr, port: u16, reuse: bool) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let addr = SocketAddr::new(ip, port);
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    if reuse || cfg!(target_os = "linux") {
        s.set_reuse_address(true)?;
    }
    s.bind(&addr.into())?;
    s.listen(1024)?;
    Ok(s.into())
}

/// Whether a program answers on `port` at one of this machine's addresses.
fn answered(port: u16) -> bool {
    let own = crate::net::netif::addresses().into_iter().map(|i| i.addr);
    [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ]
    .into_iter()
    .chain(own.filter(|a| !a.is_loopback() && !crate::net::netif::is_link_local(*a)))
    .any(|a| {
        TcpStream::connect_timeout(&SocketAddr::new(a, port), Duration::from_millis(250)).is_ok()
    })
}

/// Bind `port` on every interface, for IPv4 and IPv6 (one of them where the machine has no
/// other). A port another program listens on for either, at any address, is taken:
/// connections to that address would be the other program's. A taken port falls back to a free
/// one. Returns the listeners and the port.
fn bind(port: u16) -> io::Result<(Vec<TcpListener>, u16)> {
    let taken = |e: &io::Error| e.kind() == io::ErrorKind::AddrInUse;
    // IPv4 picks a free port: macOS may pick one for IPv6 that another user's program
    // listens on at an IPv4 address.
    let try_port = |port: u16, reuse: bool| -> io::Result<(Vec<TcpListener>, u16)> {
        let v4 = wildcard(Ipv4Addr::UNSPECIFIED.into(), port, reuse);
        let port = match &v4 {
            Ok(l) => l.local_addr()?.port(),
            Err(_) => port,
        };
        let out = match (v4, wildcard(Ipv6Addr::UNSPECIFIED.into(), port, reuse)) {
            (Ok(a), Ok(b)) => vec![a, b],
            (Err(e), _) | (_, Err(e)) if taken(&e) => return Err(e),
            (Ok(l), Err(_)) | (Err(_), Ok(l)) => vec![l],
            (Err(e), Err(_)) => return Err(e),
        };
        let port = out[0].local_addr()?.port();
        Ok((out, port))
    };
    if port != 0 {
        let mut r = try_port(port, false);
        if cfg!(unix) && matches!(&r, Err(e) if taken(e)) && !answered(port) {
            r = try_port(port, true);
        }
        match r {
            Err(e) if taken(&e) => {
                tracing::info!("farm port {port} is taken: using a free port");
            }
            r => return r,
        }
    }
    let mut r = try_port(0, false);
    for _ in 0..16 {
        if !matches!(&r, Err(e) if taken(e)) {
            break;
        }
        r = try_port(0, false);
    }
    r
}

/// A listening socket for `addr`, bound to the interface with index `index` before it binds.
fn bound_listener(addr: SocketAddr, index: u32) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if addr.is_ipv6() {
        s.set_only_v6(true)?;
    }
    crate::net::direct::bind_socket(&s, addr.is_ipv6(), index)?;
    s.set_reuse_address(true)?;
    s.bind(&addr.into())?;
    s.listen(128)?;
    Ok(s.into())
}

/// Listeners bound to the interface with index `index`, IPv6 and IPv4, on one free port.
/// Returns them and the port.
#[cfg(unix)]
fn bind_direct(index: u32) -> io::Result<(Vec<TcpListener>, u16)> {
    let v6 = |port| bound_listener(SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), port), index);
    let v4 = |port| bound_listener(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port), index);
    let mut last = None;
    for _ in 0..8 {
        let a = match v6(0) {
            Ok(a) => a,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(_) => {
                let b = v4(0)?;
                let port = b.local_addr()?.port();
                return Ok((vec![b], port));
            }
        };
        let port = a.local_addr()?.port();
        match v4(port) {
            Ok(b) => return Ok((vec![a, b], port)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AddrInUse)))
}

/// The addresses a direct listener binds on the interface whose addresses are `addrs`:
/// Windows, where binding a socket to an interface steers only what it sends, each of them,
/// IPv6 first; elsewhere none (the listener binds the interface itself).
fn direct_bind_addrs(addrs: &[(IpAddr, u8)]) -> Vec<IpAddr> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut v: Vec<IpAddr> = (addrs.iter())
        .map(|(a, _)| *a)
        .filter(|a| !a.is_unspecified())
        .collect();
    v.sort_by_key(|a| (a.is_ipv4(), *a));
    v.dedup();
    v
}

/// Listeners on each of `addrs` ([`direct_bind_addrs`]) of the interface with index `index`,
/// on one free port: Windows. An address that can't be bound (not ready yet) is left out.
/// Returns them and the port.
#[cfg(windows)]
fn bind_direct(index: u32, addrs: &[IpAddr]) -> io::Result<(Vec<TcpListener>, u16)> {
    let at = |ip: IpAddr, port: u16| match ip {
        IpAddr::V6(v6) => {
            let link_local = v6.segments()[0] & 0xffc0 == 0xfe80;
            SocketAddr::V6(std::net::SocketAddrV6::new(
                v6,
                port,
                0,
                if link_local { index } else { 0 },
            ))
        }
        IpAddr::V4(_) => SocketAddr::new(ip, port),
    };
    let mut last = None;
    for _ in 0..8 {
        let mut out = Vec::new();
        let mut port = 0;
        let mut clash = None;
        for &ip in addrs {
            match bound_listener(at(ip, port), index) {
                Ok(l) => {
                    if port == 0 {
                        port = l.local_addr()?.port();
                    }
                    out.push(l);
                }
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && port != 0 => {
                    clash = Some(e);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        match clash {
            Some(e) => last = Some(e),
            None if !out.is_empty() => return Ok((out, port)),
            None => break,
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AddrNotAvailable)))
}

/// Close the farm listener and the direct listeners now, and wait (at most a second) until
/// the farm port is free: another daemon on this machine may bind it.
pub fn close(state: &Arc<State>) {
    if state.farm_port.swap(0, Ordering::Relaxed) == 0 {
        return;
    }
    let wake = (state.direct_listeners.main_wake.lock())
        .unwrap_or_else(|p| p.into_inner())
        .take();
    drop(wake);
    refresh_direct(state);
    let until = Instant::now() + Duration::from_secs(1);
    while state.direct_listeners.main_open.load(Ordering::Relaxed) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Start listening on `port`: the accept loop runs on a thread of its own until the daemon
/// drains or is gone. The direct interfaces' listeners open too. Returns the port.
pub fn start(state: &Arc<State>, port: u16) -> io::Result<u16> {
    let (listeners, port) = bind(port)?;
    for l in &listeners {
        l.set_nonblocking(true)?;
    }
    state.farm_port.store(port, Ordering::Relaxed);
    let file = state.paths.dir.join(PORT_FILE);
    if let Err(e) = std::fs::write(&file, format!("{port}\n")) {
        tracing::warn!("writing {}: {e}", file.display());
    }
    let weak = Arc::downgrade(state);
    state
        .direct_listeners
        .main_open
        .store(true, Ordering::Relaxed);
    let (waker, woken) = Waker::pair();
    *(state.direct_listeners.main_wake.lock()).unwrap_or_else(|p| p.into_inner()) = waker;
    let accepting = std::thread::Builder::new()
        .name("mmrc-farm-listen".into())
        .spawn(move || {
            // The listeners are closed when it returns.
            accept_loop(weak.clone(), listeners, Listening::Main, woken);
            if let Some(st) = weak.upgrade() {
                st.direct_listeners
                    .main_open
                    .store(false, Ordering::Relaxed);
            }
        });
    if let Err(e) = accepting {
        // Nobody listens on the port.
        state.farm_port.store(0, Ordering::Relaxed);
        let listeners = &state.direct_listeners;
        listeners.main_open.store(false, Ordering::Relaxed);
        *(listeners.main_wake.lock()).unwrap_or_else(|p| p.into_inner()) = None;
        return Err(e);
    }
    tracing::info!("farm connections on port {port}");
    refresh_direct(state);
    let weak = Arc::downgrade(state);
    std::thread::Builder::new()
        .name("mmrc-netwatch".into())
        .spawn(move || watch(weak))?;
    Ok(port)
}

/// What the watcher compares: each interface address, whether its interface is direct, and
/// that interface's index.
fn interfaces_now() -> Vec<(String, IpAddr, bool, u32)> {
    watched(crate::net::netif::addresses())
}

/// [`interfaces_now`] of interface addresses `ifs`.
fn watched(ifs: Vec<IfAddr>) -> Vec<(String, IpAddr, bool, u32)> {
    let mut v: Vec<(String, IpAddr, bool, u32)> = (ifs.into_iter())
        .map(|a| (a.name, a.addr, a.direct, a.index))
        .collect();
    v.sort();
    v
}

/// The direct interfaces' entries of [`interfaces_now`] list `v`.
fn direct_part(v: &[(String, IpAddr, bool, u32)]) -> Vec<&(String, IpAddr, bool, u32)> {
    v.iter().filter(|x| x.2).collect()
}

/// Every [`WATCH_EVERY`] until the farm listener closes: when the interfaces changed (a
/// cable in or out), the direct listeners follow and every peer link is retried at once, its
/// failed addresses forgotten; a change of the direct interfaces or their cables is noted
/// ([`crate::net::direct::changed`]). A cable pulled from a direct interface ends the
/// connections over it, dialed and taken, at once.
fn watch(state: Weak<State>) {
    let mut last = interfaces_now();
    let mut live = crate::net::direct::live();
    loop {
        std::thread::sleep(WATCH_EVERY);
        let Some(st) = state.upgrade() else { return };
        if st.farm_port.load(Ordering::Relaxed) == 0 || st.conns.draining() {
            refresh_direct(&st);
            return;
        }
        let now = interfaces_now();
        let live_now = crate::net::direct::live();
        let gone: Vec<u32> = (live.iter())
            .filter(|i| !live_now.contains(i))
            .copied()
            .collect();
        if !gone.is_empty() {
            tracing::debug!("a direct cable was pulled: interfaces {gone:?}");
            crate::net::direct::cut_dialed(&gone);
            for &i in &gone {
                st.direct_listeners.cut(i);
            }
        }
        let changed = live_now != live;
        live = live_now;
        if now != last || changed {
            if changed || direct_part(&now) != direct_part(&last) {
                crate::net::direct::changed();
            }
            last = now;
            tracing::debug!("the network interfaces changed");
            refresh_direct(&st);
            st.peers.nudge();
        }
    }
}

/// Open a listener for each direct interface with an address that has none, and close those
/// of the interfaces that are gone or have no address; then write [`DIRECT_PORTS_FILE`] (removed
/// while none is open). With no farm listener (or a drain), every direct listener closes, and
/// the connections it took stay: the jobs on them end first.
pub fn refresh_direct(state: &Arc<State>) {
    let listening = state.farm_port.load(Ordering::Relaxed) != 0 && !state.conns.draining();
    let ifs = if listening {
        crate::net::netif::addresses()
    } else {
        Vec::new()
    };
    let mut want: Vec<(String, u32)> = Vec::new();
    for a in &ifs {
        if a.direct && a.index != 0 && !want.iter().any(|(n, _)| *n == a.name) {
            want.push((a.name.clone(), a.index));
        }
    }
    let nets_of = |name: &str| -> Vec<(IpAddr, u8)> {
        (ifs.iter())
            .filter(|a| a.name == name)
            .map(|a| (a.addr, a.prefix))
            .collect()
    };
    let ls = &state.direct_listeners;
    let mut open = ls.open.lock().unwrap_or_else(|p| p.into_inner());
    open.retain(|o| {
        let keep = want.iter().any(|(n, i)| *n == o.name && *i == o.index)
            && o.bound == direct_bind_addrs(&nets_of(&o.name));
        if keep {
            *o.nets.lock().unwrap_or_else(|p| p.into_inner()) = nets_of(&o.name);
        } else {
            o.run.store(false, Ordering::Relaxed);
            if listening {
                ls.cut(o.index);
            }
        }
        keep
    });
    for (name, index) in want {
        if open.iter().any(|o| o.name == name) {
            continue;
        }
        let bound = direct_bind_addrs(&nets_of(&name));
        #[cfg(unix)]
        let made = bind_direct(index);
        #[cfg(windows)]
        let made = bind_direct(index, &bound);
        let (listeners, port) = match made.and_then(|(l, port)| {
            for x in &l {
                x.set_nonblocking(true)?;
            }
            Ok((l, port))
        }) {
            Ok(x) => x,
            Err(e) => {
                if ls
                    .told
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(name.clone())
                {
                    tracing::info!(
                        "direct link {name}: no listener of its own ({e}); connections over it \
                         are asked for the PIN"
                    );
                }
                continue;
            }
        };
        let run = Arc::new(AtomicBool::new(true));
        let nets = Arc::new(Mutex::new(nets_of(&name)));
        let weak = Arc::downgrade(state);
        let how = Listening::Direct {
            name: name.clone(),
            index,
            run: run.clone(),
            nets: nets.clone(),
        };
        let (waker, woken) = Waker::pair();
        let spawned = std::thread::Builder::new()
            .name("mmrc-farm-direct".into())
            .spawn(move || accept_loop(weak, listeners, how, woken));
        if let Err(e) = spawned {
            tracing::warn!("direct link {name}: no thread for its listener: {e}");
            continue;
        }
        tracing::info!("direct link {name}: farm connections on port {port}");
        open.push(Open {
            name,
            index,
            port,
            run,
            nets,
            bound,
            _wake: waker,
        });
    }
    let text: String = (open.iter())
        .map(|o| format!("{} {}\n", o.name, o.port))
        .collect();
    let port_of = |name: &str| open.iter().find(|o| o.name == name).map(|o| o.port);
    *ls.advertised.lock().unwrap_or_else(|p| p.into_inner()) = advertised(&ifs, port_of);
    drop(open);
    let file = state.paths.dir.join(DIRECT_PORTS_FILE);
    let r = if text.is_empty() {
        std::fs::remove_file(&file).or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        })
    } else {
        std::fs::write(&file, text)
    };
    if let Err(e) = r {
        tracing::warn!("writing {}: {e}", file.display());
    }
}

/// Where this machine's direct listeners may be reached: each address of a direct interface
/// `ifs` lists, at the port `port_of` gives that interface (none: left out), IPv6 first.
pub fn advertised(ifs: &[IfAddr], port_of: impl Fn(&str) -> Option<u16>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = (ifs.iter())
        .filter(|i| i.direct && !i.addr.is_unspecified())
        .filter_map(|i| Some(SocketAddr::new(i.addr, port_of(&i.name)?)))
        .collect();
    out.sort_by_key(|a| a.is_ipv4());
    out.dedup();
    out
}

/// Whether `from` is on the link of an interface whose addresses and prefix lengths are
/// `nets`: a link-local address, or one in the subnet of one of them.
pub fn on_link(from: IpAddr, nets: &[(IpAddr, u8)]) -> bool {
    let ip = from.to_canonical();
    crate::net::netif::is_link_local(ip)
        || (nets.iter()).any(|(a, p)| *p > 0 && crate::net::netif::same_subnet(*a, ip, *p))
}

/// Which listener an accept loop serves.
enum Listening {
    Main,
    /// A direct interface's, named `name` (index `index`, addresses and prefix lengths
    /// `nets`), open while `run` is set.
    Direct {
        name: String,
        index: u32,
        run: Arc<AtomicBool>,
        nets: Arc<Mutex<Vec<(IpAddr, u8)>>>,
    },
}

impl Listening {
    /// How a connection from `from`, accepted at local address `local`, arrived: direct when
    /// it came to a direct listener, at one of that interface's own addresses, from that
    /// interface's link ([`on_link`]).
    fn arrival(&self, from: SocketAddr, local: Option<SocketAddr>) -> Arrival {
        match self {
            Listening::Main => Arrival::default(),
            Listening::Direct { index, nets, .. } => {
                let nets = nets.lock().unwrap_or_else(|p| p.into_inner());
                let at_its_address = local.is_some_and(|l| {
                    let ip = l.ip().to_canonical();
                    let scope_fits = match l {
                        SocketAddr::V6(v6) => v6.scope_id() == 0 || v6.scope_id() == *index,
                        SocketAddr::V4(_) => true,
                    };
                    scope_fits && nets.iter().any(|(a, _)| a.to_canonical() == ip)
                });
                if at_its_address && on_link(from.ip(), &nets) {
                    Arrival {
                        direct: true,
                        index: *index,
                        ..Arrival::default()
                    }
                } else {
                    Arrival::default()
                }
            }
        }
    }
}

/// Accept from `listeners` until they are to close: `woken` is readable then ([`Waker`]).
fn accept_loop(
    state: Weak<State>,
    listeners: Vec<TcpListener>,
    how: Listening,
    woken: Option<crate::sys::net::UnixStream>,
) {
    let unproven = Arc::new(Mutex::new(Unproven::default()));
    let mut fds: Vec<crate::sys::net::pollfd> = listeners
        .iter()
        .map(|l| crate::sys::net::entry(crate::sys::net::raw(l), crate::sys::net::POLLIN))
        .collect();
    if let Some(w) = &woken {
        let w = crate::sys::net::raw(w);
        fds.push(crate::sys::net::entry(w, crate::sys::net::POLLIN));
    }
    let mut told = false;
    loop {
        {
            let Some(st) = state.upgrade() else { return };
            if matches!(how, Listening::Main) {
                st.opts.hooks.count("farm_listen_pass");
            }
            let closed = told || st.conns.draining() || st.farm_port.load(Ordering::Relaxed) == 0;
            match &how {
                Listening::Main if closed => {
                    st.farm_port.store(0, Ordering::Relaxed);
                    tracing::info!("farm listener closed");
                    return;
                }
                Listening::Direct { name, run, .. } if closed || !run.load(Ordering::Relaxed) => {
                    run.store(false, Ordering::Relaxed);
                    tracing::info!("direct link {name}: listener closed");
                    return;
                }
                _ => {}
            }
        }
        unproven.lock().unwrap_or_else(|p| p.into_inner()).sweep();
        if let Some(st) = state.upgrade() {
            start_waiting(&st, &unproven);
        }
        // No connection with a deadline (only this thread adds one then): asleep until one
        // comes, or the listener is to close.
        let idle = {
            let u = unproven.lock().unwrap_or_else(|p| p.into_inner());
            u.open.is_empty() && u.waiting.is_empty()
        };
        let ms = if idle && woken.is_some() {
            -1
        } else {
            i32::try_from(TICK.as_millis()).unwrap_or(250)
        };
        if !matches!(crate::sys::net::poll(&mut fds, ms), Ok(n) if n > 0) {
            continue;
        }
        if fds.len() > listeners.len() && fds[listeners.len()].revents != 0 {
            told = true;
            continue;
        }
        for l in &listeners {
            loop {
                match l.accept() {
                    Ok((tcp, from)) => {
                        let Some(st) = state.upgrade() else { return };
                        let mut arrival = how.arrival(from, tcp.local_addr().ok());
                        arrival.local = tcp.local_addr().ok();
                        arrival.from = Some(from);
                        take(&st, tcp, from, arrival, &unproven);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        tracing::warn!("farm listener: accept: {e}");
                        std::thread::sleep(TICK);
                        break;
                    }
                }
            }
        }
    }
}

/// One accepted connection: counted while unproven, then served on a thread of its own; over
/// the caps, queued for its turn.
fn take(
    state: &Arc<State>,
    tcp: TcpStream,
    from: SocketAddr,
    arrival: Arrival,
    unproven: &Arc<Mutex<Unproven>>,
) {
    let ip = from.ip();
    let id = {
        let mut u = unproven.lock().unwrap_or_else(|p| p.into_inner());
        if !u.admit(ip) {
            if !u.wait(tcp, from, arrival) {
                crate::log::limited("farm_unproven_cap", |n| {
                    tracing::info!(
                        "farm listener: too many unproven connections; refused one from \
                         {ip}{}",
                        crate::log::more(n)
                    )
                });
            }
            return;
        }
        u.opened(&tcp)
    };
    spawn_serve(state, tcp, from, arrival, unproven, id);
}

/// Serve admitted connection `id` on a thread of its own.
fn spawn_serve(
    state: &Arc<State>,
    tcp: TcpStream,
    from: SocketAddr,
    arrival: Arrival,
    unproven: &Arc<Mutex<Unproven>>,
    id: u64,
) {
    let ip = from.ip();
    let st = state.clone();
    let un = unproven.clone();
    let spawned = std::thread::Builder::new()
        .name("mmrc-farm-conn".into())
        .spawn(move || serve(&st, tcp, from, arrival, &un, id));
    if let Err(e) = spawned {
        tracing::warn!("farm listener: no thread for a connection: {e}");
        unproven
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .done(ip, id);
    }
}

/// Start the waiting connections that may start now.
fn start_waiting(state: &Arc<State>, unproven: &Arc<Mutex<Unproven>>) {
    loop {
        let next = unproven
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .next_waiting();
        let Some((tcp, from, arrival, id)) = next else {
            return;
        };
        spawn_serve(state, tcp, from, arrival, unproven, id);
    }
}

/// The turn of admitted connection `id`, given up when dropped, also as its thread panics; the
/// waiting connections that may start then do.
struct Turn<'a> {
    state: &'a Arc<State>,
    unproven: &'a Arc<Mutex<Unproven>>,
    ip: IpAddr,
    id: u64,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.unproven
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .done(self.ip, self.id);
        start_waiting(self.state, self.unproven);
    }
}

fn serve(
    state: &Arc<State>,
    tcp: TcpStream,
    from: SocketAddr,
    arrival: Arrival,
    unproven: &Arc<Mutex<Unproven>>,
    id: u64,
) {
    let turn = Turn {
        state,
        unproven,
        ip: from.ip(),
        id,
    };
    let admit = |k: &_, i| match i {
        Intent::Ask | Intent::PrivateJoin if !state.membership.view().is_member(k) => {
            crate::farm::nearby::admit_stranger(state, from.ip())
        }
        Intent::Join | Intent::Token => crate::farm::join::admit_joiner(state, k, i),
        _ => state.membership.admit(k, i),
    };
    // A direct arrival is served only while its listener is open, and ends when it closes.
    let tracked = (arrival.direct)
        .then(|| state.direct_listeners.track(arrival.index, &tcp))
        .flatten();
    if arrival.direct && tracked.is_none() {
        let _ = tcp.shutdown(std::net::Shutdown::Both);
    }
    // Accepted from a non-blocking listener: blocking from here on (with timeouts).
    let res = tcp
        .set_nonblocking(false)
        .and_then(|()| tls::accept(tcp, state.membership.identity(), PROOF_TIME, &admit));
    // A join, token or question exchange (open to strangers) keeps its turn until it ends,
    // within its own deadline; every other connection gives its turn up once proven.
    let exchange = matches!(
        res,
        Ok((
            _,
            _,
            Intent::Join | Intent::Token | Intent::Ask | Intent::PrivateJoin
        ))
    );
    let _turn = if exchange {
        unproven
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(id, Instant::now() + EXCHANGE_TIME);
        Some(turn)
    } else {
        drop(turn);
        None
    };
    let (stream, key, intent) = match res {
        Ok(x) => x,
        Err(e) => {
            tracing::debug!("farm connection from {from}: {e}");
            return;
        }
    };
    let _ = stream.sock.set_read_timeout(None);
    let _ = stream.sock.set_write_timeout(None);
    match intent {
        Intent::Peer => {
            let tls::ServerStream { conn, sock, .. } = stream;
            let unix =
                match crate::net::bridge::spawn(rustls::Connection::Server(conn), sock, Vec::new())
                {
                    Ok(u) => u,
                    Err(e) => {
                        tracing::warn!("farm connection from {from}: bridging: {e}");
                        return;
                    }
                };
            let relayed = crate::daemon::control::Relayed { key, from, arrival };
            if let Err(e) = crate::daemon::control::handle_relayed(state, unix, relayed) {
                tracing::debug!("farm session from {from}: {e:#}");
            }
        }
        other => {
            crate::farm::exchange::serve(state, stream, key, other, from, arrival);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection whose thread panics gives its turn up: its address may connect again.
    #[test]
    fn a_panicking_connection_gives_its_turn_up() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&paths.dir).unwrap();
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let cfg = crate::config::Config::default();
        let state = Arc::new(State::new(&paths, cfg, opts));
        let unproven = Arc::new(Mutex::new(Unproven::default()));
        let ip = IpAddr::from(Ipv4Addr::LOCALHOST);
        let l = TcpListener::bind((ip, 0)).unwrap();
        let tcp = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let id = {
            let mut u = unproven.lock().unwrap();
            assert!(u.admit(ip));
            u.opened(&tcp)
        };
        let (st, un) = (state.clone(), unproven.clone());
        let served = std::thread::spawn(move || {
            let _turn = Turn {
                state: &st,
                unproven: &un,
                ip,
                id,
            };
            panic!("on purpose");
        });
        assert!(served.join().is_err());
        let u = unproven.lock().unwrap();
        assert_eq!((u.total, u.open.len()), (0, 0));
        assert!(u.per_ip.is_empty());
    }

    /// A client that takes seconds to begin its handshake (a machine busy with builds) is
    /// still answered, not cut off.
    #[test]
    fn a_slow_client_is_answered() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let opts = crate::daemon::server::Options::for_paths(&p);
        let st = Arc::new(State::new(&p, crate::config::Config::default(), opts));
        let port = start(&st, 0).unwrap();
        let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        std::thread::sleep(Duration::from_secs(7));
        let stranger = crate::net::identity::Identity::generate();
        let e = tls::connect_over(tcp, &stranger, Intent::Peer, Duration::from_secs(60))
            .expect_err("a stranger is refused");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        close(&st);
    }

    /// Whether a connection to 127.0.0.1 at `l`'s port is accepted by `l` within a second.
    fn takes_loopback(l: &TcpListener) -> bool {
        let at = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), l.local_addr().unwrap().port());
        l.set_nonblocking(true).unwrap();
        let Ok(_c) = TcpStream::connect_timeout(&at, Duration::from_secs(1)) else {
            return false;
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if l.accept().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    /// The farm listener sleeps while nobody connects, and closes at once when told to.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn an_idle_farm_listener_sleeps() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let opts = crate::daemon::server::Options::for_paths(&p);
        let st = Arc::new(State::new(&p, crate::config::Config::default(), opts));
        start(&st, 0).unwrap();
        std::thread::sleep(Duration::from_secs(2));
        let passes = st.opts.hooks.counted("farm_listen_pass");
        assert!(passes <= 2, "{passes} passes in 2 s with no connection");
        let began = Instant::now();
        close(&st);
        assert!(!st.direct_listeners.main_open.load(Ordering::Relaxed));
        assert!(
            began.elapsed() < Duration::from_millis(900),
            "{:?}",
            began.elapsed()
        );
    }

    /// An interface made again under its name, with its address (a cable out and in between
    /// two looks), is a change: its listener is bound to the interface that went.
    #[test]
    fn an_interface_made_again_is_a_change() {
        let a = |index| IfAddr {
            name: "thunderbolt0".into(),
            addr: "fe80::1".parse().unwrap(),
            prefix: 64,
            loopback: false,
            direct: true,
            index,
            vpn: None,
        };
        assert_eq!(watched(vec![a(7)]), watched(vec![a(7)]));
        assert_ne!(watched(vec![a(7)]), watched(vec![a(8)]));
    }

    /// The farm's listeners take connections to the machine's loopback addresses on the port
    /// they report; a port another program listens on at one address only (IPv4 or IPv6) is
    /// taken, and the farm's are on another.
    #[cfg(unix)]
    #[test]
    fn a_port_held_at_one_address_is_taken() {
        let answers = |ls: &[TcpListener], at: SocketAddr| {
            let _c = TcpStream::connect(at).unwrap();
            for l in ls {
                l.set_nonblocking(true).unwrap();
            }
            let until = Instant::now() + Duration::from_secs(60);
            while Instant::now() < until {
                if ls.iter().any(|l| l.accept().is_ok()) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };
        for held_at in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(held) = TcpListener::bind(held_at) else {
                assert!(held_at.starts_with('['), "no IPv4 loopback");
                continue;
            };
            let at = held.local_addr().unwrap();
            let (ls, port) = bind(at.port()).unwrap();
            assert_ne!(port, at.port(), "{at} is another program's");
            assert!(ls.iter().all(|l| l.local_addr().unwrap().port() == port));
            assert!(answers(&ls, SocketAddr::new(at.ip(), port)));
        }
        // Freed while a connection it took is still closing: the port is free.
        let (ls, port) = bind(0).unwrap();
        let at = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let c = TcpStream::connect(at).unwrap();
        let taken = ls.iter().find_map(|l| l.accept().ok()).unwrap();
        drop(taken);
        drop(ls);
        drop(c);
        assert_eq!(bind(port).unwrap().1, port);
    }

    /// A connection is tracked (and so ended when its listener closes) only while its direct
    /// listener is open: one served after the listener closed is not taken.
    #[test]
    fn a_connection_is_tracked_only_while_its_listener_is_open() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let ls = DirectListeners::default();
        assert!(ls.track(9, &c).is_none(), "no listener on interface 9");
        ls.open.lock().unwrap().push(Open {
            name: "bridge0".into(),
            index: 9,
            port: 1,
            run: Arc::new(AtomicBool::new(true)),
            nets: Arc::default(),
            bound: Vec::new(),
            _wake: None,
        });
        let t = ls.track(9, &c).expect("its listener is open");
        assert_eq!(ls.conns.lock().unwrap().list.len(), 1);
        drop(t);
        assert!(ls.conns.lock().unwrap().list.is_empty());
        assert!(ls.track(4, &c).is_none());
    }

    /// A connection to a direct listener is direct only from that interface's link: a
    /// link-local address or one in its subnet; one routed in from another network by the
    /// machine on the other end is not.
    #[test]
    fn a_direct_listener_counts_only_connections_from_its_link() {
        let at = |s: &str| -> SocketAddr { s.parse().unwrap() };
        let how = Listening::Direct {
            name: "bridge0".into(),
            index: 9,
            run: Arc::new(AtomicBool::new(true)),
            nets: Arc::new(Mutex::new(vec![
                ("192.168.2.2".parse().unwrap(), 24),
                ("fe80::1".parse().unwrap(), 64),
            ])),
        };
        let direct = Arrival {
            local: None,
            from: None,
            direct: true,
            index: 9,
        };
        let (v4, v6) = (Some(at("192.168.2.2:47811")), Some(at("[fe80::1%9]:47811")));
        assert_eq!(how.arrival(at("192.168.2.1:50000"), v4), direct);
        assert_eq!(how.arrival(at("169.254.7.8:50000"), v4), direct);
        assert_eq!(how.arrival(at("[fe80::2%9]:50000"), v6), direct);
        assert_eq!(
            how.arrival(at("192.168.1.30:50000"), v4),
            Arrival::default()
        );
        assert_eq!(
            how.arrival(at("[2001:db8::7]:50000"), v6),
            Arrival::default()
        );
        assert_eq!(
            Listening::Main.arrival(at("[fe80::2%9]:1"), v6),
            Arrival::default()
        );
        // Accepted at an address that is not the interface's own, on another interface's
        // scope, or at one not known: not direct, whoever dialed.
        let not = Arrival::default();
        assert_eq!(
            how.arrival(at("192.168.2.1:50000"), Some(at("192.168.1.5:47811"))),
            not
        );
        assert_eq!(
            how.arrival(at("[fe80::2%9]:50000"), Some(at("[fe80::1%4]:47811"))),
            not
        );
        assert_eq!(how.arrival(at("192.168.2.1:50000"), None), not);
        assert!(!on_link(
            "10.1.2.3".parse().unwrap(),
            &[("10.0.0.1".parse().unwrap(), 0)]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_direct_listener_takes_only_its_own_interface() {
        let lo = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let index = crate::net::direct::index_of(lo);
        let ours = match bound_listener("0.0.0.0:0".parse().unwrap(), index) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        assert!(takes_loopback(&ours));
        let Some((other, i)) = crate::net::netif::addresses()
            .into_iter()
            .find(|a| !a.loopback && a.index != 0)
            .map(|a| (a.name, a.index))
        else {
            return;
        };
        let theirs = bound_listener("0.0.0.0:0".parse().unwrap(), i).unwrap();
        assert!(
            !takes_loopback(&theirs),
            "{other}'s listener took a loopback connection"
        );
    }
}
