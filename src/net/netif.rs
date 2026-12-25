//! This machine's network interfaces and their addresses.

#[cfg(unix)]
use std::net::Ipv6Addr;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// An address of an interface that is up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IfAddr {
    pub name: String,
    pub addr: IpAddr,
    /// The prefix length of its subnet.
    pub prefix: u8,
    pub loopback: bool,
    /// Its interface is a direct link ([`crate::net::direct`]).
    pub direct: bool,
    /// Its interface's index (0 if unknown).
    pub index: u32,
    /// The VPN its interface is, as the system says ([`crate::net::vpn::classify`]).
    pub vpn: Option<crate::net::vpn::Kind>,
}

impl IfAddr {
    /// Whether the address is link-local: IPv4 169.254/16, IPv6 fe80::/10.
    pub fn link_local(&self) -> bool {
        is_link_local(self.addr)
    }

    /// Whether other machines may reach this address: not loopback, and not link-local
    /// unless its interface is direct.
    pub fn reachable(&self) -> bool {
        let routable = match self.addr {
            IpAddr::V4(a) => !a.is_loopback() && !a.is_unspecified(),
            IpAddr::V6(a) => !a.is_loopback() && !a.is_unspecified(),
        };
        !self.loopback && routable && (self.direct || !self.link_local())
    }
}

/// Whether `ip` is link-local: IPv4 169.254/16, IPv6 fe80::/10.
pub fn is_link_local(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => (a.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Every address of every interface that is up, in the order the system lists them, each
/// marked direct if its interface is.
pub fn addresses() -> Vec<IfAddr> {
    let ifs = crate::net::direct::interfaces();
    let direct = crate::net::direct::direct_among_interfaces(&ifs);
    let mut out = listed();
    for a in &mut out {
        a.direct = direct.contains(&a.name);
        a.index = (ifs.binary_search_by(|(n, _)| n.as_str().cmp(&a.name))).map_or(0, |i| ifs[i].1);
    }
    out
}

#[cfg(windows)]
#[path = "netif_windows.rs"]
pub(crate) mod windows;

/// [`addresses`], not yet marked.
fn listed() -> Vec<IfAddr> {
    #[cfg(feature = "test-hooks")]
    if let Some(v) = test_addresses() {
        return v;
    }
    #[cfg(windows)]
    return windows::listed();
    #[cfg(unix)]
    listed_unix()
}

/// The interface `getifaddrs` calls `name`: Linux names an address by its label there, which
/// may be the interface's name and more (`eth0:1`).
#[cfg(unix)]
fn interface(name: &str) -> &str {
    match name.split_once(':') {
        Some((n, _)) if cfg!(target_os = "linux") => n,
        _ => name,
    }
}

/// [`listed`] from `getifaddrs`.
#[cfg(unix)]
fn listed_unix() -> Vec<IfAddr> {
    let mut out = Vec::new();
    let mut kinds: Vec<(String, Option<crate::net::vpn::Kind>)> = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list freed below by freeifaddrs.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list getifaddrs returned, not yet freed.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let flags = ifa.ifa_flags as libc::c_uint;
        if flags & libc::IFF_UP as libc::c_uint == 0 || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: a non-null ifa_name is a C string.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
        let name = interface(&name).to_string();
        // SAFETY: a non-null ifa_addr / ifa_netmask point at sockaddrs of their family.
        let (addr, prefix) = unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let a = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
                    let ip = Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr));
                    let prefix = if ifa.ifa_netmask.is_null() {
                        32
                    } else {
                        let m = &*ifa.ifa_netmask.cast::<libc::sockaddr_in>();
                        u32::from_be(m.sin_addr.s_addr).count_ones() as u8
                    };
                    (IpAddr::V4(ip), prefix)
                }
                libc::AF_INET6 => {
                    let a = &*ifa.ifa_addr.cast::<libc::sockaddr_in6>();
                    let ip = Ipv6Addr::from(a.sin6_addr.s6_addr);
                    let prefix = if ifa.ifa_netmask.is_null() {
                        128
                    } else {
                        let m = &*ifa.ifa_netmask.cast::<libc::sockaddr_in6>();
                        m.sin6_addr
                            .s6_addr
                            .iter()
                            .map(|b| b.count_ones())
                            .sum::<u32>() as u8
                    };
                    (IpAddr::V6(ip), prefix)
                }
                _ => continue,
            }
        };
        let point_to_point = flags & libc::IFF_POINTOPOINT as libc::c_uint != 0;
        let vpn = match kinds.iter().find(|(n, _)| *n == name) {
            Some((_, k)) => *k,
            None => {
                let k = crate::sys::vpn::kind(&name, point_to_point);
                kinds.push((name.clone(), k));
                k
            }
        };
        out.push(IfAddr {
            name,
            addr,
            prefix,
            loopback: flags & libc::IFF_LOOPBACK as libc::c_uint != 0,
            direct: false,
            index: 0,
            vpn,
        });
    }
    // SAFETY: `head` came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(head) };
    out
}

/// `MMRC_TEST_IFADDRS`: `name=addr/prefix` entries, comma separated (`lo0=` names are
/// loopback; a name a VPN gives its interfaces is that VPN's).
#[cfg(feature = "test-hooks")]
fn test_addresses() -> Option<Vec<IfAddr>> {
    let v = std::env::var("MMRC_TEST_IFADDRS").ok()?;
    Some(
        v.split(',')
            .filter_map(|e| {
                let (name, rest) = e.split_once('=')?;
                let (addr, prefix) = rest.split_once('/')?;
                Some(IfAddr {
                    name: name.to_string(),
                    addr: addr.parse().ok()?,
                    prefix: prefix.parse().ok()?,
                    loopback: name.starts_with("lo"),
                    direct: false,
                    index: 0,
                    vpn: crate::net::vpn::classify::by_name(name),
                })
            })
            .collect(),
    )
}

/// The local address the system would use toward `to` (a connected UDP socket; nothing is
/// sent).
pub fn local_toward(to: IpAddr) -> Option<IpAddr> {
    let bind: SocketAddr = match to {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect((to, 9)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

/// Whether `a` and `b` are in one subnet of `prefix` bits.
pub fn same_subnet(a: IpAddr, b: IpAddr, prefix: u8) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let p = u32::from(prefix.min(32));
            let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let p = u32::from(prefix.min(128));
            let mask = if p == 0 { 0 } else { u128::MAX << (128 - p) };
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_has_a_loopback_address() {
        assert!(addresses().iter().any(|a| a.loopback));
    }

    /// An address with a label is its interface's on Linux; elsewhere a name is as it is.
    #[cfg(unix)]
    #[test]
    fn a_labelled_address_is_its_interfaces() {
        assert_eq!(interface("eth0"), "eth0");
        let labelled = match cfg!(target_os = "linux") {
            true => "eth0",
            false => "eth0:1",
        };
        assert_eq!(interface("eth0:1"), labelled);
    }

    #[test]
    fn subnets_compare_by_prefix() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(same_subnet(ip("192.168.1.5"), ip("192.168.1.200"), 24));
        assert!(!same_subnet(ip("192.168.1.5"), ip("192.168.2.5"), 24));
        assert!(same_subnet(ip("10.1.2.3"), ip("10.9.9.9"), 8));
        assert!(!same_subnet(ip("10.1.2.3"), ip("fe80::1"), 8));
        assert!(same_subnet(ip("fd00::1"), ip("fd00::2"), 64));
    }

    #[test]
    fn reachable_leaves_out_loopback_and_link_local() {
        let a = |addr: &str, loopback| IfAddr {
            name: "x".into(),
            addr: addr.parse().unwrap(),
            prefix: 24,
            loopback,
            direct: false,
            index: 0,
            vpn: None,
        };
        assert!(a("192.168.1.5", false).reachable());
        assert!(!a("127.0.0.1", true).reachable());
        assert!(!a("169.254.1.1", false).reachable());
        assert!(!a("fe80::1", false).reachable());
        assert!(a("fd00::1", false).reachable());
    }

    #[test]
    fn link_local_is_reachable_only_on_a_direct_interface() {
        let a = |addr: &str, direct| IfAddr {
            name: "bridge0".into(),
            addr: addr.parse().unwrap(),
            prefix: 16,
            loopback: false,
            direct,
            index: 7,
            vpn: None,
        };
        for ll in ["169.254.10.20", "fe80::1"] {
            assert!(a(ll, true).reachable(), "{ll}");
            assert!(!a(ll, false).reachable(), "{ll}");
        }
        assert!(a("10.0.0.1", true).reachable());
        assert!(a("10.0.0.1", false).reachable());
        assert!(!a("0.0.0.0", true).reachable());
    }
}
