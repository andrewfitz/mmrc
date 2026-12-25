//! Which VPN an interface is, from what the system says of it: its name, and per system the
//! facts that mark a tunnel (macOS: a point-to-point interface; Linux: its sysfs link type,
//! tun device flags and device type; Windows: the adapter's description, interface type and
//! tunnel type). The system's own reads are in [`crate::sys::vpn`].

use super::Kind;

/// The VPN an interface's name says it is: `tailscale0` (Linux) or `Tailscale` (Windows);
/// NetBird's `wt0`; ZeroTier's `zt…` (Linux) and `feth…` (macOS); `CloudflareWARP`;
/// `nebula…`; Netmaker's `netmaker…` and `nm-…`; WireGuard's `wg…`; and the tunnels of no VPN
/// known by name: `tun…`, `tap…`, `utun…`, `ipsec…`, `ppp…`.
pub fn by_name(name: &str) -> Option<Kind> {
    let digits = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("tailscale") {
        Some(Kind::Tailscale)
    } else if name.strip_prefix("wt").is_some_and(digits) {
        Some(Kind::NetBird)
    } else if name
        .strip_prefix("zt")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric()))
        || name.strip_prefix("feth").is_some_and(digits)
    {
        Some(Kind::ZeroTier)
    } else if name == "CloudflareWARP" {
        Some(Kind::Warp)
    } else if name.starts_with("nebula") {
        Some(Kind::Nebula)
    } else if name.starts_with("netmaker") || name.starts_with("nm-") {
        Some(Kind::Netmaker)
    } else if name.starts_with("wg") {
        Some(Kind::WireGuard)
    } else if ["tun", "tap", "utun", "ipsec", "ppp"]
        .iter()
        .any(|p| name.strip_prefix(p).is_some_and(digits))
    {
        Some(Kind::Other)
    } else {
        None
    }
}

/// A macOS interface: by its name, else a point-to-point interface (`IFF_POINTOPOINT`, as
/// `utun`, `ipsec` and `ppp` interfaces are) other than an IPv6-over-IPv4 tunnel (`gif`,
/// `stf`) is a VPN not known by name.
pub fn macos(name: &str, point_to_point: bool) -> Option<Kind> {
    let transition = name.starts_with("gif") || name.starts_with("stf");
    by_name(name).or((point_to_point && !transition).then_some(Kind::Other))
}

/// What Linux's sysfs says of an interface (`/sys/class/net/<name>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxLink {
    /// Its link type (`type`, an `ARPHRD_` number).
    pub arphrd: Option<u32>,
    /// It is a tun or tap device (`tun_flags` is there).
    pub tun: bool,
    /// Its device type (`DEVTYPE` of `uevent`: `wireguard`, `bridge`, …).
    pub devtype: Option<String>,
}

/// `ARPHRD_NONE`: a link with no hardware header (tun devices, WireGuard).
const ARPHRD_NONE: u32 = 0xfffe;
/// `ARPHRD_PPP`.
const ARPHRD_PPP: u32 = 512;

/// A Linux interface: by a name a VPN gives its interfaces; else a WireGuard device (NetBird
/// and Netmaker in kernel mode are named above); else by the other names; else a tun or tap
/// device, or a link with no hardware header or PPP's, is a VPN not known by name.
pub fn linux(name: &str, link: &LinuxLink) -> Option<Kind> {
    let named = by_name(name);
    if let Some(k) = named.filter(|k| !matches!(k, Kind::WireGuard | Kind::Other)) {
        return Some(k);
    }
    if link.devtype.as_deref() == Some("wireguard") {
        return Some(Kind::WireGuard);
    }
    if named.is_some() {
        return named;
    }
    let tunnel = link.tun || matches!(link.arphrd, Some(ARPHRD_NONE | ARPHRD_PPP));
    tunnel.then_some(Kind::Other)
}

/// What Windows says of an adapter (`GetAdaptersAddresses`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsAdapter<'a> {
    /// Its friendly name (`Ethernet 2`, `Tailscale`, `wt0`).
    pub name: &'a str,
    /// Its driver's description (`WireGuard Tunnel`, `TAP-Windows Adapter V9`).
    pub description: &'a str,
    /// `IfType` (`IF_TYPE_PPP` 23, `IF_TYPE_TUNNEL` 131, …).
    pub if_type: u32,
    /// `TunnelType` (`TUNNEL_TYPE_6TO4` 11, `ISATAP` 13, `TEREDO` 14, `IPHTTPS` 15, …).
    pub tunnel_type: u32,
}

const IF_TYPE_PPP: u32 = 23;
const IF_TYPE_TUNNEL: u32 = 131;
/// Tunnel types that carry IPv6 over IPv4 to the internet, not to a private network.
const TRANSITION_TUNNELS: &[u32] = &[11, 13, 14, 15];

/// A Windows adapter: by a friendly name a VPN gives its adapter (`Tailscale`, NetBird's
/// `wt0`, `CloudflareWARP`); else by its description (Tailscale, NetBird, ZeroTier, Cloudflare
/// WARP, OpenVPN and its TAP-Windows driver, Nebula, WireGuard, and Wintun's tunnels of no VPN
/// known by name); else a PPP adapter (Windows' own VPN connections), or a tunnel adapter that
/// is not an IPv6 transition tunnel (6to4, ISATAP, Teredo, IP-HTTPS), is a VPN not known by
/// name.
pub fn windows(a: &WindowsAdapter) -> Option<Kind> {
    let named =
        by_name(a.name).filter(|k| matches!(k, Kind::Tailscale | Kind::NetBird | Kind::Warp));
    if named.is_some() {
        return named;
    }
    let d = a.description.to_ascii_lowercase();
    let by_description = [
        ("tailscale", Kind::Tailscale),
        ("netbird", Kind::NetBird),
        ("zerotier", Kind::ZeroTier),
        ("cloudflare warp", Kind::Warp),
        ("openvpn", Kind::OpenVpn),
        ("tap-windows", Kind::OpenVpn),
        ("nebula", Kind::Nebula),
        ("wireguard", Kind::WireGuard),
        ("wintun", Kind::Other),
    ];
    if let Some((_, k)) = by_description.iter().find(|(w, _)| d.contains(w)) {
        return Some(*k);
    }
    let tunnel = a.if_type == IF_TYPE_PPP
        || (a.if_type == IF_TYPE_TUNNEL && !TRANSITION_TUNNELS.contains(&a.tunnel_type));
    tunnel.then_some(Kind::Other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_vpns_give_their_interfaces() {
        for (name, kind) in [
            ("tailscale0", Some(Kind::Tailscale)),
            ("Tailscale", Some(Kind::Tailscale)),
            ("wt0", Some(Kind::NetBird)),
            ("zt3jnf7l2k", Some(Kind::ZeroTier)),
            ("ztbpaislgc", Some(Kind::ZeroTier)),
            ("feth2183", Some(Kind::ZeroTier)),
            ("CloudflareWARP", Some(Kind::Warp)),
            ("nebula1", Some(Kind::Nebula)),
            ("netmaker", Some(Kind::Netmaker)),
            ("nm-office", Some(Kind::Netmaker)),
            ("wg0", Some(Kind::WireGuard)),
            ("wg0-mullvad", Some(Kind::WireGuard)),
            ("tun0", Some(Kind::Other)),
            ("tap1", Some(Kind::Other)),
            ("utun4", Some(Kind::Other)),
            ("ipsec0", Some(Kind::Other)),
            ("ppp0", Some(Kind::Other)),
            ("en0", None),
            ("eth0", None),
            ("wlan0", None),
            ("wtf", None),
            ("tunnel", None),
            ("bridge0", None),
            ("lo0", None),
            ("zt", None),
            ("fethx", None),
            ("Ethernet 2", None),
        ] {
            assert_eq!(by_name(name), kind, "{name}");
        }
    }

    /// macOS: what getifaddrs gives, a name and the `IFF_POINTOPOINT` flag.
    #[test]
    fn mac_interfaces_are_vpns_by_name_or_as_point_to_point_links() {
        assert_eq!(macos("utun4", true), Some(Kind::Other));
        assert_eq!(macos("utun100", true), Some(Kind::Other));
        assert_eq!(macos("feth2183", false), Some(Kind::ZeroTier));
        assert_eq!(macos("ipsec0", true), Some(Kind::Other));
        assert_eq!(macos("gif0", true), None);
        assert_eq!(macos("en0", false), None);
        assert_eq!(macos("bridge0", false), None);
        assert_eq!(macos("awdl0", false), None);
    }

    /// Linux: sysfs as Tailscale (tun), NetBird and plain WireGuard (kernel WireGuard), an
    /// OpenVPN tap, PPP, Ethernet and a bridge leave it.
    #[test]
    fn linux_interfaces_are_vpns_by_name_or_link_type() {
        let tun = LinuxLink {
            arphrd: Some(65534),
            tun: true,
            devtype: None,
        };
        let wg = LinuxLink {
            arphrd: Some(65534),
            tun: false,
            devtype: Some("wireguard".into()),
        };
        let tap = LinuxLink {
            arphrd: Some(1),
            tun: true,
            devtype: None,
        };
        let ether = LinuxLink {
            arphrd: Some(1),
            tun: false,
            devtype: None,
        };
        let bridge = LinuxLink {
            arphrd: Some(1),
            tun: false,
            devtype: Some("bridge".into()),
        };
        let ppp = LinuxLink {
            arphrd: Some(512),
            ..Default::default()
        };
        assert_eq!(linux("tailscale0", &tun), Some(Kind::Tailscale));
        assert_eq!(linux("wt0", &wg), Some(Kind::NetBird));
        assert_eq!(linux("wt0", &tun), Some(Kind::NetBird));
        assert_eq!(linux("nm-office", &wg), Some(Kind::Netmaker));
        assert_eq!(linux("CloudflareWARP", &tun), Some(Kind::Warp));
        assert_eq!(linux("zt3jnf7l2k", &tap), Some(Kind::ZeroTier));
        assert_eq!(linux("nebula1", &tun), Some(Kind::Nebula));
        assert_eq!(linux("wg0", &wg), Some(Kind::WireGuard));
        assert_eq!(linux("office", &wg), Some(Kind::WireGuard));
        assert_eq!(linux("tun0", &tun), Some(Kind::Other));
        assert_eq!(linux("vpn0", &tun), Some(Kind::Other));
        assert_eq!(linux("vpn1", &tap), Some(Kind::Other));
        assert_eq!(linux("ppp0", &ppp), Some(Kind::Other));
        assert_eq!(linux("eth0", &ether), None);
        assert_eq!(linux("br0", &bridge), None);
        assert_eq!(linux("eth0", &LinuxLink::default()), None);
    }

    /// Windows: the adapters each VPN installs, as GetAdaptersAddresses lists them.
    #[test]
    fn windows_adapters_are_vpns_by_name_description_or_type() {
        let a = |name, description, if_type, tunnel_type| {
            windows(&WindowsAdapter {
                name,
                description,
                if_type,
                tunnel_type,
            })
        };
        assert_eq!(
            a("Tailscale", "Tailscale Tunnel", 53, 0),
            Some(Kind::Tailscale)
        );
        assert_eq!(a("wt0", "WireGuard Tunnel", 53, 0), Some(Kind::NetBird));
        assert_eq!(
            a("CloudflareWARP", "Cloudflare WARP Interface Tunnel", 53, 0),
            Some(Kind::Warp)
        );
        assert_eq!(
            a("Ethernet 3", "Cloudflare WARP Interface Tunnel", 53, 0),
            Some(Kind::Warp)
        );
        assert_eq!(
            a(
                "ZeroTier One [8056c2e21c000001]",
                "ZeroTier Virtual Port",
                6,
                0
            ),
            Some(Kind::ZeroTier)
        );
        assert_eq!(
            a("office", "WireGuard Tunnel", 53, 0),
            Some(Kind::WireGuard)
        );
        assert_eq!(
            a("Ethernet 4", "TAP-Windows Adapter V9", 6, 0),
            Some(Kind::OpenVpn)
        );
        assert_eq!(
            a(
                "OpenVPN Data Channel Offload",
                "OpenVPN Data Channel Offload",
                53,
                0
            ),
            Some(Kind::OpenVpn)
        );
        assert_eq!(
            a("Local Area Connection", "Wintun Userspace Tunnel", 53, 0),
            Some(Kind::Other)
        );
        assert_eq!(
            a("Office VPN", "WAN Miniport (IKEv2)", 23, 0),
            Some(Kind::Other)
        );
        assert_eq!(a("Tunnel", "Some Tunnel", 131, 1), Some(Kind::Other));
        assert_eq!(
            a("Teredo", "Teredo Tunneling Pseudo-Interface", 131, 14),
            None
        );
        assert_eq!(a("6TO4 Adapter", "Microsoft 6to4 Adapter", 131, 11), None);
        assert_eq!(
            a("Ethernet", "Intel(R) Ethernet Connection I219-V", 6, 0),
            None
        );
        assert_eq!(
            a("vEthernet (WSL)", "Hyper-V Virtual Ethernet Adapter", 6, 0),
            None
        );
        assert_eq!(a("Wi-Fi", "Intel(R) Wi-Fi 6 AX201 160MHz", 71, 0), None);
    }
}
