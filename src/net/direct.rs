//! Direct links: the network interface of a Thunderbolt or USB4 cable between two machines.
//!
//! An interface is direct when it is an IP-over-Thunderbolt/USB4 port, or a bridge with at
//! least one member whose every member is one. macOS: its IOKit provider is
//! `AppleThunderboltIPPort`, which serves the Thunderbolt/USB4 ports of every Mac. Linux: its
//! driver is `thunderbolt-net`, which serves Thunderbolt and USB4 host-to-host links alike.
//! Windows: its adapter is Thunderbolt networking or a USB4 peer-to-peer network adapter, by
//! the driver's description ([`windows_port`]); Windows bridges are never direct. Never by
//! interface name: a Thunderbolt-attached Ethernet adapter is an Ethernet port, and a VM bridge
//! or a bridge with any other member is not direct. Other systems have no direct interfaces.
//!
//! `doctor` warns when Thunderbolt or USB4 is here without the network driver ([`driver_missing`]:
//! Linux, a host controller's domain under `/sys/bus/thunderbolt` and no `thunderbolt-net`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// How many times this machine's direct interfaces changed, as [`changed`] notes them.
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// How many times this machine's direct interfaces changed (an address, an index, a cable in
/// or out) since this process started, as [`changed`] notes them.
pub fn changes() -> u64 {
    CHANGES.load(Ordering::Relaxed)
}

/// Note that this machine's direct interfaces changed.
pub fn changed() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
}

/// What a network interface is, as far as direct links go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Port {
    /// An IP-over-Thunderbolt (or USB4) port.
    ThunderboltIp,
    /// A bridge of these member interfaces.
    Bridge(Vec<String>),
    /// Anything else.
    Other,
}

/// Whether interface `name`, a `port`, is direct: a Thunderbolt IP port, or a bridge with at
/// least one member, every member (`members` says what each is) a Thunderbolt IP port.
pub fn classify(name: &str, port: &Port, members: &dyn Fn(&str) -> Port) -> bool {
    match port {
        Port::ThunderboltIp => true,
        Port::Bridge(m) => {
            !m.is_empty()
                && m.iter()
                    .all(|m| m != name && members(m) == Port::ThunderboltIp)
        }
        Port::Other => false,
    }
}

/// Which of `names` are direct ([`classify`], `port` saying what each is), leaving out a port
/// that is a member of a bridge that is not direct.
pub fn direct_among(names: &[String], port: &dyn Fn(&str) -> Port) -> Vec<String> {
    let direct: Vec<&String> = (names.iter())
        .filter(|n| classify(n, &port(n), port))
        .collect();
    let in_other_bridge = |n: &str| {
        (names.iter()).any(|b| {
            !direct.contains(&b) && matches!(port(b), Port::Bridge(m) if m.iter().any(|m| m == n))
        })
    };
    (direct.iter())
        .filter(|n| !in_other_bridge(n))
        .copied()
        .cloned()
        .collect()
}

/// Where [`Classified`] gets what it works from.
trait Probe {
    /// What each of `names` is.
    fn ports(&self, names: &[String]) -> std::collections::HashMap<String, Port>;
    /// The members of bridge `name`.
    fn members(&self, name: &str) -> Vec<String>;
}

/// The live system.
struct System;

impl Probe for System {
    fn ports(&self, names: &[String]) -> std::collections::HashMap<String, Port> {
        platform::ports(names)
    }

    fn members(&self, name: &str) -> Vec<String> {
        platform::members(name)
    }
}

/// The direct interfaces worked out from an interface list, kept with that list and each
/// bridge's members then.
struct Classified {
    ifs: Vec<(String, u32)>,
    bridges: Vec<(String, Vec<String>)>,
    direct: Vec<String>,
}

/// The direct interfaces among `ifs` (names and indexes, sorted): `cache`'s if `ifs` and every
/// bridge's members are as they were, else worked out again from `probe`.
fn classified(
    cache: &mut Option<Classified>,
    ifs: &[(String, u32)],
    probe: &dyn Probe,
) -> Vec<String> {
    let sorted = |mut m: Vec<String>| {
        m.sort();
        m
    };
    if let Some(c) = cache
        && c.ifs == ifs
        && (c.bridges.iter()).all(|(b, m)| sorted(probe.members(b)) == *m)
    {
        return c.direct.clone();
    }
    let names: Vec<String> = ifs.iter().map(|(n, _)| n.clone()).collect();
    let ports = probe.ports(&names);
    let port = |n: &str| ports.get(n).cloned().unwrap_or(Port::Other);
    let direct = direct_among(&names, &port);
    let mut bridges: Vec<(String, Vec<String>)> = (ports.iter())
        .filter_map(|(n, p)| match p {
            Port::Bridge(m) => Some((n.clone(), sorted(m.clone()))),
            _ => None,
        })
        .collect();
    bridges.sort();
    *cache = Some(Classified {
        ifs: ifs.to_vec(),
        bridges,
        direct: direct.clone(),
    });
    direct
}

/// This machine's direct interfaces, by name. Worked out again only when the interfaces, their
/// indexes or a bridge's members change. `MMRC_TEST_DIRECT_IFS` (comma-separated names, or
/// `@<file>`: the names that file holds now; `test-hooks` only) stands in for it.
pub fn direct_interfaces() -> Vec<String> {
    direct_among_interfaces(&interfaces())
}

/// [`direct_interfaces`], given this machine's [`interfaces`].
pub fn direct_among_interfaces(ifs: &[(String, u32)]) -> Vec<String> {
    #[cfg(feature = "test-hooks")]
    if let Ok(mut v) = std::env::var("MMRC_TEST_DIRECT_IFS") {
        if let Some(file) = v.strip_prefix('@') {
            v = std::fs::read_to_string(file).unwrap_or_default();
        }
        return v
            .split([',', '\n'])
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .collect();
    }
    static CACHE: Mutex<Option<Classified>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    classified(&mut cache, ifs, &System)
}

/// This machine's interfaces: each name and index, sorted by name.
pub fn interfaces() -> Vec<(String, u32)> {
    #[cfg(windows)]
    let mut out = crate::net::netif::windows::interfaces();
    #[cfg(unix)]
    let mut out = interfaces_unix();
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// [`interfaces`] from `if_nameindex`, unsorted.
#[cfg(unix)]
fn interfaces_unix() -> Vec<(String, u32)> {
    let mut out = Vec::new();
    // SAFETY: if_nameindex returns an array ended by a zero entry, freed below.
    let list = unsafe { libc::if_nameindex() };
    if list.is_null() {
        return out;
    }
    let mut p = list;
    loop {
        // SAFETY: `p` is within the array, which ends at the zero entry.
        let e = unsafe { &*p };
        if e.if_index == 0 || e.if_name.is_null() {
            break;
        }
        // SAFETY: a non-null if_name is a C string.
        let name = unsafe { std::ffi::CStr::from_ptr(e.if_name) };
        out.push((name.to_string_lossy().into_owned(), e.if_index));
        // SAFETY: not past the zero entry yet.
        p = unsafe { p.add(1) };
    }
    // SAFETY: `list` came from if_nameindex and is freed once.
    unsafe { libc::if_freenameindex(list) };
    out
}

/// The names of this machine's interfaces, sorted.
#[cfg(test)]
fn interface_names() -> Vec<String> {
    interfaces().into_iter().map(|(n, _)| n).collect()
}

/// The interface index of `name` (0 if there is none).
pub fn index_of(name: &str) -> u32 {
    #[cfg(windows)]
    {
        crate::net::netif::windows::index_of(name)
    }
    #[cfg(unix)]
    {
        let Ok(c) = std::ffi::CString::new(name) else {
            return 0;
        };
        // SAFETY: a valid C string.
        unsafe { libc::if_nametoindex(c.as_ptr()) }
    }
}

/// Bind socket `s` (IPv6 if `v6`) to the interface with index `index`, so it sends and
/// receives only there: `IP_BOUND_IF` / `IPV6_BOUND_IF`.
#[cfg(target_os = "macos")]
pub fn bind_socket(s: &socket2::Socket, v6: bool, index: u32) -> std::io::Result<()> {
    let index = std::num::NonZeroU32::new(index);
    if v6 {
        s.bind_device_by_index_v6(index)
    } else {
        s.bind_device_by_index_v4(index)
    }
}

/// Bind socket `s` to the interface with index `index`, so it sends and receives only
/// there: `SO_BINDTODEVICE`.
#[cfg(target_os = "linux")]
pub fn bind_socket(s: &socket2::Socket, _v6: bool, index: u32) -> std::io::Result<()> {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: `name` has room for IF_NAMESIZE bytes, as if_indextoname needs.
    let p = unsafe { libc::if_indextoname(index, name.as_mut_ptr()) };
    if p.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: if_indextoname wrote a C string into `name`.
    let name = unsafe { std::ffi::CStr::from_ptr(name.as_ptr()) };
    s.bind_device(Some(name.to_bytes()))
}

/// Make socket `s` (IPv6 if `v6`) send through the interface with index `index` only:
/// `IP_UNICAST_IF` / `IPV6_UNICAST_IF`. What it receives is not limited: a listener binds the
/// interface's addresses as well.
#[cfg(windows)]
pub fn bind_socket(s: &socket2::Socket, v6: bool, index: u32) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, setsockopt,
    };
    // IPv4 takes the index in network byte order, IPv6 in host order.
    let (level, opt, value) = if v6 {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, index)
    } else {
        (IPPROTO_IP, IP_UNICAST_IF, index.to_be())
    };
    // SAFETY: a socket `s` keeps open; the option value is a u32 of the length given.
    let r = unsafe {
        setsockopt(
            s.as_raw_socket() as SOCKET,
            level,
            opt,
            (&value as *const u32).cast(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A TCP connection to `to` through the interface with index `index` only, within
/// `timeout`.
pub fn tcp_via(
    to: std::net::SocketAddr,
    index: u32,
    timeout: std::time::Duration,
) -> std::io::Result<std::net::TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(to), Type::STREAM, Some(Protocol::TCP))?;
    bind_socket(&s, to.is_ipv6(), index)?;
    s.connect_timeout(&to.into(), timeout)?;
    Ok(s.into())
}

/// Whether the interface with index `index` is one of this machine's direct interfaces
/// ([`direct_interfaces`]).
pub fn is_direct(index: u32) -> bool {
    if index == 0 {
        return false;
    }
    let ifs = interfaces();
    let direct = direct_among_interfaces(&ifs);
    (ifs.iter()).any(|(n, i)| *i == index && direct.contains(n))
}

/// Sockets dialed through a direct interface while a [`Held`] guard keeps them: the guard's
/// id, the interface's index, and the socket.
#[cfg(unix)]
type HeldList = (u64, Vec<(u64, u32, std::os::fd::RawFd)>);

#[cfg(unix)]
static DIALED: Mutex<HeldList> = Mutex::new((0, Vec::new()));

/// A socket noted by [`hold`] for [`cut_dialed`]; dropping it forgets the socket. It must drop
/// before the socket closes.
pub struct Held {
    #[cfg(unix)]
    id: u64,
}

/// Note `tcp`, dialed through the interface with index `index`, for [`cut_dialed`] until the
/// guard drops.
#[cfg(unix)]
pub fn hold(index: u32, tcp: &std::net::TcpStream) -> Held {
    use std::os::fd::AsRawFd;
    let mut d = DIALED.lock().unwrap_or_else(|p| p.into_inner());
    d.0 += 1;
    let id = d.0;
    d.1.push((id, index, tcp.as_raw_fd()));
    Held { id }
}

#[cfg(not(unix))]
pub fn hold(_: u32, _: &std::net::TcpStream) -> Held {
    Held {}
}

impl Drop for Held {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let mut d = DIALED.lock().unwrap_or_else(|p| p.into_inner());
            d.1.retain(|e| e.0 != self.id);
        }
    }
}

/// Shut down every held socket dialed through an interface in `gone`.
#[cfg(unix)]
pub fn cut_dialed(gone: &[u32]) {
    let d = DIALED.lock().unwrap_or_else(|p| p.into_inner());
    for &(_, i, fd) in &d.1 {
        if gone.contains(&i) {
            // SAFETY: `fd` is open: its guard is in the list, and guards drop before their
            // sockets close.
            unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
        }
    }
}

#[cfg(not(unix))]
pub fn cut_dialed(_: &[u32]) {}

/// The indexes of the direct interfaces that are up with another machine on the other end.
pub fn live() -> Vec<u32> {
    let mut v: Vec<u32> = (health().into_iter())
        .filter(|h| h.up && h.linked)
        .map(|h| index_of(&h.name))
        .filter(|&i| i != 0)
        .collect();
    v.sort();
    v
}

/// A direct interface as `doctor` sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Health {
    pub name: String,
    /// It is up (`IFF_UP`).
    pub up: bool,
    /// Another machine is on the other end: a port of it (it, or one of its bridge's
    /// members) has an active link.
    pub linked: bool,
    /// Its addresses.
    pub addrs: Vec<std::net::IpAddr>,
    pub mtu: Option<u32>,
}

/// This machine's direct interfaces that carry addresses (not the members of a direct bridge),
/// as `doctor` sees them.
pub fn health() -> Vec<Health> {
    let direct = direct_interfaces();
    let members: Vec<String> = direct.iter().flat_map(|n| platform::members(n)).collect();
    let addrs = crate::net::netif::addresses();
    (direct.iter())
        .filter(|n| !members.contains(n))
        .map(|n| Health {
            name: n.clone(),
            up: platform::up(n).unwrap_or(false),
            linked: platform::linked(n),
            addrs: (addrs.iter())
                .filter(|a| a.name == *n)
                .map(|a| a.addr)
                .collect(),
            mtu: platform::mtu(n),
        })
        .collect()
}

/// Whether this machine has a Thunderbolt or USB4 host controller but no network driver for
/// it (Linux: the `thunderbolt_net` module).
pub fn driver_missing() -> bool {
    platform::driver_missing()
}

/// [`driver_missing`] for the Linux sysfs at `sys`: a Thunderbolt or USB4 host controller is
/// here (a `domain<N>` in `bus/thunderbolt/devices`) but no `thunderbolt-net` driver is: none
/// registered on the bus (a module or built into the kernel), and no `thunderbolt_net` module
/// loaded.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn driver_missing_in(sys: &std::path::Path) -> bool {
    let host = std::fs::read_dir(sys.join("bus/thunderbolt/devices")).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with("domain"))
    });
    host && !sys.join("bus/thunderbolt/drivers/thunderbolt-net").exists()
        && !sys.join("module/thunderbolt_net").exists()
}

/// What a Windows network adapter is, by its driver's description: Intel's Thunderbolt
/// networking ("Thunderbolt(TM) Networking", "ThunderboltIP") or a USB4 peer-to-peer network
/// adapter ("USB4(TM) P2P Network Adapter") is a [`Port::ThunderboltIp`]; anything else
/// (an Ethernet adapter on a Thunderbolt dock among them) is [`Port::Other`].
#[cfg_attr(not(windows), allow(dead_code))]
pub fn windows_port(description: &str) -> Port {
    let d = description.to_lowercase();
    let thunderbolt_ip = d.contains("thunderbolt")
        && (d.contains("networking") || d.contains("thunderboltip") || d.contains(" ip "));
    let usb4_p2p = d.contains("usb4") && (d.contains("p2p") || d.contains("networking"));
    if thunderbolt_ip || usb4_p2p {
        Port::ThunderboltIp
    } else {
        Port::Other
    }
}

/// What each of `names` is, from the Linux sysfs net class dir `net` (`/sys/class/net`): a
/// bridge (its `brif` members), a Thunderbolt/USB4 IP port (its device's driver is
/// `thunderbolt-net`), or anything else.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_ports_in(
    net: &std::path::Path,
    names: &[String],
) -> std::collections::HashMap<String, Port> {
    use std::path::Path;
    let mut out = std::collections::HashMap::new();
    for n in names {
        let dir = net.join(n);
        let port = if dir.join("bridge").is_dir() {
            let members = std::fs::read_dir(dir.join("brif")).map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
            });
            members.map_or(Port::Other, Port::Bridge)
        } else {
            let driver = std::fs::read_link(dir.join("device/driver")).ok();
            let name = driver
                .as_deref()
                .and_then(Path::file_name)
                .map(|f| f.to_string_lossy().into_owned());
            match name.as_deref() {
                Some("thunderbolt-net" | "thunderbolt_net") => Port::ThunderboltIp,
                _ => Port::Other,
            }
        };
        out.insert(n.clone(), port);
    }
    out
}

#[cfg(target_os = "macos")]
mod platform {
    //! IOKit for Thunderbolt IP ports; `BRDGGIFS`, which only a bridge answers, for bridges and
    //! their members.
    use super::Port;
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char, c_void};

    type IoObject = u32;
    type CfRef = *const c_void;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> *mut c_void;
        fn IOServiceGetMatchingServices(port: u32, matching: *mut c_void, it: *mut IoObject)
        -> i32;
        fn IOIteratorNext(it: IoObject) -> IoObject;
        fn IOObjectRelease(o: IoObject) -> i32;
        fn IORegistryEntryGetParentEntry(
            o: IoObject,
            plane: *const c_char,
            p: *mut IoObject,
        ) -> i32;
        fn IOObjectGetClass(o: IoObject, class: *mut c_char) -> i32;
        fn IORegistryEntryCreateCFProperty(
            o: IoObject,
            key: CfRef,
            alloc: CfRef,
            opt: u32,
        ) -> CfRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(alloc: CfRef, s: *const c_char, enc: u32) -> CfRef;
        fn CFStringGetCString(s: CfRef, buf: *mut c_char, len: isize, enc: u32) -> u8;
        fn CFGetTypeID(cf: CfRef) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFRelease(cf: CfRef);
    }

    const UTF8: u32 = 0x0800_0100;

    /// What each of `names` is.
    pub fn ports(names: &[String]) -> HashMap<String, Port> {
        let mut out: HashMap<String, Port> = HashMap::new();
        for n in thunderbolt_ports() {
            out.insert(n, Port::ThunderboltIp);
        }
        for n in names {
            if let Some(members) = bridge_members(n) {
                out.insert(n.clone(), Port::Bridge(members));
            }
        }
        out
    }

    /// The BSD names of the network interfaces whose IOKit provider is an
    /// `AppleThunderboltIPPort`.
    fn thunderbolt_ports() -> Vec<String> {
        let mut out = Vec::new();
        // SAFETY: IOKit and CoreFoundation calls on objects this function creates and
        // releases; the matching dictionary is consumed by IOServiceGetMatchingServices.
        unsafe {
            let matching = IOServiceMatching(c"IOEthernetInterface".as_ptr());
            if matching.is_null() {
                return out;
            }
            let mut it: IoObject = 0;
            if IOServiceGetMatchingServices(0, matching, &mut it) != 0 {
                return out;
            }
            let key = CFStringCreateWithCString(std::ptr::null(), c"BSD Name".as_ptr(), UTF8);
            loop {
                let s = IOIteratorNext(it);
                if s == 0 {
                    break;
                }
                let mut parent: IoObject = 0;
                if IORegistryEntryGetParentEntry(s, c"IOService".as_ptr(), &mut parent) == 0 {
                    let mut class = [0 as c_char; 128];
                    if IOObjectGetClass(parent, class.as_mut_ptr()) == 0
                        && CStr::from_ptr(class.as_ptr()).to_bytes() == b"AppleThunderboltIPPort"
                        && !key.is_null()
                        && let Some(name) = string_property(s, key)
                    {
                        out.push(name);
                    }
                    IOObjectRelease(parent);
                }
                IOObjectRelease(s);
            }
            IOObjectRelease(it);
            if !key.is_null() {
                CFRelease(key);
            }
        }
        out
    }

    /// The string property `key` of `o`.
    ///
    /// # Safety
    ///
    /// `o` is a live registry entry and `key` a CFString.
    unsafe fn string_property(o: IoObject, key: CfRef) -> Option<String> {
        // SAFETY: as the caller promises; the property is released once.
        unsafe {
            let v = IORegistryEntryCreateCFProperty(o, key, std::ptr::null(), 0);
            if v.is_null() {
                return None;
            }
            let mut buf = [0 as c_char; 64];
            let ok = CFGetTypeID(v) == CFStringGetTypeID()
                && CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
            CFRelease(v);
            ok.then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        }
    }

    /// `struct ifdrv`.
    #[repr(C)]
    struct IfDrv {
        name: [c_char; libc::IFNAMSIZ],
        cmd: libc::c_ulong,
        len: usize,
        data: *mut c_void,
    }

    /// `struct ifbifconf` (packed to 4 bytes, as the kernel's).
    #[repr(C, packed(4))]
    struct IfbIfConf {
        len: u32,
        buf: *mut c_void,
    }

    /// `sizeof(struct ifbreq)` (packed to 4 bytes): the member's name comes first.
    const IFBREQ_LEN: usize = 80;
    /// `BRDGGIFS`: a bridge's members.
    const BRDGGIFS: libc::c_ulong = 6;
    /// `SIOCGDRVSPEC`: `_IOWR('i', 123, struct ifdrv)`.
    const SIOCGDRVSPEC: libc::c_ulong = 0xc028_697b;

    /// The members of `name` if it is a bridge; `None` if it is not one or they can't be read.
    fn bridge_members(name: &str) -> Option<Vec<String>> {
        let bytes = name.as_bytes();
        if bytes.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut buf = vec![0u8; IFBREQ_LEN * 128];
        let mut conf = IfbIfConf {
            len: buf.len() as u32,
            buf: buf.as_mut_ptr().cast(),
        };
        let mut drv = IfDrv {
            name: [0; libc::IFNAMSIZ],
            cmd: BRDGGIFS,
            len: std::mem::size_of::<IfbIfConf>(),
            data: (&raw mut conf).cast(),
        };
        for (d, s) in drv.name.iter_mut().zip(bytes) {
            *d = *s as c_char;
        }
        // SAFETY: a datagram socket for the ioctl, closed below.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return None;
        }
        // SAFETY: SIOCGDRVSPEC with a valid ifdrv whose data points at `conf`, whose buffer
        // is `buf` (its length in `conf.len`); all live across the call.
        let r = unsafe { libc::ioctl(fd, SIOCGDRVSPEC, &mut drv) };
        // SAFETY: opened above.
        unsafe { libc::close(fd) };
        let len = conf.len as usize;
        if r != 0 || !len.is_multiple_of(IFBREQ_LEN) || len > buf.len() {
            return None;
        }
        buf[..len]
            .chunks(IFBREQ_LEN)
            .map(|r| {
                CStr::from_bytes_until_nul(&r[..libc::IFNAMSIZ])
                    .ok()
                    .and_then(|c| c.to_str().ok())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect()
    }

    /// The members of bridge `name` (none if it is not one).
    pub fn members(name: &str) -> Vec<String> {
        bridge_members(name).unwrap_or_default()
    }

    /// `SIOCGIFFLAGS`, `SIOCGIFMTU`: `_IOWR('i', 17 | 51, struct ifreq)`.
    const SIOCGIFFLAGS: libc::c_ulong = 0xc020_6911;
    const SIOCGIFMTU: libc::c_ulong = 0xc020_6933;
    /// `SIOCGIFMEDIA`: `_IOWR('i', 56, struct ifmediareq)`.
    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    /// `IFM_AVALID | IFM_ACTIVE`.
    const MEDIA_ACTIVE: libc::c_int = 3;

    /// `struct ifmediareq` (packed to 4 bytes, as the kernel's).
    #[repr(C, packed(4))]
    struct IfMediaReq {
        name: [c_char; libc::IFNAMSIZ],
        current: libc::c_int,
        mask: libc::c_int,
        status: libc::c_int,
        active: libc::c_int,
        count: libc::c_int,
        list: *mut libc::c_int,
    }

    /// Ioctl `req` on interface `name` with `arg`, a struct whose first bytes are the name.
    fn ioctl_on<T>(name: &str, req: libc::c_ulong, arg: &mut T) -> bool {
        let bytes = name.as_bytes();
        if bytes.len() >= libc::IFNAMSIZ {
            return false;
        }
        // SAFETY: `arg` starts with an IFNAMSIZ name field, which this fills (NUL-ended).
        unsafe {
            let p = (arg as *mut T).cast::<u8>();
            std::ptr::write_bytes(p, 0, libc::IFNAMSIZ);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        }
        // SAFETY: a datagram socket for the ioctl, closed below.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return false;
        }
        // SAFETY: `req` reads and writes a `T`, which `arg` is, live across the call.
        let r = unsafe { libc::ioctl(fd, req, arg as *mut T) };
        // SAFETY: opened above.
        unsafe { libc::close(fd) };
        r == 0
    }

    /// Whether interface `name` is up.
    pub fn up(name: &str) -> Option<bool> {
        // SAFETY: an all-zero ifreq is valid.
        let mut q: libc::ifreq = unsafe { std::mem::zeroed() };
        if !ioctl_on(name, SIOCGIFFLAGS, &mut q) {
            return None;
        }
        // SAFETY: SIOCGIFFLAGS filled `ifru_flags`.
        let flags = unsafe { q.ifr_ifru.ifru_flags };
        Some(libc::c_int::from(flags) & libc::IFF_UP != 0)
    }

    /// Interface `name`'s MTU.
    pub fn mtu(name: &str) -> Option<u32> {
        // SAFETY: an all-zero ifreq is valid.
        let mut q: libc::ifreq = unsafe { std::mem::zeroed() };
        if !ioctl_on(name, SIOCGIFMTU, &mut q) {
            return None;
        }
        // SAFETY: SIOCGIFMTU filled `ifru_mtu`.
        u32::try_from(unsafe { q.ifr_ifru.ifru_mtu }).ok()
    }

    /// Whether `name`, or a member of it, has an active link.
    pub fn linked(name: &str) -> bool {
        let active = |n: &str| {
            let mut m = IfMediaReq {
                name: [0; libc::IFNAMSIZ],
                current: 0,
                mask: 0,
                status: 0,
                active: 0,
                count: 0,
                list: std::ptr::null_mut(),
            };
            ioctl_on(n, SIOCGIFMEDIA, &mut m) && { m.status } & MEDIA_ACTIVE == MEDIA_ACTIVE
        };
        active(name) || members(name).iter().any(|m| active(m))
    }

    /// macOS loads its Thunderbolt/USB4 IP driver by itself.
    pub fn driver_missing() -> bool {
        false
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Loopback is up, has no media and an MTU; an unknown interface has nothing.
        #[test]
        fn interface_flags_media_and_mtu_are_read() {
            assert_eq!(up("lo0"), Some(true));
            assert!(mtu("lo0").is_some_and(|m| m > 0));
            assert!(!linked("lo0"));
            assert_eq!(up("nosuch9"), None);
            assert_eq!(mtu("nosuch9"), None);
        }

        /// This machine's bridges list their members as `ifconfig` does: each a name of one
        /// of its interfaces. Loopback is no bridge.
        #[test]
        fn bridge_members_are_interfaces() {
            let names = super::super::interface_names();
            for b in &names {
                for n in bridge_members(b).unwrap_or_default() {
                    assert!(names.contains(&n), "{b}: {n} is not an interface");
                }
            }
            assert_eq!(bridge_members("lo0"), None);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    //! sysfs: a `thunderbolt-net` driver (Thunderbolt and USB4), a bridge's `brif` members.
    use super::Port;
    use std::collections::HashMap;
    use std::path::Path;

    /// What each of `names` is.
    pub fn ports(names: &[String]) -> HashMap<String, Port> {
        super::linux_ports_in(Path::new("/sys/class/net"), names)
    }

    fn read(name: &str, file: &str) -> Option<String> {
        let p = Path::new("/sys/class/net").join(name).join(file);
        std::fs::read_to_string(p)
            .ok()
            .map(|t| t.trim().to_string())
    }

    /// The members of bridge `name` (none if it is not one).
    pub fn members(name: &str) -> Vec<String> {
        let dir = Path::new("/sys/class/net").join(name).join("brif");
        std::fs::read_dir(dir).map_or_else(
            |_| Vec::new(),
            |rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            },
        )
    }

    /// Whether interface `name` is up (`IFF_UP` in its flags).
    pub fn up(name: &str) -> Option<bool> {
        let flags = read(name, "flags")?;
        let v = u32::from_str_radix(flags.trim_start_matches("0x"), 16).ok()?;
        Some(v & libc::IFF_UP as u32 != 0)
    }

    /// Interface `name`'s MTU.
    pub fn mtu(name: &str) -> Option<u32> {
        read(name, "mtu")?.parse().ok()
    }

    /// A `thunderbolt-net` interface exists only while another machine is on the cable.
    pub fn linked(name: &str) -> bool {
        read(name, "ifindex").is_some()
    }

    pub fn driver_missing() -> bool {
        super::driver_missing_in(Path::new("/sys"))
    }
}

#[cfg(windows)]
mod platform {
    //! `GetAdaptersAddresses`: each adapter's driver description, state and MTU.
    use super::Port;
    use std::collections::HashMap;

    /// What each of `names` is ([`super::windows_port`]).
    pub fn ports(names: &[String]) -> HashMap<String, Port> {
        let all = crate::net::netif::windows::details();
        (names.iter())
            .map(|n| {
                let port = (all.iter())
                    .find(|d| d.name == *n)
                    .map_or(Port::Other, |d| super::windows_port(&d.description));
                (n.clone(), port)
            })
            .collect()
    }

    /// No bridge here is direct.
    pub fn members(_name: &str) -> Vec<String> {
        Vec::new()
    }

    pub fn up(name: &str) -> Option<bool> {
        let all = crate::net::netif::windows::details();
        all.into_iter().find(|d| d.name == name).map(|d| d.up)
    }

    pub fn mtu(name: &str) -> Option<u32> {
        let all = crate::net::netif::windows::details();
        all.into_iter().find(|d| d.name == name).map(|d| d.mtu)
    }

    /// An adapter is up only while a link is on its cable.
    pub fn linked(name: &str) -> bool {
        up(name).unwrap_or(false)
    }

    pub fn driver_missing() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows adapters are direct by their driver's description, never an Ethernet adapter
    /// on a Thunderbolt dock.
    #[test]
    fn windows_adapters_by_description() {
        for d in [
            "Thunderbolt(TM) Networking",
            "ThunderboltIP Network Adapter",
            "USB4(TM) P2P Network Adapter",
        ] {
            assert_eq!(windows_port(d), Port::ThunderboltIp, "{d}");
        }
        for d in [
            "Thunderbolt Ethernet Adapter",
            "Intel(R) Ethernet Controller I225-V",
            "Realtek USB GbE Family Controller",
            "Microsoft Network Adapter Multiplexor Driver",
        ] {
            assert_eq!(windows_port(d), Port::Other, "{d}");
        }
    }

    /// A held connection dialed through an interface whose cable is pulled ends; one through
    /// another goes on, and a dropped guard is forgotten.
    #[cfg(unix)]
    #[test]
    fn a_pulled_interface_ends_its_dialed_connections() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = l.local_addr().unwrap();
        let a = std::net::TcpStream::connect(to).unwrap();
        let (mut a_far, _) = l.accept().unwrap();
        let b = std::net::TcpStream::connect(to).unwrap();
        let (mut b_far, _) = l.accept().unwrap();
        let c = std::net::TcpStream::connect(to).unwrap();
        let _c_far = l.accept().unwrap();
        let held_a = hold(4_000_001, &a);
        let _held_b = hold(4_000_002, &b);
        let held_c = hold(4_000_001, &c);
        drop(held_c);
        drop(c);
        let listed = |i: u32| {
            let d = DIALED.lock().unwrap();
            d.1.iter().filter(|e| e.1 == i).count()
        };
        assert_eq!(listed(4_000_001), 1);
        cut_dialed(&[4_000_001]);
        a_far
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        assert_eq!(a_far.read(&mut [0; 8]).unwrap(), 0);
        (&b).write_all(b"on").unwrap();
        let mut got = [0; 2];
        b_far.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"on");
        drop(held_a);
        assert_eq!(listed(4_000_001), 0);
        assert_eq!(listed(4_000_002), 1);
    }

    /// A Linux sysfs at `sys` with a USB4 host controller (domain 0, its host router of
    /// generation 4) and another host on its cable (`0-1`, its network service `0-1.0`),
    /// whose network interface is `thunderbolt0`; and `eth0`, a PCI Ethernet port.
    #[cfg(unix)]
    fn usb4_sysfs(sys: &std::path::Path) {
        use std::os::unix::fs::symlink;
        let tb = sys.join("bus/thunderbolt");
        for d in ["domain0", "0-0", "0-1", "0-1.0"] {
            std::fs::create_dir_all(tb.join("devices").join(d)).unwrap();
        }
        std::fs::write(tb.join("devices/0-0/generation"), "4\n").unwrap();
        std::fs::write(tb.join("devices/0-1.0/key"), "network\n").unwrap();
        std::fs::create_dir_all(sys.join("bus/pci/drivers/igc")).unwrap();
        std::fs::create_dir_all(sys.join("devices/pci0000:00/0000:00:1c.0")).unwrap();
        let net = sys.join("class/net");
        for n in ["thunderbolt0", "eth0"] {
            std::fs::create_dir_all(net.join(n)).unwrap();
        }
        symlink(tb.join("devices/0-1.0"), net.join("thunderbolt0/device")).unwrap();
        symlink(
            sys.join("devices/pci0000:00/0000:00:1c.0"),
            net.join("eth0/device"),
        )
        .unwrap();
        symlink(
            sys.join("bus/pci/drivers/igc"),
            sys.join("devices/pci0000:00/0000:00:1c.0/driver"),
        )
        .unwrap();
    }

    /// A USB4 host-to-host link's interface is direct once `thunderbolt-net` serves it, as a
    /// Thunderbolt one is; a PCI Ethernet port is not.
    #[cfg(unix)]
    #[test]
    fn a_usb4_host_to_host_interface_is_direct() {
        use std::os::unix::fs::symlink;
        let td = tempfile::tempdir().unwrap();
        let sys = td.path();
        usb4_sysfs(sys);
        let names = ["thunderbolt0".to_string(), "eth0".to_string()];
        let drivers = sys.join("bus/thunderbolt/drivers/thunderbolt-net");
        std::fs::create_dir_all(&drivers).unwrap();
        symlink(&drivers, sys.join("bus/thunderbolt/devices/0-1.0/driver")).unwrap();
        let ports = linux_ports_in(&sys.join("class/net"), &names);
        assert_eq!(ports["thunderbolt0"], Port::ThunderboltIp);
        assert_eq!(ports["eth0"], Port::Other);
        let port = |n: &str| ports.get(n).cloned().unwrap_or(Port::Other);
        assert_eq!(direct_among(&names, &port), ["thunderbolt0"]);
    }

    /// A USB4-only host controller without the network driver is reported, as a Thunderbolt
    /// one is; the driver built in or loaded as a module is not missing, and the bus with no
    /// host controller on it (the driver built in on a machine without one) is no warning.
    #[cfg(unix)]
    #[test]
    fn a_usb4_host_without_the_network_driver_is_reported() {
        let td = tempfile::tempdir().unwrap();
        let sys = td.path();
        assert!(!driver_missing_in(sys), "no Thunderbolt or USB4");
        std::fs::create_dir_all(sys.join("bus/thunderbolt/devices")).unwrap();
        assert!(!driver_missing_in(sys), "the bus with no host controller");
        usb4_sysfs(sys);
        assert!(driver_missing_in(sys));
        std::fs::create_dir_all(sys.join("bus/thunderbolt/drivers/thunderbolt-net")).unwrap();
        assert!(!driver_missing_in(sys), "built in");
        std::fs::remove_dir(sys.join("bus/thunderbolt/drivers/thunderbolt-net")).unwrap();
        std::fs::create_dir_all(sys.join("module/thunderbolt_net")).unwrap();
        assert!(!driver_missing_in(sys), "a module");
    }

    /// The member kinds of a test machine: `en1`..`en3` Thunderbolt IP ports, `en0` Wi-Fi,
    /// `en7` a Thunderbolt-attached Ethernet adapter, `vmenet0` a VM's.
    fn member(n: &str) -> Port {
        match n {
            "en1" | "en2" | "en3" => Port::ThunderboltIp,
            _ => Port::Other,
        }
    }

    fn bridge(members: &[&str]) -> Port {
        Port::Bridge(members.iter().map(|m| m.to_string()).collect())
    }

    #[test]
    fn a_thunderbolt_ip_port_is_direct() {
        assert!(classify("en1", &Port::ThunderboltIp, &member));
    }

    #[test]
    fn a_bridge_of_thunderbolt_ports_is_direct() {
        assert!(classify(
            "bridge0",
            &bridge(&["en1", "en2", "en3"]),
            &member
        ));
        assert!(classify("bridge0", &bridge(&["en2"]), &member));
    }

    #[test]
    fn a_bridge_with_another_member_is_not() {
        assert!(!classify("bridge0", &bridge(&["en1", "en0"]), &member));
        assert!(!classify("bridge0", &bridge(&["en1", "en7"]), &member));
        assert!(!classify("bridge0", &bridge(&[]), &member));
        assert!(!classify("bridge0", &bridge(&["en1", "bridge0"]), &member));
    }

    #[test]
    fn a_vm_bridge_is_not() {
        assert!(!classify("bridge100", &bridge(&["vmenet0"]), &member));
        assert!(!classify("bridge100", &Port::Other, &member));
    }

    /// `en7`, listed as hardware port "Thunderbolt Ethernet Slot 0", is an Ethernet adapter on
    /// the LAN: its provider is an Ethernet driver, not a Thunderbolt IP port.
    #[test]
    fn a_thunderbolt_ethernet_adapter_is_not() {
        assert!(!classify("en7", &Port::Other, &member));
        assert!(!classify("en7", &member("en7"), &member));
    }

    /// The kind is the interface's: what addresses it has doesn't enter into it.
    #[test]
    fn fixed_addresses_on_a_direct_interface_are_direct() {
        use crate::net::netif::IfAddr;
        let fixed = IfAddr {
            name: "bridge0".into(),
            addr: "10.0.0.1".parse().unwrap(),
            prefix: 30,
            loopback: false,
            direct: classify("bridge0", &bridge(&["en1", "en2"]), &member),
            index: 0,
            vpn: None,
        };
        assert!(fixed.direct);
        assert!(fixed.reachable());
    }

    #[cfg(unix)]
    #[test]
    fn this_machine_lists_its_interfaces() {
        let names = interface_names();
        assert!(names.iter().any(|n| n.starts_with("lo")), "{names:?}");
        assert!(names.iter().all(|n| index_of(n) != 0));
        assert_eq!(index_of("no-such-interface"), 0);
        for (n, i) in interfaces() {
            assert_eq!(index_of(&n), i, "{n}");
        }
    }

    /// A Thunderbolt port in a bridge with an Ethernet port is not direct, nor is the bridge.
    #[test]
    fn a_port_in_a_mixed_bridge_is_not_direct() {
        let names: Vec<String> = ["bridge0", "en0", "en1", "en2"].map(String::from).to_vec();
        let port = |n: &str| match n {
            "bridge0" => bridge(&["en1", "en0"]),
            n => member(n),
        };
        assert_eq!(direct_among(&names, &port), vec!["en2".to_string()]);
        let port = |n: &str| match n {
            "bridge0" => bridge(&["en1", "en2"]),
            n => member(n),
        };
        assert_eq!(direct_among(&names, &port), ["bridge0", "en1", "en2"]);
    }

    /// A machine whose bridges' members and interface indexes are what the test sets.
    struct Fake {
        members: std::cell::RefCell<Vec<String>>,
        probes: std::cell::Cell<usize>,
    }

    impl Probe for Fake {
        fn ports(&self, names: &[String]) -> std::collections::HashMap<String, Port> {
            self.probes.set(self.probes.get() + 1);
            (names.iter())
                .map(|n| {
                    let p = match n.as_str() {
                        "bridge0" => Port::Bridge(self.members.borrow().clone()),
                        n => member(n),
                    };
                    (n.clone(), p)
                })
                .collect()
        }

        fn members(&self, name: &str) -> Vec<String> {
            match name {
                "bridge0" => self.members.borrow().clone(),
                _ => Vec::new(),
            }
        }
    }

    /// An Ethernet port added to the Thunderbolt Bridge, with no interface coming or going,
    /// makes it not direct at once; the interfaces are looked at again only on a change.
    #[test]
    fn a_member_added_to_a_direct_bridge_is_seen() {
        let fake = Fake {
            members: std::cell::RefCell::new(vec!["en1".into(), "en2".into()]),
            probes: std::cell::Cell::new(0),
        };
        let ifs: Vec<(String, u32)> = [("bridge0", 9), ("en0", 4), ("en1", 10), ("en2", 11)]
            .map(|(n, i)| (n.to_string(), i))
            .to_vec();
        let mut cache = None;
        assert_eq!(
            classified(&mut cache, &ifs, &fake),
            ["bridge0", "en1", "en2"]
        );
        assert_eq!(
            classified(&mut cache, &ifs, &fake),
            ["bridge0", "en1", "en2"]
        );
        assert_eq!(fake.probes.get(), 1, "unchanged: not probed again");
        fake.members.borrow_mut().push("en0".into());
        assert_eq!(classified(&mut cache, &ifs, &fake), Vec::<String>::new());
        // An interface of the same name, made again with another index.
        fake.members.borrow_mut().pop();
        assert_eq!(
            classified(&mut cache, &ifs, &fake),
            ["bridge0", "en1", "en2"]
        );
        let probes = fake.probes.get();
        let mut again = ifs.clone();
        again[2].1 = 12;
        classified(&mut cache, &again, &fake);
        assert_eq!(fake.probes.get(), probes + 1, "a new index is probed");
    }
}
