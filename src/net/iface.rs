//! The network interface a machine uses for farm traffic, as its summary reports it: the kind
//! (Wi-Fi, Ethernet, IP over a Thunderbolt/USB4 cable, a USB adapter, a VPN) and the link
//! speed. The interface is the one the system routes toward the machine's connected peers (the
//! one most of them go through, a VPN's only when all of them do), else toward a documentation
//! address that stands for the default route: a UDP socket is connected to the address (nothing
//! is sent) and its local address names the interface. macOS: the hardware port names `networksetup -listallhardwareports` lists, and
//! the active media (`SIOCGIFMEDIA`) for the speed; Linux: `/sys/class/net/<if>`'s `wireless`,
//! `speed` and `device` (its driver and bus).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

/// What kind of link an interface is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfaceKind {
    WiFi,
    Ethernet,
    /// IP over Thunderbolt or USB4 (a Thunderbolt bridge).
    Thunderbolt,
    /// An Ethernet adapter on USB.
    Usb,
    /// A VPN's tunnel.
    Vpn,
    Other,
}

/// A machine's network interface for farm traffic.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Iface {
    /// The system's name for it (`en0`, `eth0`).
    pub name: String,
    pub kind: IfaceKind,
    /// The link speed, megabits per second (`None`: not known, or Wi-Fi's, which varies).
    pub mbps: Option<u32>,
}

/// A speed as a short word: `10 GbE`-style `10 G`, `2.5 G`, `100 M`.
fn speed(mbps: u32) -> String {
    if mbps >= 1000 {
        let g = f64::from(mbps) / 1000.0;
        if (g - g.round()).abs() < 0.05 {
            format!("{} G", g.round())
        } else {
            format!("{g:.1} G")
        }
    } else {
        format!("{mbps} M")
    }
}

impl Iface {
    /// The word top's column shows: `Wi-Fi`, `10 GbE`, `2.5 GbE`, `100 MbE`, `Ethernet`,
    /// `cable` (Thunderbolt/USB4), `USB 1 GbE`, `USB`, `vpn`, `other`.
    pub fn short(&self) -> String {
        let eth = |m: u32| format!("{}bE", speed(m));
        match (self.kind, self.mbps) {
            (IfaceKind::WiFi, _) => "Wi-Fi".into(),
            (IfaceKind::Ethernet, Some(m)) => eth(m),
            (IfaceKind::Ethernet, None) => "Ethernet".into(),
            (IfaceKind::Thunderbolt, _) => "cable".into(),
            (IfaceKind::Usb, Some(m)) => format!("USB {}", eth(m)),
            (IfaceKind::Usb, None) => "USB".into(),
            (IfaceKind::Vpn, _) => "vpn".into(),
            (IfaceKind::Other, _) => "other".into(),
        }
    }

    /// The words the detail shows: `Ethernet, 10 Gb/s (en7)`, `Wi-Fi (en0)`,
    /// `Thunderbolt/USB4 (bridge0)`.
    pub fn long(&self) -> String {
        let kind = match self.kind {
            IfaceKind::WiFi => "Wi-Fi",
            IfaceKind::Ethernet => "Ethernet",
            IfaceKind::Thunderbolt => "Thunderbolt/USB4",
            IfaceKind::Usb => "USB Ethernet",
            IfaceKind::Vpn => "vpn",
            IfaceKind::Other => "other",
        };
        match self.mbps.filter(|_| self.kind != IfaceKind::WiFi) {
            Some(m) => format!("{kind}, {}b/s ({})", speed(m), self.name),
            None => format!("{kind} ({})", self.name),
        }
    }

    /// Its place among links, slowest first: Wi-Fi, then a VPN, then the rest by speed
    /// (a Thunderbolt/USB4 cable of unknown speed as 10 Gb/s, an unknown wired speed as
    /// 1 Gb/s).
    fn rank(&self) -> u64 {
        match self.kind {
            IfaceKind::WiFi => 0,
            IfaceKind::Vpn => 1,
            IfaceKind::Thunderbolt => u64::from(self.mbps.unwrap_or(10_000)).max(2),
            IfaceKind::Ethernet | IfaceKind::Usb | IfaceKind::Other => {
                u64::from(self.mbps.unwrap_or(1000)).max(2)
            }
        }
    }
}

/// The link between two machines, as fast as its slower end: one end on Wi-Fi makes it Wi-Fi.
/// `None` when either end is not known.
pub fn link<'a>(a: Option<&'a Iface>, b: Option<&'a Iface>) -> Option<&'a Iface> {
    let (a, b) = (a?, b?);
    Some(if b.rank() < a.rank() { b } else { a })
}

/// An address the default route covers, from the documentation range: never contacted.
const DEFAULT_ROUTE: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

/// An interface peers are routed through.
struct Used {
    name: String,
    /// It is a VPN's tunnel.
    vpn: bool,
    /// How many peers.
    peers: usize,
}

/// The one of `count` most peers go through: a VPN's only when all of them are, `default` (the
/// default route's) among equals, then the first by name, so that the answer is the same from
/// one look to the next.
fn most_used(count: Vec<Used>, default: Option<&str>) -> Option<Used> {
    count.into_iter().min_by(|a, b| {
        let key = |u: &Used| (u.vpn, std::cmp::Reverse(u.peers), default != Some(&*u.name));
        key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name))
    })
}

/// The interface farm traffic goes through: the one most of the `peers` (their addresses) are
/// routed through ([`most_used`]), else the default route's (`None`: no route, or this platform
/// can't say).
pub fn detect(peers: &[IpAddr]) -> Option<Iface> {
    #[cfg(feature = "test-hooks")]
    if let Some(i) = test_iface() {
        return i;
    }
    let addrs = super::netif::addresses();
    let name_of = |ip: IpAddr| {
        addrs
            .iter()
            .find(|a| a.addr == ip && !a.loopback)
            .map(|a| a.name.clone())
    };
    let on_vpn = |ip: IpAddr| addrs.iter().any(|a| a.addr == ip && a.on_vpn());
    let mut count: Vec<Used> = Vec::new();
    for ip in peers.iter().filter_map(|&p| super::netif::local_toward(p)) {
        let Some(name) = name_of(ip) else { continue };
        match count.iter_mut().find(|u| u.name == name) {
            Some(u) => u.peers += 1,
            None => count.push(Used {
                name,
                vpn: on_vpn(ip),
                peers: 1,
            }),
        }
    }
    let default = super::netif::local_toward(DEFAULT_ROUTE).and_then(|ip| {
        Some(Used {
            name: name_of(ip)?,
            vpn: on_vpn(ip),
            peers: 0,
        })
    });
    let used = most_used(count, default.as_ref().map(|d| d.name.as_str())).or(default)?;
    let name = used.name;
    if used.vpn {
        return Some(Iface {
            name,
            kind: IfaceKind::Vpn,
            mbps: None,
        });
    }
    Some(sys::describe(&name))
}

/// `MMRC_TEST_IFACE`: `name:kind[:mbps]` (`wifi`, `ethernet`, `thunderbolt`, `usb`, `vpn`),
/// or `none`.
#[cfg(feature = "test-hooks")]
fn test_iface() -> Option<Option<Iface>> {
    let v = std::env::var("MMRC_TEST_IFACE").ok()?;
    if v == "none" {
        return Some(None);
    }
    let mut p = v.split(':');
    let name = p.next()?.to_string();
    let kind = match p.next()? {
        "wifi" => IfaceKind::WiFi,
        "ethernet" => IfaceKind::Ethernet,
        "thunderbolt" => IfaceKind::Thunderbolt,
        "usb" => IfaceKind::Usb,
        "vpn" => IfaceKind::Vpn,
        _ => IfaceKind::Other,
    };
    let mbps = p.next().and_then(|m| m.parse().ok());
    Some(Some(Iface { name, kind, mbps }))
}

/// `networksetup -listallhardwareports`: each device's hardware port name.
pub fn parse_hardware_ports(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut port: Option<&str> = None;
    for l in text.lines() {
        if let Some(p) = l.strip_prefix("Hardware Port: ") {
            port = Some(p.trim());
        } else if let (Some(d), Some(p)) = (l.strip_prefix("Device: "), port.take()) {
            out.insert(d.trim().to_string(), p.to_string());
        }
    }
    out
}

/// The kind a macOS hardware port name says: `Wi-Fi`; `Thunderbolt Bridge` and
/// `Thunderbolt 1` (IP over a Thunderbolt/USB4 port); a name with `USB` in it; else wired (a
/// `Thunderbolt Ethernet` adapter is Ethernet).
pub fn port_kind(port: &str) -> IfaceKind {
    let tb_port = port
        .strip_prefix("Thunderbolt ")
        .is_some_and(|r| r == "Bridge" || r.chars().all(|c| c.is_ascii_digit()));
    if port == "Wi-Fi" || port == "AirPort" {
        IfaceKind::WiFi
    } else if tb_port {
        IfaceKind::Thunderbolt
    } else if port.contains("USB") {
        IfaceKind::Usb
    } else {
        IfaceKind::Ethernet
    }
}

/// The speed of an active Ethernet media word (`SIOCGIFMEDIA`'s `ifm_active`), megabits per
/// second: its subtype, the low five bits plus the extended ones.
pub fn media_mbps(active: i32) -> Option<u32> {
    const IFM_ETHER: i32 = 0x20;
    const IFM_NMASK: i32 = 0xe0;
    if active & IFM_NMASK != IFM_ETHER {
        return None;
    }
    let sub = (active & 0x1f) | ((active & 0x7800) >> 6);
    Some(match sub {
        3 | 4 | 5 | 12 | 13 => 10,
        6..=10 => 100,
        11 | 14 | 15 | 16 | 24 | 25 => 1000,
        18 | 19 | 20 | 21 | 26..=29 => 10_000,
        22 | 31 => 2500,
        23 => 5000,
        30 => 20_000,
        _ => return None,
    })
}

/// A Linux interface described from its sysfs dir (`root` is `/sys/class/net`): `wireless`
/// or `phy80211` make it Wi-Fi; a `thunderbolt` driver or bus (Thunderbolt and USB4) a cable; a
/// `usb` bus a USB adapter; a VPN's interface ([`crate::net::vpn::classify::linux`]) a VPN;
/// else Ethernet, at the speed `speed` gives (Mb/s; `-1` or none: not known).
pub fn linux_describe(root: &std::path::Path, name: &str) -> Iface {
    let dir = root.join(name);
    let base = |p: &str| {
        std::fs::read_link(dir.join(p))
            .ok()
            .and_then(|l| l.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_default()
    };
    let (driver, bus) = (base("device/driver"), base("device/subsystem"));
    let mbps = std::fs::read_to_string(dir.join("speed"))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&m| m > 0)
        .and_then(|m| u32::try_from(m).ok());
    let kind = if dir.join("wireless").exists() || dir.join("phy80211").exists() {
        IfaceKind::WiFi
    } else if driver.contains("thunderbolt")
        || bus == "thunderbolt"
        || name.starts_with("thunderbolt")
    {
        IfaceKind::Thunderbolt
    } else if bus == "usb" {
        IfaceKind::Usb
    } else if crate::net::vpn::classify::linux(name, &crate::sys::vpn::linux_link(root, name))
        .is_some()
    {
        IfaceKind::Vpn
    } else if dir.join("device").exists() {
        IfaceKind::Ethernet
    } else {
        IfaceKind::Other
    };
    Iface {
        name: name.to_string(),
        kind,
        mbps: mbps.filter(|_| kind != IfaceKind::WiFi),
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::{Iface, IfaceKind};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// The hardware port names are read again at most this often (a device not in them: at
    /// most every [`PORTS_RETRY`]).
    const PORTS_EVERY: Duration = Duration::from_secs(600);
    const PORTS_RETRY: Duration = Duration::from_secs(60);

    static PORTS: Mutex<Option<(HashMap<String, String>, Instant)>> = Mutex::new(None);

    fn port_of(name: &str) -> Option<String> {
        let mut g = PORTS.lock().unwrap_or_else(|p| p.into_inner());
        let due = match g.as_ref() {
            None => true,
            Some((m, at)) => {
                at.elapsed() >= PORTS_EVERY
                    || (!m.contains_key(name) && at.elapsed() >= PORTS_RETRY)
            }
        };
        if due {
            let spec = crate::spawn::Spec {
                program: "/usr/sbin/networksetup".into(),
                args: vec!["-listallhardwareports".into()],
                env: Vec::new(),
                cwd: None,
            };
            let m = crate::spawn::output(&spec)
                .ok()
                .map(|o| super::parse_hardware_ports(&String::from_utf8_lossy(&o.stdout)))
                .unwrap_or_default();
            *g = Some((m, Instant::now()));
        }
        g.as_ref().and_then(|(m, _)| m.get(name).cloned())
    }

    /// `struct ifmediareq` (`<net/if.h>`, packed to 4 bytes: 44 bytes on 64-bit).
    #[repr(C, packed(4))]
    struct IfMediaReq {
        name: [libc::c_char; libc::IFNAMSIZ],
        current: libc::c_int,
        mask: libc::c_int,
        status: libc::c_int,
        active: libc::c_int,
        count: libc::c_int,
        ulist: *mut libc::c_int,
    }

    /// `_IOWR('i', 56, struct ifmediareq)`.
    const SIOCGIFMEDIA: libc::c_ulong = 0xc000_0000
        | (((std::mem::size_of::<IfMediaReq>() & 0x1fff) as libc::c_ulong) << 16)
        | ((b'i' as libc::c_ulong) << 8)
        | 56;

    /// The interface's active media word, if it has an active link.
    fn active_media(name: &str) -> Option<i32> {
        if name.len() >= libc::IFNAMSIZ {
            return None;
        }
        // SAFETY: plain old data; zero is a valid value of every field.
        let mut req: IfMediaReq = unsafe { std::mem::zeroed() };
        for (d, s) in req.name.iter_mut().zip(name.bytes()) {
            *d = s as libc::c_char;
        }
        // SAFETY: a datagram socket for the ioctl, closed below.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return None;
        }
        // SAFETY: `req` is a valid ifmediareq with no list asked for (count 0).
        let r = unsafe { libc::ioctl(fd, SIOCGIFMEDIA, &mut req) };
        // SAFETY: `fd` is ours.
        unsafe { libc::close(fd) };
        const IFM_AVALID: i32 = 1;
        const IFM_ACTIVE: i32 = 2;
        (r == 0 && req.status & (IFM_AVALID | IFM_ACTIVE) == IFM_AVALID | IFM_ACTIVE)
            .then_some(req.active)
    }

    pub fn describe(name: &str) -> Iface {
        let kind = match port_of(name) {
            Some(p) => super::port_kind(&p),
            None if name.starts_with("utun") => IfaceKind::Other,
            None => IfaceKind::Ethernet,
        };
        let mbps = match kind {
            IfaceKind::Ethernet | IfaceKind::Usb => active_media(name).and_then(super::media_mbps),
            _ => None,
        };
        Iface {
            name: name.to_string(),
            kind,
            mbps,
        }
    }

    #[test]
    fn media_request_has_the_sdk_layout() {
        assert_eq!(std::mem::size_of::<IfMediaReq>(), 44);
        assert_eq!(SIOCGIFMEDIA, 0xc02c_6938);
    }
}

#[cfg(target_os = "linux")]
mod sys {
    pub fn describe(name: &str) -> super::Iface {
        super::linux_describe(std::path::Path::new("/sys/class/net"), name)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod sys {
    pub fn describe(name: &str) -> super::Iface {
        super::Iface {
            name: name.to_string(),
            kind: super::IfaceKind::Other,
            mbps: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(kind: IfaceKind, mbps: Option<u32>) -> Iface {
        Iface {
            name: "en0".into(),
            kind,
            mbps,
        }
    }

    #[test]
    fn words_name_the_kind_and_speed() {
        let w = |k, m| iface(k, m).short();
        assert_eq!(w(IfaceKind::WiFi, None), "Wi-Fi");
        assert_eq!(w(IfaceKind::Ethernet, Some(10_000)), "10 GbE");
        assert_eq!(w(IfaceKind::Ethernet, Some(2500)), "2.5 GbE");
        assert_eq!(w(IfaceKind::Ethernet, Some(1000)), "1 GbE");
        assert_eq!(w(IfaceKind::Ethernet, Some(100)), "100 MbE");
        assert_eq!(w(IfaceKind::Ethernet, None), "Ethernet");
        assert_eq!(w(IfaceKind::Thunderbolt, None), "cable");
        assert_eq!(w(IfaceKind::Thunderbolt, Some(40_000)), "cable");
        assert_eq!(w(IfaceKind::Usb, Some(1000)), "USB 1 GbE");
        assert_eq!(w(IfaceKind::Vpn, None), "vpn");
        assert_eq!(
            iface(IfaceKind::Ethernet, Some(10_000)).long(),
            "Ethernet, 10 Gb/s (en0)"
        );
        assert_eq!(iface(IfaceKind::WiFi, Some(866)).long(), "Wi-Fi (en0)");
        assert_eq!(
            iface(IfaceKind::Thunderbolt, None).long(),
            "Thunderbolt/USB4 (en0)"
        );
        assert_eq!(
            iface(IfaceKind::Thunderbolt, Some(20_000)).long(),
            "Thunderbolt/USB4, 20 Gb/s (en0)"
        );
    }

    /// The interface most peers go through, in whatever order they are listed; a VPN's only
    /// when no peer goes another way.
    #[test]
    fn the_interface_shown_is_the_same_in_any_order_of_peers() {
        let of = |list: &[(&str, bool, usize)], default: Option<&str>| {
            let used = |&(name, vpn, peers): &(&str, bool, usize)| Used {
                name: name.to_string(),
                vpn,
                peers,
            };
            let one = most_used(list.iter().map(used).collect(), default).map(|u| u.name);
            let two = most_used(list.iter().rev().map(used).collect(), default).map(|u| u.name);
            assert_eq!(one, two);
            one.unwrap_or_default()
        };
        assert_eq!(of(&[("tun0", true, 3), ("en0", false, 1)], None), "en0");
        assert_eq!(of(&[("tun0", true, 2)], Some("en0")), "tun0");
        let two = |a, b| [("en0", false, a), ("en1", false, b)];
        assert_eq!(of(&two(1, 2), Some("en0")), "en1");
        assert_eq!(of(&two(1, 1), Some("en1")), "en1");
        assert_eq!(of(&two(1, 1), None), "en0");
        assert_eq!(of(&[], Some("en0")), "");
    }

    /// A link is as fast as its slower end: one end on Wi-Fi makes it Wi-Fi; an end not
    /// known makes it not known.
    #[test]
    fn a_link_is_its_slower_end() {
        let wifi = iface(IfaceKind::WiFi, None);
        let ten = iface(IfaceKind::Ethernet, Some(10_000));
        let one = iface(IfaceKind::Ethernet, Some(1000));
        let tb = iface(IfaceKind::Thunderbolt, Some(40_000));
        let cable = iface(IfaceKind::Thunderbolt, None);
        let tail = iface(IfaceKind::Vpn, None);
        assert_eq!(link(Some(&ten), Some(&wifi)), Some(&wifi));
        assert_eq!(link(Some(&wifi), Some(&ten)), Some(&wifi));
        assert_eq!(link(Some(&ten), Some(&one)), Some(&one));
        assert_eq!(link(Some(&tb), Some(&ten)), Some(&ten));
        assert_eq!(link(Some(&cable), Some(&one)), Some(&one));
        assert_eq!(link(Some(&tb), Some(&cable)), Some(&cable));
        assert_eq!(link(Some(&cable), Some(&wifi)), Some(&wifi));
        assert_eq!(link(Some(&tail), Some(&one)), Some(&tail));
        assert_eq!(link(Some(&tail), Some(&wifi)), Some(&wifi));
        assert_eq!(link(Some(&ten), None), None);
        assert_eq!(link(None, Some(&ten)), None);
    }

    #[test]
    fn mac_ports_and_media_give_kind_and_speed() {
        let text = "\nHardware Port: Thunderbolt Ethernet Slot 0\nDevice: en7\nEthernet Address: \
                    00:00:00:00:00:01\n\nHardware Port: Thunderbolt Bridge\nDevice: bridge0\n\
                    Ethernet Address: 00:00:00:00:00:02\n\nHardware Port: Wi-Fi\nDevice: en0\n\
                    \nHardware Port: Thunderbolt 1\nDevice: en1\n\nHardware Port: USB 10/100/1000 \
                    LAN\nDevice: en8\n\nVLAN Configurations\n===================\n";
        let p = parse_hardware_ports(text);
        assert_eq!(p["en7"], "Thunderbolt Ethernet Slot 0");
        assert_eq!(p.len(), 5);
        assert_eq!(port_kind(&p["en7"]), IfaceKind::Ethernet);
        assert_eq!(port_kind(&p["bridge0"]), IfaceKind::Thunderbolt);
        assert_eq!(port_kind(&p["en1"]), IfaceKind::Thunderbolt);
        assert_eq!(port_kind(&p["en0"]), IfaceKind::WiFi);
        assert_eq!(port_kind(&p["en8"]), IfaceKind::Usb);
        // Ethernet (0x20) with subtypes 10GBASE-T, 1000BASE-T, 2.5GBASE-T, 100BASE-TX.
        assert_eq!(media_mbps(0x20 | 21), Some(10_000));
        assert_eq!(media_mbps(0x20 | 16), Some(1000));
        assert_eq!(media_mbps(0x20 | 22), Some(2500));
        assert_eq!(media_mbps(0x20 | 6), Some(100));
        assert_eq!(media_mbps(0x80 | 6), None, "not Ethernet media");
        assert_eq!(media_mbps(0x20), None, "autoselect, no subtype");
    }

    #[test]
    fn linux_sysfs_gives_kind_and_speed() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let dev = |name: &str, speed: &str, driver: &str, bus: &str| {
            let d = root.join(name);
            std::fs::create_dir_all(d.join("dev")).unwrap();
            std::fs::write(d.join("speed"), speed).unwrap();
            let drv = root.join(format!("drivers/{driver}"));
            let sub = root.join(format!("bus/{bus}"));
            std::fs::create_dir_all(&drv).unwrap();
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::create_dir_all(d.join("dev")).unwrap();
            crate::sys::fs::symlink(d.join("dev"), d.join("device")).unwrap();
            crate::sys::fs::symlink(&drv, d.join("dev/driver")).unwrap();
            crate::sys::fs::symlink(&sub, d.join("dev/subsystem")).unwrap();
        };
        dev("eth0", "10000\n", "ixgbe", "pci");
        dev("enx0", "2500\n", "r8152", "usb");
        dev("tb0", "-1\n", "thunderbolt-net", "thunderbolt");
        dev("wlan0", "-1\n", "iwlwifi", "pci");
        std::fs::create_dir_all(root.join("wlan0/wireless")).unwrap();
        let d = |n: &str| linux_describe(root, n);
        assert_eq!(d("eth0").short(), "10 GbE");
        assert_eq!(d("enx0").short(), "USB 2.5 GbE");
        assert_eq!(d("tb0").kind, IfaceKind::Thunderbolt);
        assert_eq!(d("tb0").mbps, None);
        assert_eq!(d("wlan0").short(), "Wi-Fi");
        std::fs::create_dir_all(root.join("tailscale0")).unwrap();
        assert_eq!(d("tailscale0").kind, IfaceKind::Vpn);
        std::fs::create_dir_all(root.join("lo")).unwrap();
        assert_eq!(d("lo").kind, IfaceKind::Other);
    }

    /// This machine routes a documentation address through some interface, or has none.
    #[test]
    fn detect_names_an_interface_or_none() {
        if let Some(i) = detect(&[]) {
            assert!(!i.name.is_empty(), "{i:?}");
        }
    }
}
