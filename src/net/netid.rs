//! The networks this machine is on: per interface, the hardware address of its default
//! gateway and its subnet, and whether the network can ever count as private.

use super::netif::{IfAddr, same_subnet};
use std::net::{IpAddr, Ipv4Addr};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::time::Duration;

/// A network this machine is on, through one interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    /// Its id ([`network_id`]): the same for every machine on it.
    pub id: String,
    /// The interface (`en0`).
    pub iface: String,
    /// This machine's address on it, and the subnet's prefix length.
    pub addr: IpAddr,
    pub prefix: u8,
    /// The gateway's hardware address (`1a:2b:3c:4d:5e:6f`).
    pub gateway: String,
    /// Why it never counts as private (`None`: it may).
    pub never_private: Option<String>,
}

impl Network {
    /// Whether `addr` is on this network's subnet.
    pub fn holds(&self, addr: IpAddr) -> bool {
        same_subnet(self.addr, addr.to_canonical(), self.prefix)
    }

    /// `en0 (gateway 1a:2b:…)`.
    pub fn label(&self) -> String {
        let short: String = self.gateway.chars().take(5).collect();
        format!("{} (gateway {short}:…)", self.iface)
    }

    /// The subnet, `192.168.1.0/24`.
    pub fn subnet(&self) -> String {
        subnet_text(self.addr, self.prefix)
    }
}

/// `addr`'s subnet of `prefix` bits as text.
fn subnet_text(addr: IpAddr, prefix: u8) -> String {
    match addr {
        IpAddr::V4(a) => {
            let p = u32::from(prefix.min(32));
            let mask = if p == 0 { 0 } else { u32::MAX << (32 - p) };
            format!("{}/{p}", Ipv4Addr::from(u32::from(a) & mask))
        }
        IpAddr::V6(a) => format!("{a}/{prefix}"),
    }
}

/// The id of the network with gateway hardware address `gateway` and subnet `subnet`: 12 hex
/// digits.
pub fn network_id(gateway: &str, subnet: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"mmrc network v1\0");
    h.update(gateway.as_bytes());
    h.update(b"\0");
    h.update(subnet.as_bytes());
    crate::net::identity::hex(&h.finalize().as_bytes()[..6])
}

/// Interface name prefixes of links that are never a private network: tunnels, VPNs, Apple
/// peer-to-peer links, bridges and virtual machine or container networks.
const VIRTUAL_IFACES: &[&str] = &[
    "utun",
    "tun",
    "tap",
    "ipsec",
    "ppp",
    "wg",
    "awdl",
    "llw",
    "bridge",
    "docker",
    "br-",
    "veth",
    "virbr",
    "vmnet",
    "vboxnet",
    "zt",
    "feth",
    "tailscale",
    "wt",
    "CloudflareWARP",
    "nebula",
    "nm-",
    "netmaker",
    "lo",
    "gif",
    "stf",
];

/// Gateway hardware address prefixes that are shared or virtual: VRRP, HSRP, and the defaults
/// of QEMU/libvirt/Lima, VirtualBox, Docker, VMware, Hyper-V and Parallels.
const VIRTUAL_GATEWAYS: &[(&str, &str)] = &[
    ("00:00:5e:00:01:", "a VRRP gateway (shared by routers)"),
    ("00:00:5e:00:02:", "a VRRP gateway (shared by routers)"),
    ("00:00:0c:07:ac:", "an HSRP gateway (shared by routers)"),
    ("00:00:0c:9f:f", "an HSRP gateway (shared by routers)"),
    ("52:54:00:", "a virtual machine's network"),
    ("08:00:27:", "a VirtualBox network"),
    ("0a:00:27:", "a VirtualBox network"),
    ("02:42:", "a Docker network"),
    ("00:50:56:", "a VMware network"),
    ("00:0c:29:", "a VMware network"),
    ("00:05:69:", "a VMware network"),
    ("00:15:5d:", "a Hyper-V network"),
    ("00:1c:42:", "a Parallels network"),
];

/// Why a network on `iface` with gateway `gateway` never counts as private, if it never does.
pub fn never_private(iface: &str, gateway: &str) -> Option<String> {
    if VIRTUAL_IFACES.iter().any(|p| iface.starts_with(p)) {
        return Some(format!("{iface} is a tunnel or virtual link"));
    }
    VIRTUAL_GATEWAYS
        .iter()
        .find(|(p, _)| gateway.starts_with(p))
        .map(|(_, why)| format!("its gateway is {why}"))
}

/// `mac` with each byte as two lowercase hex digits (`a:b:c:d:e:f` → `0a:0b:…`); `None` unless
/// it is six bytes and not all zeros or all ones.
pub fn normal_mac(mac: &str) -> Option<String> {
    let parts: Vec<&str> = mac.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (b, p) in bytes.iter_mut().zip(&parts) {
        if p.is_empty() || p.len() > 2 {
            return None;
        }
        *b = u8::from_str_radix(p, 16).ok()?;
    }
    if bytes == [0; 6] || bytes == [0xff; 6] {
        return None;
    }
    Some(
        bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":"),
    )
}

/// A default gateway: the interface it is reached through, and its hardware address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gateway {
    pub iface: String,
    pub mac: String,
}

/// The networks this machine is on now: one per interface address with a default gateway
/// whose hardware address is known (IPv4).
pub fn networks() -> Vec<Network> {
    of(&super::netif::addresses(), &gateways())
}

/// The networks of `addrs` given `gateways`.
pub fn of(addrs: &[IfAddr], gateways: &[Gateway]) -> Vec<Network> {
    let mut out = Vec::new();
    for a in addrs {
        if !a.addr.is_ipv4() || !a.reachable() && !cfg!(feature = "test-hooks") {
            continue;
        }
        let Some(g) = gateways.iter().find(|g| g.iface == a.name) else {
            continue;
        };
        let subnet = subnet_text(a.addr, a.prefix);
        out.push(Network {
            id: network_id(&g.mac, &subnet),
            iface: a.name.clone(),
            addr: a.addr,
            prefix: a.prefix,
            gateway: g.mac.clone(),
            never_private: if let Some(k) = a.vpn_kind() {
                Some(format!("{} is on a VPN ({})", a.addr, k.name()))
            } else {
                never_private(&a.name, &g.mac)
            },
        });
    }
    out
}

/// The network of `networks` whose subnet holds `addr`.
pub fn toward(networks: &[Network], addr: IpAddr) -> Option<&Network> {
    networks.iter().find(|n| n.holds(addr))
}

/// This machine's default gateways and their hardware addresses.
pub fn gateways() -> Vec<Gateway> {
    #[cfg(feature = "test-hooks")]
    if let Ok(v) = std::env::var("MMRC_TEST_GATEWAYS") {
        return v
            .split(',')
            .filter_map(|e| {
                let (iface, mac) = e.split_once('=')?;
                Some(Gateway {
                    iface: iface.to_string(),
                    mac: normal_mac(mac)?,
                })
            })
            .collect();
    }
    #[cfg(target_os = "macos")]
    {
        mac_gateways()
    }
    #[cfg(target_os = "linux")]
    {
        linux_gateways(
            &std::fs::read_to_string("/proc/net/route").unwrap_or_default(),
            &std::fs::read_to_string("/proc/net/arp").unwrap_or_default(),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// `program` run with `input` on its stdin, its stdout (`None` if it can't run, fails or takes
/// longer than 5 s).
#[cfg(target_os = "macos")]
fn run(program: &str, args: &[&str], input: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read while it runs: a VPN's service may list more routes than a pipe holds.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?.ok()?;
    (status.success()).then(|| String::from_utf8_lossy(&out).into_owned())
}

/// The gateways the system configuration store names, per service: its interface and the
/// router's resolved hardware address.
#[cfg(target_os = "macos")]
fn mac_gateways() -> Vec<Gateway> {
    let Some(list) = run(
        "/usr/sbin/scutil",
        &[],
        "list State:/Network/Service/[^/]+/IPv4\n",
    ) else {
        return Vec::new();
    };
    let keys: Vec<&str> = list
        .lines()
        .filter_map(|l| l.split_once(" = ").map(|(_, k)| k.trim()))
        .filter(|k| k.starts_with("State:/Network/Service/"))
        .collect();
    if keys.is_empty() {
        return Vec::new();
    }
    let script: String = keys.iter().map(|k| format!("show {k}\n")).collect();
    let Some(shown) = run("/usr/sbin/scutil", &[], &script) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (iface, router, mac) in parse_scutil(&shown) {
        let mac = mac.or_else(|| router.and_then(arp_lookup));
        if let Some(mac) = mac
            && !out.iter().any(|g: &Gateway| g.iface == iface)
        {
            out.push(Gateway { iface, mac });
        }
    }
    out
}

/// `arp -n`'s hardware address for `ip`.
#[cfg(target_os = "macos")]
fn arp_lookup(ip: Ipv4Addr) -> Option<String> {
    let out = run("/usr/sbin/arp", &["-n", &ip.to_string()], "")?;
    let at = out.split(" at ").nth(1)?;
    normal_mac(at.split_whitespace().next()?)
}

/// From `scutil`'s `show` of service IPv4 states: each one's interface, router and the
/// router's hardware address (resolved, else from the network signature).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_scutil(text: &str) -> Vec<(String, Option<Ipv4Addr>, Option<String>)> {
    /// A state being read: interface, router, resolved and signed hardware addresses.
    type State = (
        Option<String>,
        Option<Ipv4Addr>,
        Option<String>,
        Option<String>,
    );
    let mut out = Vec::new();
    let mut cur: Option<State> = None;
    let mut finish = |c: Option<State>| {
        if let Some((Some(iface), router, resolved, signed)) = c {
            out.push((iface, router, resolved.or(signed)));
        }
    };
    for line in text.lines() {
        if line.starts_with("<dictionary>") {
            finish(cur.take());
            cur = Some((None, None, None, None));
            continue;
        }
        let Some(c) = cur.as_mut() else { continue };
        // Top-level keys only: two spaces, then a key.
        let Some(rest) = line.strip_prefix("  ") else {
            continue;
        };
        if rest.starts_with(' ') {
            continue;
        }
        let Some((k, v)) = rest.split_once(" : ") else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "InterfaceName" => c.0 = Some(v.to_string()),
            "Router" => c.1 = v.parse().ok(),
            "ARPResolvedHardwareAddress" => c.2 = normal_mac(v),
            "NetworkSignature" => {
                c.3 = v
                    .split(';')
                    .find_map(|p| p.strip_prefix("IPv4.RouterHardwareAddress="))
                    .and_then(normal_mac);
            }
            _ => {}
        }
    }
    finish(cur.take());
    out
}

/// From `/proc/net/route` and `/proc/net/arp`: each interface's default gateway and its
/// hardware address.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_gateways(route: &str, arp: &str) -> Vec<Gateway> {
    let mut out = Vec::new();
    for line in route.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 || f[1] != "00000000" {
            continue;
        }
        let Ok(gw) = u32::from_str_radix(f[2], 16) else {
            continue;
        };
        if gw == 0 {
            continue;
        }
        // The table holds it in host (little-endian) order.
        let ip = Ipv4Addr::from(gw.swap_bytes()).to_string();
        let mac = arp.lines().skip(1).find_map(|l| {
            let a: Vec<&str> = l.split_whitespace().collect();
            (a.len() >= 6 && a[0] == ip && a[5] == f[0])
                .then(|| normal_mac(a[3]))
                .flatten()
        });
        if let Some(mac) = mac
            && !out.iter().any(|g: &Gateway| g.iface == f[0])
        {
            out.push(Gateway {
                iface: f[0].to_string(),
                mac,
            });
        }
    }
    out
}

/// Whether this machine stays put: it has no battery (a desktop or a server).
pub fn stationary() -> bool {
    #[cfg(feature = "test-hooks")]
    if let Ok(v) = std::env::var("MMRC_TEST_STATIONARY") {
        return v == "1";
    }
    static ONCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ONCE.get_or_init(has_no_battery)
}

/// Whether this machine has no battery.
fn has_no_battery() -> bool {
    #[cfg(target_os = "macos")]
    {
        run("/usr/bin/pmset", &["-g", "batt"], "").is_some_and(|o| !o.contains("InternalBattery"))
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(dir) = std::fs::read_dir("/sys/class/power_supply") else {
            return true;
        };
        !dir.flatten().any(|e| {
            let p = e.path();
            let read = |f: &str| std::fs::read_to_string(p.join(f)).unwrap_or_default();
            read("type").trim() == "Battery" && read("scope").trim() != "Device"
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macs_are_normalized_and_blanks_refused() {
        assert_eq!(
            normal_mac("a:b:c:d:e:f").as_deref(),
            Some("0a:0b:0c:0d:0e:0f")
        );
        assert_eq!(
            normal_mac("AA-BB-CC-DD-EE-FF").as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
        assert_eq!(normal_mac("00:00:00:00:00:00"), None);
        assert_eq!(normal_mac("ff:ff:ff:ff:ff:ff"), None);
        assert_eq!(normal_mac("aa:bb:cc"), None);
        assert_eq!(normal_mac("aa:bb:cc:dd:ee:fff"), None);
    }

    #[test]
    fn tunnels_and_shared_gateways_are_never_private() {
        let home = "1a:2b:3c:4d:5e:6f";
        assert_eq!(never_private("en0", home), None);
        assert_eq!(never_private("eth0", home), None);
        for iface in [
            "utun3",
            "awdl0",
            "llw0",
            "bridge100",
            "wg0",
            "docker0",
            "tailscale0",
            "wt0",
            "zt3jnf7l2k",
            "feth2183",
            "CloudflareWARP",
            "nebula1",
            "nm-office",
        ] {
            assert!(never_private(iface, home).is_some(), "{iface}");
        }
        for gw in [
            "00:00:5e:00:01:07",
            "00:00:0c:07:ac:01",
            "52:54:00:12:34:56",
            "08:00:27:aa:bb:cc",
            "02:42:ac:11:00:01",
            "00:50:56:01:02:03",
        ] {
            assert!(never_private("en0", gw).is_some(), "{gw}");
        }
    }

    #[test]
    fn ids_depend_on_gateway_and_subnet() {
        let a = network_id("1a:2b:3c:4d:5e:6f", "192.168.1.0/24");
        assert_eq!(a.len(), 12);
        assert_eq!(a, network_id("1a:2b:3c:4d:5e:6f", "192.168.1.0/24"));
        assert_ne!(a, network_id("1a:2b:3c:4d:5e:70", "192.168.1.0/24"));
        assert_ne!(a, network_id("1a:2b:3c:4d:5e:6f", "192.168.2.0/24"));
    }

    #[test]
    fn networks_come_from_interfaces_with_a_gateway() {
        let addr = |name: &str, a: &str, prefix| IfAddr {
            name: name.into(),
            addr: a.parse().unwrap(),
            prefix,
            loopback: false,
            direct: false,
            index: 0,
            vpn: None,
        };
        let addrs = vec![
            addr("en0", "192.168.1.90", 24),
            addr("en0", "fd00::5", 64),
            addr("en1", "10.0.0.7", 8),
            addr("utun3", "100.64.0.2", 10),
        ];
        let gws = vec![
            Gateway {
                iface: "en0".into(),
                mac: "1a:2b:3c:4d:5e:6f".into(),
            },
            Gateway {
                iface: "utun3".into(),
                mac: "1a:2b:3c:4d:5e:70".into(),
            },
        ];
        let nets = of(&addrs, &gws);
        assert_eq!(nets.len(), 2);
        assert_eq!(nets[0].iface, "en0");
        assert_eq!(nets[0].subnet(), "192.168.1.0/24");
        assert_eq!(nets[0].never_private, None);
        assert_eq!(nets[0].label(), "en0 (gateway 1a:2b:…)");
        assert!(nets[1].never_private.is_some());
        let on = toward(&nets, "192.168.1.20".parse().unwrap()).unwrap();
        assert_eq!(on.iface, "en0");
        let mapped: IpAddr = "::ffff:192.168.1.20".parse().unwrap();
        assert_eq!(toward(&nets, mapped).unwrap().iface, "en0");
        assert!(toward(&nets, "10.0.0.9".parse().unwrap()).is_none());
        // A VPN address is never on a private network, whatever its interface.
        let vpn = of(
            &[addr("en5", "100.70.0.2", 10)],
            &[Gateway {
                iface: "en5".into(),
                mac: "1a:2b:3c:4d:5e:71".into(),
            }],
        );
        assert!(vpn[0].never_private.is_some());
        // So is any address on a VPN's interface, whatever its range.
        let mut zt = addr("zt3jnf7l2k", "10.147.17.5", 24);
        zt.vpn = Some(crate::net::vpn::Kind::ZeroTier);
        let vpn = of(
            &[zt],
            &[Gateway {
                iface: "zt3jnf7l2k".into(),
                mac: "1a:2b:3c:4d:5e:72".into(),
            }],
        );
        assert_eq!(
            vpn[0].never_private.as_deref(),
            Some("10.147.17.5 is on a VPN (ZeroTier)")
        );
    }

    #[test]
    fn scutil_states_give_interface_and_router_hardware() {
        let text = "<dictionary> {\n  ARPResolvedHardwareAddress : a:b:c:d:e:f\n  \
            ARPResolvedIPAddress : 192.168.1.1\n  AdditionalRoutes : <array> {\n    0 : \
            <dictionary> {\n      DestinationAddress : 192.168.1.90\n    }\n  }\n  \
            InterfaceName : en7\n  NetworkSignature : \
            IPv4.Router=192.168.1.1;IPv4.RouterHardwareAddress=a:b:c:d:e:f\n  Router : \
            192.168.1.1\n}\n<dictionary> {\n  InterfaceName : en0\n  NetworkSignature : \
            IPv4.Router=10.0.0.1;IPv4.RouterHardwareAddress=11:22:33:44:55:66\n  Router : \
            10.0.0.1\n}\n<dictionary> {\n  InterfaceName : utun8\n}\n";
        let got = parse_scutil(text);
        assert_eq!(
            got,
            vec![
                (
                    "en7".to_string(),
                    Some(Ipv4Addr::new(192, 168, 1, 1)),
                    Some("0a:0b:0c:0d:0e:0f".to_string())
                ),
                (
                    "en0".to_string(),
                    Some(Ipv4Addr::new(10, 0, 0, 1)),
                    Some("11:22:33:44:55:66".to_string())
                ),
                ("utun8".to_string(), None, None),
            ]
        );
    }

    /// More than a pipe holds is read, and what goes in comes out.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_long_answer_is_read_to_its_end() {
        let long = "x".repeat(300_000);
        assert_eq!(run("/bin/cat", &[], &long), Some(long));
        assert_eq!(run("/usr/bin/false", &[], ""), None);
    }

    #[test]
    fn linux_tables_give_each_default_gateway() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
            eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n\
            eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\n\
            wg0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\n";
        let arp = "IP address       HW type     Flags       HW address            Mask     Device\n\
            192.168.1.1      0x1         0x2         1a:2b:3c:4d:5e:6f     *        eth0\n";
        assert_eq!(
            linux_gateways(route, arp),
            vec![Gateway {
                iface: "eth0".into(),
                mac: "1a:2b:3c:4d:5e:6f".into()
            }]
        );
    }
}
