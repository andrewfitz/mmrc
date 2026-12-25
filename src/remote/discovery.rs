//! Announcing this machine on the local network with Bonjour, and browsing for the others.
//!
//! Every daemon registers `_mmrc._tcp` under a random instance name per start, on its farm
//! port, with a TXT record of [`Announcement`]: the protocol, whether it is fresh or inviting,
//! and a farm tag (a keyed hash of a random nonce under the farm's tag secret) with the nonce.
//! No host name, build or stable id: nobody outside the farm can tell two announcements of one
//! machine apart, or link one to a farm. Each instance resolved is handed to the daemon, which
//! connects to the ones of its own farm and keeps the others for setup and the network
//! question.
//!
//! The mDNS backend (`mdns-sd`, pure Rust) needs the `discovery` feature. Test builds can
//! use a shared directory instead (`MMRC_TEST_BONJOUR`): each daemon writes its announcement
//! there as a file and reads the others'.

use std::io;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

/// The service type every mmrc daemon registers and browses.
pub const SERVICE_TYPE: &str = "_mmrc._tcp.local.";

/// The service type test builds use instead, so a test daemon is never seen by a real one,
/// nor a real one by a test.
#[cfg(any(test, feature = "test-hooks"))]
pub const TEST_SERVICE_TYPE: &str = "_mmrc-test._tcp.local.";

#[cfg(any(test, feature = "test-hooks"))]
const ACTIVE_SERVICE_TYPE: &str = TEST_SERVICE_TYPE;
#[cfg(not(any(test, feature = "test-hooks")))]
const ACTIVE_SERVICE_TYPE: &str = SERVICE_TYPE;

/// The service type this build registers and browses.
pub fn service_type() -> &'static str {
    ACTIVE_SERVICE_TYPE
}

/// How long dropping a [`Discovery`] waits for its unregistration to go out.
#[cfg_attr(not(feature = "discovery"), allow(dead_code))]
const UNREGISTER_WAIT: Duration = Duration::from_secs(1);

/// What a daemon's TXT record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    /// Its peer protocol (`p`).
    pub protocol: u32,
    /// It is alone in its farm (`f` holds `f`).
    pub fresh: bool,
    /// It has a join code open (`f` holds `i`).
    pub inviting: bool,
    /// A random nonce (`n`) and the farm tag of it (`t`).
    pub nonce: [u8; 16],
    pub tag: [u8; 16],
}

impl Announcement {
    /// An announcement with a fresh nonce, tagged with `key`.
    pub fn new(protocol: u32, fresh: bool, inviting: bool, key: &[u8; 32]) -> Announcement {
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).expect("the OS random source");
        Announcement {
            protocol,
            fresh,
            inviting,
            nonce,
            tag: crate::farm::secret::tag(key, &nonce),
        }
    }

    /// Whether it was tagged with `key`.
    pub fn tagged_with(&self, key: &[u8; 32]) -> bool {
        crate::farm::secret::tag(key, &self.nonce) == self.tag
    }

    /// Its TXT properties.
    pub fn properties(&self) -> Vec<(String, String)> {
        let mut flags = String::new();
        if self.fresh {
            flags.push('f');
        }
        if self.inviting {
            flags.push('i');
        }
        vec![
            ("p".into(), self.protocol.to_string()),
            ("f".into(), flags),
            ("n".into(), crate::net::identity::hex(&self.nonce)),
            ("t".into(), crate::net::identity::hex(&self.tag)),
        ]
    }

    /// The announcement `props` make; `None` unless `p`, `n` and `t` are there and well formed.
    pub fn parse(props: &[(String, String)]) -> Option<Announcement> {
        let get = |k: &str| {
            props
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        let bytes16 =
            |s: &str| -> Option<[u8; 16]> { crate::net::identity::unhex(s)?.try_into().ok() };
        let flags = get("f").unwrap_or("");
        Some(Announcement {
            protocol: get("p")?.parse().ok()?,
            fresh: flags.contains('f'),
            inviting: flags.contains('i'),
            nonce: bytes16(get("n")?)?,
            tag: bytes16(get("t")?)?,
        })
    }
}

/// Another daemon's announcement, as resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    /// Its instance's full name.
    pub name: String,
    /// Where it listens.
    pub addrs: Vec<SocketAddr>,
    pub ann: Announcement,
}

/// What the browse thread reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Seen {
    /// An instance (not this daemon's) resolved, or changed.
    Found(Instance),
    /// The instance with this full name left (its goodbye, or its records expired).
    Gone(String),
}

/// A random instance name, `mmrc-` and 16 hex digits.
#[cfg(any(test, feature = "discovery", feature = "test-hooks"))]
fn random_instance() -> String {
    let mut b = [0u8; 8];
    getrandom::getrandom(&mut b).expect("the OS random source");
    format!("mmrc-{}", crate::net::identity::hex(&b))
}

/// Where the announcement is made.
enum Backend {
    #[allow(dead_code)]
    Off,
    #[cfg(feature = "discovery")]
    Mdns(mdns::Mdns),
    #[cfg(feature = "test-hooks")]
    Dir(dir::Dir),
}

/// Browsing, and announcing while [`Discovery::announce`] says so; dropping it withdraws the
/// announcement and stops browsing.
pub struct Discovery {
    backend: Backend,
    /// The announcement registered now (`None`: none).
    current: Mutex<Option<Announcement>>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discovery")
            .field("announcing", &self.announcing())
            .finish()
    }
}

impl Discovery {
    /// Whether an announcement is registered now.
    pub fn announcing(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
    }

    /// The announcement registered now.
    pub fn current(&self) -> Option<Announcement> {
        self.current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Announce `ann` (replacing any other), or withdraw the announcement (`None`). Nothing
    /// if it already is as asked.
    pub fn announce(&self, ann: Option<Announcement>) -> io::Result<()> {
        let mut now = self.current.lock().unwrap_or_else(|p| p.into_inner());
        if *now == ann {
            return Ok(());
        }
        match &self.backend {
            Backend::Off => {}
            #[cfg(feature = "discovery")]
            Backend::Mdns(m) => m.set(ann.as_ref())?,
            #[cfg(feature = "test-hooks")]
            Backend::Dir(d) => d.set(ann.as_ref())?,
        }
        *now = ann;
        Ok(())
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.announce(None);
    }
}

/// Browse for other daemons (each one resolved, changed or gone is passed to `on_seen`, from
/// a thread of its own) and be ready to announce this one on `port`. Nothing is announced
/// until [`Discovery::announce`]. Test builds use the directory `test_dir` (or
/// `MMRC_TEST_BONJOUR`) instead of Bonjour when one is given.
pub fn start(
    port: u16,
    test_dir: Option<std::path::PathBuf>,
    on_seen: Box<dyn Fn(Seen) + Send>,
) -> io::Result<Discovery> {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = test_dir.or_else(|| std::env::var_os("MMRC_TEST_BONJOUR").map(Into::into)) {
        return Ok(Discovery {
            backend: Backend::Dir(dir::Dir::start(d, random_instance(), port, on_seen)?),
            current: Mutex::new(None),
        });
    }
    #[cfg(not(feature = "test-hooks"))]
    let _ = test_dir;
    #[cfg(feature = "discovery")]
    {
        Ok(Discovery {
            backend: Backend::Mdns(mdns::Mdns::start(random_instance(), port, on_seen)?),
            current: Mutex::new(None),
        })
    }
    #[cfg(not(feature = "discovery"))]
    {
        let _ = (port, on_seen);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this build has no Bonjour (the discovery feature is off)",
        ))
    }
}

#[cfg(feature = "discovery")]
mod mdns {
    use super::{Announcement, Instance, Seen, UNREGISTER_WAIT, service_type};
    use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
    use std::io;
    use std::net::SocketAddr;

    pub struct Mdns {
        daemon: ServiceDaemon,
        instance: String,
        port: u16,
        /// The full name registered now.
        registered: std::sync::Mutex<Option<String>>,
    }

    impl Drop for Mdns {
        fn drop(&mut self) {
            let _ = self.set(None);
            let _ = self.daemon.stop_browse(service_type());
            // Ends mdns-sd's thread, which ends ours (its channel closes).
            let _ = self.daemon.shutdown();
        }
    }

    impl Mdns {
        pub fn start(
            instance: String,
            port: u16,
            on_seen: Box<dyn Fn(Seen) + Send>,
        ) -> io::Result<Mdns> {
            let daemon = ServiceDaemon::new().map_err(io::Error::other)?;
            let rx = daemon.browse(service_type()).map_err(io::Error::other)?;
            let own = format!("{instance}.{}", service_type());
            std::thread::Builder::new()
                .name("mmrc-discovery".into())
                .spawn(move || {
                    // Waits on mdns-sd's events; ends when its daemon shuts down.
                    while let Ok(ev) = rx.recv() {
                        match ev {
                            ServiceEvent::ServiceResolved(info) => {
                                if info.get_fullname() == own {
                                    continue;
                                }
                                let props: Vec<(String, String)> = info
                                    .get_properties()
                                    .iter()
                                    .map(|p| (p.key().to_string(), p.val_str().to_string()))
                                    .collect();
                                let Some(ann) = Announcement::parse(&props) else {
                                    continue;
                                };
                                let port = info.get_port();
                                let addrs: Vec<SocketAddr> = info
                                    .get_addresses()
                                    .iter()
                                    .map(|ip| SocketAddr::new(*ip, port))
                                    .collect();
                                on_seen(Seen::Found(Instance {
                                    name: info.get_fullname().to_string(),
                                    addrs,
                                    ann,
                                }));
                            }
                            ServiceEvent::ServiceRemoved(_, fullname) if fullname != own => {
                                on_seen(Seen::Gone(fullname));
                            }
                            _ => {}
                        }
                    }
                })?;
            Ok(Mdns {
                daemon,
                instance,
                port,
                registered: std::sync::Mutex::new(None),
            })
        }

        pub fn set(&self, ann: Option<&Announcement>) -> io::Result<()> {
            let mut reg = self.registered.lock().unwrap_or_else(|p| p.into_inner());
            match ann {
                Some(a) => {
                    // The service's host is its own (`mmrc-<id>.local.`), never the machine's:
                    // a second responder answering for `<machine>.local` makes the OS's
                    // responder see a conflict and rename the machine.
                    let host = format!("{}.local.", self.instance);
                    let info = ServiceInfo::new(
                        service_type(),
                        &self.instance,
                        &host,
                        "",
                        self.port,
                        &a.properties()[..],
                    )
                    .map_err(io::Error::other)?
                    .enable_addr_auto();
                    let full = info.get_fullname().to_string();
                    self.daemon.register(info).map_err(io::Error::other)?;
                    *reg = Some(full);
                }
                None => {
                    if let Some(full) = reg.take() {
                        let rx = self.daemon.unregister(&full).map_err(io::Error::other)?;
                        let _ = rx.recv_timeout(UNREGISTER_WAIT);
                    }
                }
            }
            Ok(())
        }
    }
}

/// The test backend: a directory every test daemon of one world shares. Each announcement is
/// a file named after its instance holding a line of addresses and a line per TXT property;
/// each daemon reads the directory every 100 ms.
#[cfg(feature = "test-hooks")]
mod dir {
    use super::{Announcement, Instance, Seen};
    use std::collections::BTreeMap;
    use std::io;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    pub struct Dir {
        dir: PathBuf,
        instance: String,
        port: u16,
        stop: Arc<AtomicBool>,
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            let _ = std::fs::remove_file(self.dir.join(&self.instance));
        }
    }

    /// `MMRC_TEST_BONJOUR_ADDR`: the address other test daemons reach this one at (default
    /// 127.0.0.1).
    fn own_ip() -> std::net::IpAddr {
        std::env::var("MMRC_TEST_BONJOUR_ADDR")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
    }

    fn read(path: &std::path::Path) -> Option<(Vec<SocketAddr>, Announcement)> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        let addrs = lines
            .next()?
            .split(' ')
            .filter_map(|a| a.parse().ok())
            .collect();
        let props: Vec<(String, String)> = lines
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Some((addrs, Announcement::parse(&props)?))
    }

    impl Dir {
        pub fn start(
            dir: PathBuf,
            instance: String,
            port: u16,
            on_seen: Box<dyn Fn(Seen) + Send>,
        ) -> io::Result<Dir> {
            std::fs::create_dir_all(&dir)?;
            let stop = Arc::new(AtomicBool::new(false));
            let (d, own, quit) = (dir.clone(), instance.clone(), stop.clone());
            std::thread::Builder::new()
                .name("mmrc-discovery".into())
                .spawn(move || {
                    let mut seen: BTreeMap<String, (Vec<SocketAddr>, Announcement)> =
                        BTreeMap::new();
                    while !quit.load(Ordering::Relaxed) {
                        let mut now = BTreeMap::new();
                        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                            let name = e.file_name().to_string_lossy().into_owned();
                            if name == own || name.starts_with('.') {
                                continue;
                            }
                            if let Some(v) = read(&e.path()) {
                                now.insert(name, v);
                            }
                        }
                        for (name, v) in &now {
                            if seen.get(name) != Some(v) {
                                on_seen(Seen::Found(Instance {
                                    name: name.clone(),
                                    addrs: v.0.clone(),
                                    ann: v.1.clone(),
                                }));
                            }
                        }
                        for name in seen.keys() {
                            if !now.contains_key(name) {
                                on_seen(Seen::Gone(name.clone()));
                            }
                        }
                        seen = now;
                        std::thread::sleep(Duration::from_millis(100));
                    }
                })?;
            Ok(Dir {
                dir,
                instance,
                port,
                stop,
            })
        }

        pub fn set(&self, ann: Option<&Announcement>) -> io::Result<()> {
            let path = self.dir.join(&self.instance);
            match ann {
                Some(a) => {
                    let mut text = SocketAddr::new(own_ip(), self.port).to_string();
                    text.push('\n');
                    for (k, v) in a.properties() {
                        text.push_str(&format!("{k}={v}\n"));
                    }
                    let tmp = self.dir.join(format!(".{}.tmp", self.instance));
                    std::fs::write(&tmp, text)?;
                    std::fs::rename(&tmp, &path)
                }
                None => match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                    _ => Ok(()),
                },
            }
        }
    }
}

/// This machine's host name (`gethostname`); empty if it has none. Test builds take
/// `MMRC_TEST_HOST` instead when it is set, so two test daemons on one machine have hosts of
/// their own.
pub fn own_host() -> String {
    #[cfg(feature = "test-hooks")]
    if let Some(h) = std::env::var_os("MMRC_TEST_HOST") {
        return h.to_string_lossy().into_owned();
    }
    crate::sys::hostname()
}

/// Whether mDNS can work here, as the mDNS test needs it (it skips, saying so, without it):
/// some interface has a reachable IPv4 address, and a multicast datagram sent on this host
/// comes back to it ([`multicast_loops_back`]).
#[cfg(all(test, feature = "discovery"))]
fn has_multicast_interface() -> bool {
    crate::net::netif::addresses()
        .iter()
        .any(|a| a.addr.is_ipv4() && a.reachable())
        && multicast_loops_back()
}

/// Whether a datagram sent to an administratively scoped IPv4 group (TTL 0: it never leaves
/// this host) reaches a socket of this process that joined the group, within 2 s.
#[cfg(all(test, feature = "discovery"))]
fn multicast_loops_back() -> bool {
    use std::net::{Ipv4Addr, UdpSocket};
    let group = Ipv4Addr::new(239, 255, 82, 70);
    let probe = || -> io::Result<bool> {
        let rx = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        rx.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?;
        rx.set_read_timeout(Some(Duration::from_secs(2)))?;
        let port = rx.local_addr()?.port();
        let tx = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        tx.set_multicast_loop_v4(true)?;
        tx.set_multicast_ttl_v4(0)?;
        let mut token = [0u8; 16];
        getrandom::getrandom(&mut token).map_err(|e| io::Error::other(e.to_string()))?;
        tx.send_to(&token, (group, port))?;
        let mut buf = [0u8; 64];
        loop {
            let (n, _) = rx.recv_from(&mut buf)?;
            if buf[..n] == token {
                return Ok(true);
            }
        }
    };
    probe().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn announcements_round_trip_and_carry_nothing_identifying() {
        let key = [7u8; 32];
        let a = Announcement::new(3, true, false, &key);
        let props = a.properties();
        let keys: Vec<&str> = props.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["p", "f", "n", "t"]);
        assert_eq!(Announcement::parse(&props), Some(a.clone()));
        assert!(a.tagged_with(&key));
        assert!(!a.tagged_with(&[8; 32]));
        let b = Announcement::new(3, true, false, &key);
        assert_ne!(a.nonce, b.nonce, "a fresh nonce each time");
        assert_ne!(a.tag, b.tag);
        let inviting = Announcement::new(3, false, true, &key);
        let back = Announcement::parse(&inviting.properties()).unwrap();
        assert!(back.inviting && !back.fresh);
    }

    #[test]
    fn malformed_announcements_are_refused() {
        let a = Announcement::new(3, false, false, &[1; 32]).properties();
        let without = |k: &str| -> Vec<(String, String)> {
            a.iter().filter(|(key, _)| key != k).cloned().collect()
        };
        assert!(Announcement::parse(&without("p")).is_none());
        assert!(Announcement::parse(&without("n")).is_none());
        assert!(Announcement::parse(&without("t")).is_none());
        assert!(Announcement::parse(&without("f")).is_some());
        let mut bad = a.clone();
        bad[2].1 = "zz".repeat(16);
        assert!(Announcement::parse(&bad).is_none());
        let mut short = a.clone();
        short[3].1 = "ab".into();
        assert!(Announcement::parse(&short).is_none());
    }

    #[test]
    fn instance_names_are_random() {
        let a = random_instance();
        assert!(a.starts_with("mmrc-") && a.len() == 21, "{a}");
        assert_ne!(a, random_instance());
    }

    #[test]
    fn test_builds_use_a_test_service_type() {
        assert_eq!(service_type(), TEST_SERVICE_TYPE);
    }

    /// Two discoveries over real mDNS: one finds the other's announcement, with its tag, never
    /// its own; a withdrawn announcement is heard gone. Needs multicast.
    #[cfg(feature = "discovery")]
    #[test]
    fn announce_and_browse_see_each_other() {
        use std::sync::mpsc;
        use std::time::Instant;
        if std::env::var_os("MMRC_TEST_BONJOUR").is_some() || !has_multicast_interface() {
            eprintln!("announce_and_browse_see_each_other: skipped (no multicast here)");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let begin = |who: u8| {
            let tx = tx.clone();
            start(
                40000 + u16::from(who),
                None,
                Box::new(move |s: Seen| {
                    let _ = tx.send((who, s));
                }),
            )
            .unwrap()
        };
        let a = begin(1);
        let b = begin(2);
        let key = [5u8; 32];
        let ann_b = Announcement::new(9, false, true, &key);
        b.announce(Some(ann_b.clone())).unwrap();
        assert!(b.announcing() && !a.announcing());
        let deadline = Instant::now() + Duration::from_secs(15);
        let found = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (who, seen) = rx.recv_timeout(left).expect("a finds b within 15 s");
            if let Seen::Found(i) = seen {
                assert!(!(who == 2 && i.ann == ann_b), "b found itself");
                if who == 1 && i.ann == ann_b {
                    break i;
                }
            }
        };
        assert!(found.addrs.iter().all(|a| a.port() == 40002), "{found:?}");
        assert!(found.ann.tagged_with(&key));
        b.announce(None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (who, seen) = rx.recv_timeout(left).expect("a hears b leave within 15 s");
            if who == 1 && seen == Seen::Gone(found.name.clone()) {
                break;
            }
        }
    }
}
