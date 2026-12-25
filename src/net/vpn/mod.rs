//! VPNs: which of this machine's interfaces and addresses are a VPN's and which VPN's, the
//! addresses a machine tells members it may be reached at over its VPNs, and what each VPN's
//! own command says of the machines on it (Tailscale, NetBird, ZeroTier).
//!
//! An interface is a VPN's when the system says it is a tunnel or a point-to-point link, or
//! its name is one a VPN gives its interfaces ([`classify`]); an address is a VPN's when it is
//! on such an interface or in a range a VPN always uses ([`range`]).

pub mod classify;
pub mod netbird;
pub mod tailscale;
pub mod zerotier;

use super::netif::{IfAddr, is_link_local, same_subnet};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A VPN, as far as this machine can tell which.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Tailscale,
    NetBird,
    ZeroTier,
    /// Cloudflare WARP (Cloudflare One's client).
    Warp,
    WireGuard,
    OpenVpn,
    Nebula,
    Netmaker,
    /// A tunnel of no VPN known by name.
    Other,
}

impl Kind {
    /// `Tailscale`, `NetBird`, `ZeroTier`, `Cloudflare WARP`, `WireGuard`, `OpenVPN`,
    /// `Nebula`, `Netmaker`, or `vpn` for one not known by name.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Tailscale => "Tailscale",
            Kind::NetBird => "NetBird",
            Kind::ZeroTier => "ZeroTier",
            Kind::Warp => "Cloudflare WARP",
            Kind::WireGuard => "WireGuard",
            Kind::OpenVpn => "OpenVPN",
            Kind::Nebula => "Nebula",
            Kind::Netmaker => "Netmaker",
            Kind::Other => "vpn",
        }
    }
}

/// Whether `a` is in 100.64.0.0/10, the shared address space Tailscale, NetBird and
/// Cloudflare WARP (100.96.0.0/12) give their machines addresses from.
fn shared_space(a: Ipv4Addr) -> bool {
    let o = a.octets();
    o[0] == 100 && (o[1] & 0xc0) == 64
}

/// Whether `a` is in Tailscale's fd7a:115c:a1e0::/48.
fn tailscale_v6(a: Ipv6Addr) -> bool {
    let s = a.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

/// Whether `a` is a ZeroTier managed IPv6 address: RFC 4193 mode (`fd`, the network id, `99
/// 93`, the node address) or 6PLANE (`fc`, the folded network id, the node address, zeros,
/// `01`).
pub fn zerotier_v6(a: Ipv6Addr) -> bool {
    let b = a.octets();
    let rfc4193 = b[0] == 0xfd && b[9] == 0x99 && b[10] == 0x93;
    let plane = b[0] == 0xfc && b[10..15].iter().all(|&x| x == 0) && b[15] == 1;
    rfc4193 || plane
}

/// The VPN `ip` is on by its range alone: Tailscale for fd7a:115c:a1e0::/48, ZeroTier for its
/// managed IPv6 forms ([`zerotier_v6`]), and a VPN not known by name for 100.64.0.0/10, which
/// Tailscale, NetBird and Cloudflare WARP share. `None`: no VPN's range.
pub fn range(ip: IpAddr) -> Option<Kind> {
    match ip.to_canonical() {
        IpAddr::V4(a) => shared_space(a).then_some(Kind::Other),
        IpAddr::V6(a) if tailscale_v6(a) => Some(Kind::Tailscale),
        IpAddr::V6(a) => zerotier_v6(a).then_some(Kind::ZeroTier),
    }
}

/// Whether `ip` is in a range a VPN always uses ([`range`]).
pub fn in_range(ip: IpAddr) -> bool {
    range(ip).is_some()
}

impl IfAddr {
    /// The VPN this address is on: its interface's, or its range's when that names the VPN
    /// and the interface does not ([`range`]).
    pub fn vpn_kind(&self) -> Option<Kind> {
        match (self.vpn, range(self.addr)) {
            (Some(Kind::Other), Some(r)) => Some(r),
            (Some(k), _) => Some(k),
            (None, r) => r,
        }
    }

    /// Whether this address is on a VPN.
    pub fn on_vpn(&self) -> bool {
        self.vpn_kind().is_some()
    }
}

/// Whether a machine may be dialed at `ip`, an address it told as one of its VPN addresses or
/// one its VPN name resolved to: an address of one machine that is not link-local (test
/// builds: loopback too, where their machines run).
pub fn dialable(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return cfg!(feature = "test-hooks");
    }
    let broadcast = matches!(ip, IpAddr::V4(a) if a.is_broadcast());
    !(ip.is_unspecified() || ip.is_multicast() || broadcast || is_link_local(ip))
}

/// Where a machine may be reached over its VPNs, as it says of itself.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Endpoints {
    /// Its VPN addresses.
    pub addrs: Vec<IpAddr>,
    /// Its name on a VPN (Tailscale's MagicDNS name `desk.example.ts.net`, else NetBird's),
    /// if it has one.
    pub name: Option<String>,
}

impl Endpoints {
    pub fn is_empty(&self) -> bool {
        self.addrs.is_empty() && self.name.is_none()
    }
}

/// The VPN addresses among this machine's interface addresses that other machines may reach.
pub fn own_addrs(ifs: &[IfAddr]) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::new();
    for a in ifs {
        if a.reachable() && a.on_vpn() && !out.contains(&a.addr) {
            out.push(a.addr);
        }
    }
    out
}

/// A machine on a VPN, as the VPN's command lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// Its name on the VPN, without the final dot (`None`: it has none).
    pub name: Option<String>,
    /// Its host name (ZeroTier: its node address).
    pub host: String,
    pub addrs: Vec<IpAddr>,
    pub online: bool,
    /// How this machine reaches it now (Tailscale's say).
    pub via: Option<tailscale::Via>,
}

/// What a VPN's command says: this machine on the VPN and the other machines on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Look {
    pub kind: Kind,
    pub me: Node,
    pub peers: Vec<Node>,
    /// The interface the VPN uses here, if its command says.
    pub iface: Option<String>,
}

/// What a VPN's command said of a machine at one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    pub kind: Kind,
    /// How this machine reaches it (Tailscale's say).
    pub via: Option<tailscale::Via>,
}

/// What this machine knows of its VPNs, shared with the links to members.
#[derive(Debug, Default)]
pub struct Known {
    /// This machine's endpoints, as told to members.
    pub own: Mutex<Endpoints>,
    /// What the VPNs' commands said of the other machines on them, by address.
    pub seen: Mutex<HashMap<IpAddr, Seen>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Known {
    /// This machine's endpoints.
    pub fn own(&self) -> Endpoints {
        lock(&self.own).clone()
    }

    pub fn set_own(&self, e: Endpoints) {
        *lock(&self.own) = e;
    }

    /// What a VPN's command said of the machine at `ip`.
    pub fn seen(&self, ip: IpAddr) -> Option<Seen> {
        lock(&self.seen).get(&ip.to_canonical()).copied()
    }

    /// The machines `looks` list, in place of those listed before (the first look to list
    /// an address names it).
    pub fn set_seen(&self, looks: &[Look]) {
        let mut m = HashMap::new();
        for l in looks {
            for n in &l.peers {
                for a in &n.addrs {
                    m.entry(a.to_canonical()).or_insert(Seen {
                        kind: l.kind,
                        via: n.via,
                    });
                }
            }
        }
        *lock(&self.seen) = m;
    }
}

/// The VPN this machine reaches `ip` over, given its interface addresses `ifs` and what the
/// VPNs' commands said (`known`): the one whose command lists `ip`; else the VPN of the
/// interface whose subnet holds it; else of the interface the system routes it through;
/// else of its range. An interface whose own name and the address toward `ip` name no VPN is
/// of the one another of its addresses names. `None`: no VPN's.
pub fn toward(ip: IpAddr, ifs: &[IfAddr], known: &Known) -> Option<Kind> {
    let ip = ip.to_canonical();
    if let Some(s) = known.seen(ip) {
        return Some(s.kind);
    }
    let on_subnet = ifs
        .iter()
        .filter(|a| !a.loopback && a.addr.is_ipv4() == ip.is_ipv4())
        .find(|a| same_subnet(a.addr, ip, a.prefix));
    let kind_of = |a: &IfAddr| match a.vpn_kind() {
        Some(Kind::Other) => (ifs.iter().filter(|b| b.name == a.name))
            .filter_map(IfAddr::vpn_kind)
            .find(|k| *k != Kind::Other)
            .or(Some(Kind::Other)),
        k => k,
    };
    if let Some(a) = on_subnet {
        return kind_of(a).or_else(|| range(ip));
    }
    let routed = super::netif::local_toward(ip)
        .and_then(|l| ifs.iter().find(|a| a.addr == l))
        .and_then(kind_of);
    routed.or_else(|| range(ip))
}

/// How long a VPN's command may take.
pub const COMMAND_TIME: Duration = Duration::from_secs(10);

/// The command `name`: on `path` (a `PATH` value), else at the first of `known` that is
/// there.
pub fn find_cli(name: &str, known: &[&str], path: Option<&OsStr>) -> Option<PathBuf> {
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|d| d.join(crate::sys::fs::exe_name(name)));
    on_path
        .chain(known.iter().map(PathBuf::from))
        .find(|p| crate::sys::fs::is_executable(p))
}

/// `program`'s stdout, read while it runs (`None` if it can't run, fails or takes longer than
/// `limit`). It may be a script that starts the real one: on Unix what it started ends with it,
/// and its output is waited for no longer than `limit` either.
pub fn run(program: &Path, args: &[&str], limit: Duration) -> Option<String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env(tailscale::BE_CLI, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let pid = child.id() as crate::sys::Pid;
    let deadline = Instant::now() + limit;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("mmrc-vpn-out".into())
        .spawn(move || {
            let mut out = Vec::new();
            let _ = stdout.read_to_end(&mut out);
            let _ = tx.send(out);
        });
    let left = || deadline.saturating_duration_since(Instant::now());
    // Its output ends when it does, and all it started.
    let out = reader.ok().and_then(|_| rx.recv_timeout(left()).ok());
    let status = loop {
        // Not reaped yet, so its id still names it, and its group.
        if out.is_none() || left().is_zero() {
            crate::sys::signal(pid, crate::sys::SIGKILL, true);
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Ok(Some(st)) => break st,
            Err(_) => return None,
        }
    };
    let out = out.filter(|_| status.success())?;
    Some(String::from_utf8_lossy(&out).into_owned())
}

/// `text` as an address, any `/prefix` after it left off.
pub(crate) fn addr_of(text: &str) -> Option<IpAddr> {
    let t = text.trim();
    t.split_once('/').map_or(t, |(a, _)| a).parse().ok()
}

/// A script at `path` (the tests' stand-ins for the VPNs' commands): written under another
/// name and renamed, as a file still open for writing can't be run.
#[cfg(all(test, unix))]
pub(crate) fn fake_command(path: &Path, script: &str) {
    use crate::sys::fs::PermissionsExt;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, script).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn addr(name: &str, a: &str, prefix: u8, vpn: Option<Kind>) -> IfAddr {
        IfAddr {
            name: name.into(),
            addr: ip(a),
            prefix,
            loopback: name.starts_with("lo"),
            direct: false,
            index: 0,
            vpn,
        }
    }

    /// With no command to say so, a machine's IPv4 address on Tailscale is on Tailscale as its
    /// IPv6 one is: the interface toward both has an address in Tailscale's own range.
    #[test]
    fn an_interface_is_of_the_vpn_any_of_its_addresses_names() {
        let ifs = [
            addr("utun2", "100.80.1.2", 10, Some(Kind::Other)),
            addr("utun2", "fd7a:115c:a1e0::5", 48, Some(Kind::Other)),
            addr("utun7", "10.8.0.2", 24, Some(Kind::Other)),
        ];
        let known = Known::default();
        let on = |a: &str| toward(ip(a), &ifs, &known);
        assert_eq!(on("100.80.1.9"), Some(Kind::Tailscale));
        assert_eq!(on("fd7a:115c:a1e0::9"), Some(Kind::Tailscale));
        assert_eq!(on("10.8.0.9"), Some(Kind::Other));
    }

    #[test]
    fn ranges_name_the_vpn_where_one_alone_uses_them() {
        for a in [
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.254",
            "100.96.0.5",
            "::ffff:100.101.1.2",
        ] {
            assert_eq!(range(ip(a)), Some(Kind::Other), "{a}");
        }
        for a in [
            "fd7a:115c:a1e0::1",
            "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
        ] {
            assert_eq!(range(ip(a)), Some(Kind::Tailscale), "{a}");
        }
        // ZeroTier network 8056c2e21c000001, node 89e92ceee5: RFC 4193 and 6PLANE.
        for a in [
            "fd80:56c2:e21c:0000:0199:9389:e92c:eee5",
            "fc9c:56c2:e389:e92c:eee5::1",
        ] {
            assert_eq!(range(ip(a)), Some(Kind::ZeroTier), "{a}");
        }
        for a in [
            "100.63.255.255",
            "100.128.0.1",
            "192.168.1.5",
            "10.147.17.5",
            "127.0.0.1",
            "fd7a:115c:a1e1::1",
            "fd00::1",
            "fc00::1:2",
            "2001:db8::1",
        ] {
            assert_eq!(range(ip(a)), None, "{a}");
        }
    }

    #[test]
    fn an_address_is_on_its_interfaces_vpn_named_by_its_range_if_need_be() {
        let a = addr("utun4", "fd7a:115c:a1e0::5", 128, Some(Kind::Other));
        assert_eq!(a.vpn_kind(), Some(Kind::Tailscale));
        let a = addr("utun4", "100.80.1.2", 32, Some(Kind::Other));
        assert_eq!(a.vpn_kind(), Some(Kind::Other));
        let a = addr("wt0", "100.80.1.2", 16, Some(Kind::NetBird));
        assert_eq!(a.vpn_kind(), Some(Kind::NetBird));
        let a = addr("en0", "100.80.1.2", 24, None);
        assert_eq!(a.vpn_kind(), Some(Kind::Other));
        assert!(!addr("en0", "192.168.1.2", 24, None).on_vpn());
    }

    #[test]
    fn own_addresses_are_the_reachable_ones_on_a_vpn() {
        let ifs = vec![
            addr("en0", "192.168.1.9", 24, None),
            addr("utun4", "100.80.1.2", 32, Some(Kind::Other)),
            addr("utun4", "fd7a:115c:a1e0::5", 128, Some(Kind::Other)),
            addr("utun4", "fe80::1", 64, Some(Kind::Other)),
            addr("tailscale0", "100.80.1.2", 32, Some(Kind::Tailscale)),
            addr("zt3jnf7l2k", "10.147.17.5", 24, Some(Kind::ZeroTier)),
            addr("en1", "100.70.0.3", 24, None),
            addr("lo0", "127.0.0.1", 8, None),
        ];
        assert_eq!(
            own_addrs(&ifs),
            vec![
                ip("100.80.1.2"),
                ip("fd7a:115c:a1e0::5"),
                ip("10.147.17.5"),
                ip("100.70.0.3")
            ]
        );
    }

    #[test]
    fn dialable_addresses_are_one_machines() {
        for a in [
            "100.64.0.1",
            "10.147.17.5",
            "192.168.1.9",
            "fd80::1",
            "2001:db8::1",
        ] {
            assert!(dialable(ip(a)), "{a}");
        }
        for a in [
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "169.254.1.1",
            "fe80::1",
            "ff02::1",
            "::",
        ] {
            assert!(!dialable(ip(a)), "{a}");
        }
        assert_eq!(dialable(ip("127.0.0.1")), cfg!(feature = "test-hooks"));
    }

    /// The VPN toward an address: the command that lists it, else the interface whose subnet
    /// holds it, else its range.
    #[test]
    fn the_vpn_toward_an_address() {
        let ifs = vec![
            addr("en0", "192.168.1.9", 24, None),
            addr("utun4", "100.80.1.2", 32, Some(Kind::Other)),
            addr("zt3jnf7l2k", "10.147.17.5", 24, Some(Kind::ZeroTier)),
            addr("wg0", "10.8.0.2", 24, Some(Kind::WireGuard)),
        ];
        let known = Known::default();
        assert_eq!(
            toward(ip("10.147.17.9"), &ifs, &known),
            Some(Kind::ZeroTier)
        );
        assert_eq!(toward(ip("10.8.0.1"), &ifs, &known), Some(Kind::WireGuard));
        assert_eq!(toward(ip("192.168.1.20"), &ifs, &known), None);
        assert_eq!(
            toward(ip("fd7a:115c:a1e0::9"), &ifs, &known),
            Some(Kind::Tailscale)
        );
        let me = Node {
            name: None,
            host: "me".into(),
            addrs: vec![],
            online: true,
            via: None,
        };
        let peer = Node {
            host: "desk".into(),
            addrs: vec![ip("100.80.1.3")],
            via: Some(tailscale::Via::Derp),
            ..me.clone()
        };
        known.set_seen(&[Look {
            kind: Kind::Tailscale,
            me,
            peers: vec![peer],
            iface: None,
        }]);
        assert_eq!(
            toward(ip("100.80.1.3"), &ifs, &known),
            Some(Kind::Tailscale)
        );
        assert_eq!(
            known.seen(ip("100.80.1.3")).unwrap().via,
            Some(tailscale::Via::Derp)
        );
    }

    #[test]
    fn addresses_are_read_with_or_without_a_prefix() {
        assert_eq!(addr_of("100.75.143.239/16"), Some(ip("100.75.143.239")));
        assert_eq!(addr_of(" 100.75.143.239 "), Some(ip("100.75.143.239")));
        assert_eq!(addr_of("fd80::1/88"), Some(ip("fd80::1")));
        assert_eq!(addr_of(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_found_on_path_first() {
        let td = tempfile::tempdir().unwrap();
        let bin = td.path().join("netbird");
        fake_command(&bin, "#!/bin/sh\necho '{}'\n");
        let path = std::env::join_paths([td.path()]).unwrap();
        assert_eq!(find_cli("netbird", &[], Some(&path)), Some(bin.clone()));
        use crate::sys::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find_cli("netbird", &[], Some(&path)), None);
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let known = bin.to_str().unwrap();
        assert_eq!(find_cli("netbird", &[known], None), Some(bin.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn a_command_is_run_and_all_it_prints_read() {
        let td = tempfile::tempdir().unwrap();
        let out = td.path().join("out");
        // Far more than a pipe holds: the output is read while the command runs.
        std::fs::write(&out, "x".repeat(256 * 1024)).unwrap();
        let bin = td.path().join("cmd");
        fake_command(
            &bin,
            &format!(
                "#!/bin/sh\n[ \"$1\" = go ] || exit 2\ncat '{}'\n",
                out.display()
            ),
        );
        let got = run(&bin, &["go"], COMMAND_TIME).unwrap();
        assert_eq!(got.len(), 256 * 1024);
        assert_eq!(run(&bin, &["no"], COMMAND_TIME), None);
        assert_eq!(run(&td.path().join("absent"), &[], COMMAND_TIME), None);
        let slow = td.path().join("slow");
        fake_command(&slow, "#!/bin/sh\nsleep 30\n");
        let began = Instant::now();
        assert_eq!(run(&slow, &[], Duration::from_millis(100)), None);
        // What the script started held its output open.
        assert!(began.elapsed() < Duration::from_secs(15), "{began:?}");
        let left = td.path().join("left");
        fake_command(&left, "#!/bin/sh\nsleep 30 &\n");
        assert_eq!(run(&left, &[], Duration::from_millis(100)), None);
        assert!(began.elapsed() < Duration::from_secs(15), "{began:?}");
    }
}
