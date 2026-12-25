//! ZeroTier: what `zerotier-cli -j listnetworks` says of this machine's networks (their
//! addresses and interfaces) and `zerotier-cli -j listpeers` of the machines it talks to. The
//! peers' list gives their node addresses, not their network addresses; on a network with
//! RFC 4193 or 6PLANE addressing on, those follow from the network id and the node address.
//!
//! The command needs the service's auth token, which only root may read unless a user was
//! given a copy (`~/.zeroTierOneAuthToken` on Linux, `~/Library/Application
//! Support/ZeroTier/One/authtoken.secret` on macOS): without it the command fails and nothing
//! is said.

use super::{Kind, Look, Node, addr_of};
use serde::Deserialize;
use std::ffi::OsStr;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};

/// Where `zerotier-cli` is installed when it is not on `PATH`: the macOS installer and the
/// Linux packages.
#[cfg(unix)]
const KNOWN_PATHS: &[&str] = &[
    "/usr/local/bin/zerotier-cli",
    "/usr/sbin/zerotier-cli",
    "/usr/bin/zerotier-cli",
];
#[cfg(windows)]
const KNOWN_PATHS: &[&str] = &[];

#[derive(Deserialize)]
struct RawNetwork {
    #[serde(default)]
    id: String,
    #[serde(default)]
    status: String,
    #[serde(rename = "assignedAddresses", default)]
    assigned: Vec<String>,
    #[serde(rename = "portDeviceName", default)]
    device: String,
}

#[derive(Deserialize)]
struct RawPeer {
    #[serde(default)]
    address: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    paths: Vec<RawPath>,
}

#[derive(Deserialize)]
struct RawPath {
    #[serde(default)]
    expired: bool,
}

/// The RFC 4193 address of node `node` on network `nwid`: `fd`, the network id, `99 93`, the
/// node address.
pub fn rfc4193(nwid: u64, node: u64) -> Ipv6Addr {
    let mut b = [0u8; 16];
    b[0] = 0xfd;
    b[1..9].copy_from_slice(&nwid.to_be_bytes());
    b[9] = 0x99;
    b[10] = 0x93;
    b[11..16].copy_from_slice(&node.to_be_bytes()[3..]);
    Ipv6Addr::from(b)
}

/// The 6PLANE address of node `node` on network `nwid`: `fc`, the network id's halves
/// xor'ed, the node address, zeros, `01`.
pub fn six_plane(nwid: u64, node: u64) -> Ipv6Addr {
    let folded = (nwid ^ (nwid >> 32)) as u32;
    let mut b = [0u8; 16];
    b[0] = 0xfc;
    b[1..5].copy_from_slice(&folded.to_be_bytes());
    b[5..10].copy_from_slice(&node.to_be_bytes()[3..]);
    b[15] = 1;
    Ipv6Addr::from(b)
}

/// A 64-bit network id or 40-bit node address from its hex digits.
fn hex_id(s: &str, digits: usize) -> Option<u64> {
    (s.len() == digits)
        .then(|| u64::from_str_radix(s, 16).ok())
        .flatten()
}

/// What `listnetworks -j` and `listpeers -j` say, as a [`Look`] per network that is up: this
/// machine's addresses on it and its interface, and the peers' addresses on it where the
/// network gives addresses by node (RFC 4193, 6PLANE). A peer is online while a path to it
/// has not expired. `None` unless both parse.
pub fn parse(networks: &str, peers: &str) -> Option<Vec<Look>> {
    let networks: Vec<RawNetwork> = serde_json::from_str(networks).ok()?;
    let peers: Vec<RawPeer> = serde_json::from_str(peers).ok()?;
    let leaves: Vec<(u64, &RawPeer)> = (peers.iter())
        .filter(|p| p.role == "LEAF")
        .filter_map(|p| Some((hex_id(&p.address, 10)?, p)))
        .collect();
    let mut out = Vec::new();
    for n in networks.iter().filter(|n| n.status == "OK") {
        let Some(nwid) = hex_id(&n.id, 16) else {
            continue;
        };
        let addrs: Vec<IpAddr> = n.assigned.iter().filter_map(|a| addr_of(a)).collect();
        let v6 = |a: &IpAddr| match a {
            IpAddr::V6(a) => Some(a.octets()),
            IpAddr::V4(_) => None,
        };
        let by_rfc4193 = (addrs.iter().filter_map(v6))
            .any(|b| b[0] == 0xfd && b[1..9] == nwid.to_be_bytes() && b[9..11] == [0x99, 0x93]);
        let folded = ((nwid ^ (nwid >> 32)) as u32).to_be_bytes();
        let by_plane = (addrs.iter().filter_map(v6)).any(|b| b[0] == 0xfc && b[1..5] == folded);
        let nodes = leaves
            .iter()
            .map(|(id, p)| Node {
                name: None,
                host: p.address.clone(),
                addrs: [
                    by_rfc4193.then(|| IpAddr::V6(rfc4193(nwid, *id))),
                    by_plane.then(|| IpAddr::V6(six_plane(nwid, *id))),
                ]
                .into_iter()
                .flatten()
                .collect(),
                online: p.paths.iter().any(|x| !x.expired),
                via: None,
            })
            .filter(|n| !n.addrs.is_empty())
            .collect();
        out.push(Look {
            kind: Kind::ZeroTier,
            me: Node {
                name: None,
                host: n.id.clone(),
                addrs,
                online: true,
                via: None,
            },
            peers: nodes,
            iface: (!n.device.is_empty() && n.device != "-").then(|| n.device.clone()),
        });
    }
    Some(out)
}

/// `zerotier-cli`: on `path` (a `PATH` value), else where it is usually installed.
pub fn find_cli(path: Option<&OsStr>) -> Option<PathBuf> {
    super::find_cli("zerotier-cli", KNOWN_PATHS, path)
}

/// What `cli` says of the networks and peers (`None`: it can't run, fails, which it does
/// when this user may not read the auth token, or takes too long).
pub fn look(cli: &Path) -> Option<Vec<Look>> {
    let networks = super::run(cli, &["-j", "listnetworks"], super::COMMAND_TIME)?;
    let peers = super::run(cli, &["-j", "listpeers"], super::COMMAND_TIME)?;
    parse(&networks, &peers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn node_addresses_follow_the_network_id_and_node() {
        let (nwid, node) = (0x8056_c2e2_1c00_0001, 0x89_e92c_eee5);
        assert_eq!(
            IpAddr::V6(rfc4193(nwid, node)),
            ip("fd80:56c2:e21c:0000:0199:9389:e92c:eee5")
        );
        assert_eq!(
            IpAddr::V6(six_plane(nwid, node)),
            ip("fc9c:56c2:e389:e92c:eee5::1")
        );
        assert!(super::super::zerotier_v6(rfc4193(nwid, node)));
        assert!(super::super::zerotier_v6(six_plane(nwid, node)));
    }

    const NETWORKS: &str = r#"[
        {
            "allowDNS": false,
            "assignedAddresses": [
                "10.147.17.5/24",
                "fd80:56c2:e21c:0000:0199:93aa:bbcc:ddee/88"
            ],
            "id": "8056c2e21c000001",
            "mac": "a2:7b:8c:00:11:22",
            "mtu": 2800,
            "name": "office",
            "nwid": "8056c2e21c000001",
            "portDeviceName": "zt3jnf7l2k",
            "status": "OK",
            "type": "PRIVATE"
        },
        {
            "assignedAddresses": ["172.23.0.9/16"],
            "id": "a09acf02337b057b",
            "name": "games",
            "portDeviceName": "feth2183",
            "status": "OK"
        },
        {
            "assignedAddresses": [],
            "id": "1c33c1ced0000002",
            "name": "pending",
            "portDeviceName": "-",
            "status": "REQUESTING_CONFIGURATION"
        }
    ]"#;

    const PEERS: &str = r#"[
        {
            "address": "89e92ceee5",
            "isBonded": false,
            "latency": 4,
            "paths": [
                {"active": true, "address": "192.168.1.20/9993", "expired": false, "preferred": true}
            ],
            "role": "LEAF",
            "version": "1.14.2"
        },
        {
            "address": "1122334455",
            "latency": -1,
            "paths": [],
            "role": "LEAF"
        },
        {
            "address": "62f865ae71",
            "paths": [{"active": true, "address": "50.7.252.138/9993", "expired": false}],
            "role": "PLANET"
        }
    ]"#;

    #[test]
    fn networks_and_peers_give_a_look_per_network_up() {
        let looks = parse(NETWORKS, PEERS).unwrap();
        assert_eq!(looks.len(), 2);
        let office = &looks[0];
        assert_eq!(office.kind, Kind::ZeroTier);
        assert_eq!(office.iface.as_deref(), Some("zt3jnf7l2k"));
        assert_eq!(
            office.me.addrs,
            vec![
                ip("10.147.17.5"),
                ip("fd80:56c2:e21c:0000:0199:93aa:bbcc:ddee")
            ]
        );
        // Its leaves, at their RFC 4193 addresses; the root server is no machine to ask.
        let peers: Vec<(&str, Vec<IpAddr>, bool)> = (office.peers.iter())
            .map(|p| (p.host.as_str(), p.addrs.clone(), p.online))
            .collect();
        assert_eq!(
            peers,
            vec![
                (
                    "89e92ceee5",
                    vec![ip("fd80:56c2:e21c:0000:0199:9389:e92c:eee5")],
                    true
                ),
                (
                    "1122334455",
                    vec![ip("fd80:56c2:e21c:0000:0199:9311:2233:4455")],
                    false
                ),
            ]
        );
        // IPv4 only: the peers' addresses there can't be known.
        let games = &looks[1];
        assert_eq!(games.iface.as_deref(), Some("feth2183"));
        assert_eq!(games.me.addrs, vec![ip("172.23.0.9")]);
        assert!(games.peers.is_empty());
    }

    #[test]
    fn a_6plane_network_gives_its_peers_6plane_addresses() {
        let nets = r#"[{"id":"8056c2e21c000001","status":"OK","portDeviceName":"zt0",
            "assignedAddresses":["fc9c:56c2:e3aa:bbcc:ddee::1/40"]}]"#;
        let looks = parse(nets, PEERS).unwrap();
        assert_eq!(
            looks[0].peers[0].addrs,
            vec![ip("fc9c:56c2:e389:e92c:eee5::1")]
        );
    }

    #[test]
    fn output_that_is_not_the_lists_says_nothing() {
        assert_eq!(parse("not json", PEERS), None);
        assert_eq!(parse(NETWORKS, "{}"), None);
        assert_eq!(parse("[]", "[]"), Some(vec![]));
    }

    /// The command fails, as it does for a user who may not read the auth token: nothing.
    #[cfg(unix)]
    #[test]
    fn the_command_runs_and_its_failure_says_nothing() {
        let td = tempfile::tempdir().unwrap();
        let (nets, peers) = (
            td.path().join("networks.json"),
            td.path().join("peers.json"),
        );
        std::fs::write(&nets, NETWORKS).unwrap();
        std::fs::write(&peers, PEERS).unwrap();
        let bin = td.path().join("zerotier-cli");
        super::super::fake_command(
            &bin,
            &format!(
                "#!/bin/sh\n[ \"$1\" = -j ] || exit 2\ncase \"$2\" in\n\
                 listnetworks) cat '{}' ;;\nlistpeers) cat '{}' ;;\n*) exit 2 ;;\nesac\n",
                nets.display(),
                peers.display()
            ),
        );
        assert_eq!(look(&bin).unwrap().len(), 2);
        let denied = td.path().join("denied");
        super::super::fake_command(
            &denied,
            "#!/bin/sh\necho 'authtoken.secret not found or readable' >&2\nexit 2\n",
        );
        assert_eq!(look(&denied), None);
    }
}
