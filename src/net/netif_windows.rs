//! Network interfaces on Windows (`GetAdaptersAddresses`). An interface is named by its
//! adapter's friendly name ("Ethernet", "Wi-Fi").

use super::IfAddr;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};

/// One adapter: its name, interface index, whether it is up and loopback, and its addresses
/// with their prefix lengths.
struct Adapter {
    name: String,
    description: String,
    index: u32,
    up: bool,
    loopback: bool,
    mtu: u32,
    /// The VPN it is ([`crate::net::vpn::classify::windows`]).
    vpn: Option<crate::net::vpn::Kind>,
    addrs: Vec<(IpAddr, u8)>,
}

/// An adapter as direct links look at it.
#[derive(Clone, Debug)]
pub struct Details {
    pub name: String,
    /// Its driver's description ("Intel(R) Ethernet Connection").
    pub description: String,
    pub up: bool,
    pub mtu: u32,
}

/// Every adapter's [`Details`].
pub fn details() -> Vec<Details> {
    adapters()
        .into_iter()
        .map(|a| Details {
            name: a.name,
            description: a.description,
            up: a.up,
            mtu: a.mtu,
        })
        .collect()
}

/// Every adapter the system lists, in its order.
fn adapters() -> Vec<Adapter> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut len: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    let mut got = false;
    for _ in 0..4 {
        buf = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buf` holds `len` bytes, 8-byte aligned; the call writes at most that.
        let r = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        match r {
            0 => {
                got = true;
                break;
            }
            // ERROR_BUFFER_OVERFLOW: `len` is the size needed now.
            111 => continue,
            _ => return Vec::new(),
        }
    }
    let mut out = Vec::new();
    if !got {
        return out;
    }
    let mut cur = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the list the call wrote into `buf`, which outlives it.
        let a = unsafe { &*cur };
        cur = a.Next;
        // SAFETY: a NUL-terminated UTF-16 string, or null.
        let name = unsafe { wide_str(a.FriendlyName) };
        // SAFETY: a NUL-terminated UTF-16 string, or null.
        let description = unsafe { wide_str(a.Description) };
        // SAFETY: the union's IfIndex field is valid in every adapter entry.
        let v4_index = unsafe { a.Anonymous1.Anonymous.IfIndex };
        let index = if v4_index != 0 {
            v4_index
        } else {
            a.Ipv6IfIndex
        };
        let mut addrs = Vec::new();
        let mut u = a.FirstUnicastAddress;
        while !u.is_null() {
            // SAFETY: a node of the adapter's unicast list, inside `buf`.
            let ua = unsafe { &*u };
            u = ua.Next;
            let sa = ua.Address.lpSockaddr;
            if sa.is_null() {
                continue;
            }
            // SAFETY: a sockaddr of the family its first field names.
            let ip = unsafe {
                match (*sa).sa_family {
                    AF_INET => {
                        let s = &*sa.cast::<SOCKADDR_IN>();
                        IpAddr::V4(Ipv4Addr::from(u32::from_be(s.sin_addr.S_un.S_addr)))
                    }
                    AF_INET6 => {
                        let s = &*sa.cast::<SOCKADDR_IN6>();
                        IpAddr::V6(Ipv6Addr::from(s.sin6_addr.u.Byte))
                    }
                    _ => continue,
                }
            };
            addrs.push((ip, ua.OnLinkPrefixLength));
        }
        let vpn = crate::net::vpn::classify::windows(&crate::net::vpn::classify::WindowsAdapter {
            name: &name,
            description: &description,
            if_type: a.IfType,
            tunnel_type: a.TunnelType as u32,
        });
        out.push(Adapter {
            vpn,
            name,
            description,
            index,
            mtu: a.Mtu,
            up: a.OperStatus == IfOperStatusUp,
            loopback: a.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
            addrs,
        });
    }
    out
}

/// The string at `p` (NUL-terminated UTF-16), empty if null.
///
/// # Safety
/// `p` is null or points at a NUL-terminated UTF-16 string.
unsafe fn wide_str(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: the string ends at a NUL, which stops the scan.
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    // SAFETY: `n` units read above.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// Every address of every adapter that is up, in the order the system lists them.
pub fn listed() -> Vec<IfAddr> {
    adapters()
        .into_iter()
        .filter(|a| a.up)
        .flat_map(|a| {
            let (name, loopback, index, vpn) = (a.name, a.loopback, a.index, a.vpn);
            a.addrs.into_iter().map(move |(addr, prefix)| IfAddr {
                name: name.clone(),
                addr,
                prefix,
                loopback,
                direct: false,
                index,
                vpn,
            })
        })
        .collect()
}

/// Every adapter's name and interface index.
pub fn interfaces() -> Vec<(String, u32)> {
    adapters().into_iter().map(|a| (a.name, a.index)).collect()
}

/// The interface index of the adapter named `name` (0 if there is none).
pub fn index_of(name: &str) -> u32 {
    adapters()
        .into_iter()
        .find(|a| a.name == name)
        .map_or(0, |a| a.index)
}

#[cfg(test)]
mod tests {
    #[test]
    fn loopback_is_listed() {
        let all = super::listed();
        assert!(
            all.iter().any(|a| a.loopback && a.addr.is_loopback()),
            "{all:?}"
        );
        assert!(super::interfaces().iter().all(|(_, i)| *i != 0));
    }
}
