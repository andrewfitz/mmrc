//! Which VPN an interface is, from what this system says of it ([`crate::net::vpn::classify`]):
//! macOS by its name and point-to-point flag, Linux by its name and sysfs, Windows by its
//! adapter's name, description and types (read with the adapters, in
//! [`crate::net::netif`]).

#[cfg(unix)]
use crate::net::vpn::Kind;
use crate::net::vpn::classify::LinuxLink;
use std::path::Path;

/// What sysfs under `root` (`/sys/class/net`) says of interface `name`.
pub fn linux_link(root: &Path, name: &str) -> LinuxLink {
    let dir = root.join(name);
    let devtype = std::fs::read_to_string(dir.join("uevent"))
        .ok()
        .and_then(|u| {
            u.lines()
                .find_map(|l| l.strip_prefix("DEVTYPE=").map(|t| t.trim().to_string()))
        });
    LinuxLink {
        arphrd: std::fs::read_to_string(dir.join("type"))
            .ok()
            .and_then(|t| t.trim().parse().ok()),
        tun: dir.join("tun_flags").exists(),
        devtype,
    }
}

/// The VPN interface `name` is, `point_to_point` as `getifaddrs` flags it (`None`: no VPN's).
#[cfg(unix)]
pub fn kind(name: &str, point_to_point: bool) -> Option<Kind> {
    #[cfg(target_os = "macos")]
    {
        crate::net::vpn::classify::macos(name, point_to_point)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = point_to_point;
        crate::net::vpn::classify::linux(name, &linux_link(Path::new("/sys/class/net"), name))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        crate::net::vpn::classify::macos(name, point_to_point)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::vpn::Kind;
    use crate::net::vpn::classify::linux;

    /// sysfs as the kernel lays it out for a tun device, a WireGuard device and an Ethernet
    /// card.
    #[test]
    fn sysfs_gives_the_link_type_tun_flags_and_device_type() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let dev = |name: &str, ty: &str, uevent: &str, tun: bool| {
            let d = root.join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("type"), format!("{ty}\n")).unwrap();
            std::fs::write(d.join("uevent"), uevent).unwrap();
            if tun {
                std::fs::write(d.join("tun_flags"), "0x1001\n").unwrap();
            }
        };
        dev(
            "tailscale0",
            "65534",
            "INTERFACE=tailscale0\nIFINDEX=5\n",
            true,
        );
        dev(
            "wg0",
            "65534",
            "DEVTYPE=wireguard\nINTERFACE=wg0\nIFINDEX=6\n",
            false,
        );
        dev("tun0", "65534", "INTERFACE=tun0\nIFINDEX=7\n", true);
        dev("eth0", "1", "INTERFACE=eth0\nIFINDEX=2\n", false);
        dev(
            "br0",
            "1",
            "DEVTYPE=bridge\nINTERFACE=br0\nIFINDEX=3\n",
            false,
        );
        let l = |n: &str| linux_link(root, n);
        assert_eq!(
            l("wg0"),
            LinuxLink {
                arphrd: Some(65534),
                tun: false,
                devtype: Some("wireguard".into()),
            }
        );
        assert!(l("tun0").tun);
        assert_eq!(l("absent"), LinuxLink::default());
        assert_eq!(linux("tailscale0", &l("tailscale0")), Some(Kind::Tailscale));
        assert_eq!(linux("wg0", &l("wg0")), Some(Kind::WireGuard));
        assert_eq!(linux("tun0", &l("tun0")), Some(Kind::Other));
        assert_eq!(linux("eth0", &l("eth0")), None);
        assert_eq!(linux("br0", &l("br0")), None);
    }

    /// This machine's loopback is no VPN.
    #[cfg(unix)]
    #[test]
    fn loopback_is_no_vpn() {
        assert_eq!(kind("lo0", false), None);
        assert_eq!(kind("lo", false), None);
    }
}
