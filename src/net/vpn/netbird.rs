//! NetBird: what `netbird status --json` says of this machine and the other peers it may
//! reach. Run as any user: the command asks the NetBird service.

use super::{Kind, Look, Node, addr_of};
use serde::Deserialize;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Where the `netbird` command is installed when it is not on `PATH`: the Linux packages,
/// the macOS installer and Homebrew, and the Windows installer.
#[cfg(unix)]
const KNOWN_PATHS: &[&str] = &[
    "/usr/bin/netbird",
    "/usr/local/bin/netbird",
    "/opt/homebrew/bin/netbird",
];
#[cfg(windows)]
const KNOWN_PATHS: &[&str] = &[r"C:\Program Files\Netbird\netbird.exe"];

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "daemonStatus", default)]
    daemon: Option<String>,
    #[serde(rename = "netbirdIp", default)]
    ip: String,
    #[serde(rename = "netbirdIpv6", default)]
    ipv6: Option<String>,
    #[serde(default)]
    fqdn: String,
    #[serde(rename = "lazyConnectionEnabled", default)]
    lazy: bool,
    #[serde(default)]
    peers: RawPeers,
}

#[derive(Deserialize, Default)]
struct RawPeers {
    /// `null` while there is no other peer.
    #[serde(default)]
    details: Option<Vec<RawPeer>>,
}

#[derive(Deserialize)]
struct RawPeer {
    #[serde(default)]
    fqdn: String,
    #[serde(rename = "netbirdIp", default)]
    ip: String,
    #[serde(rename = "netbirdIpv6", default)]
    ipv6: Option<String>,
    #[serde(default)]
    status: String,
}

/// A node named `fqdn` at `ip` and `ipv6`.
fn node(fqdn: &str, ip: &str, ipv6: Option<&str>, online: bool) -> Node {
    let name = fqdn.trim().trim_end_matches('.').to_ascii_lowercase();
    Node {
        host: name.split('.').next().unwrap_or_default().to_string(),
        name: (!name.is_empty()).then_some(name),
        addrs: [Some(ip), ipv6]
            .into_iter()
            .flatten()
            .filter_map(addr_of)
            .collect(),
        online,
        via: None,
    }
}

/// `netbird status --json`'s text as a [`Look`]; `None` unless it parses, NetBird is
/// connected and this machine has its address. A peer is online while connected, or idle
/// with lazy connections on (connected when first used).
pub fn parse(json: &str) -> Option<Look> {
    let raw: RawStatus = serde_json::from_str(json).ok()?;
    if raw.daemon.as_deref().is_some_and(|d| d != "Connected") {
        return None;
    }
    let me = node(&raw.fqdn, &raw.ip, raw.ipv6.as_deref(), true);
    if me.addrs.is_empty() {
        return None;
    }
    let peers = (raw.peers.details.iter().flatten())
        .map(|p| {
            let online = p.status == "Connected" || (raw.lazy && p.status == "Idle");
            node(&p.fqdn, &p.ip, p.ipv6.as_deref(), online)
        })
        .collect();
    Some(Look {
        kind: Kind::NetBird,
        me,
        peers,
        iface: None,
    })
}

/// The `netbird` command: on `path` (a `PATH` value), else where it is usually installed.
pub fn find_cli(path: Option<&OsStr>) -> Option<PathBuf> {
    super::find_cli("netbird", KNOWN_PATHS, path)
}

/// What `cli status --json` says (`None`: it can't run, fails, takes too long, or NetBird is
/// not connected).
pub fn look(cli: &Path) -> Option<Look> {
    parse(&super::run(
        cli,
        &["status", "--json"],
        super::COMMAND_TIME,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    const STATUS: &str = r#"{
        "peers": {
            "total": 3,
            "connected": 1,
            "details": [
                {
                    "fqdn": "laptop.netbird.cloud",
                    "netbirdIp": "100.75.12.3",
                    "publicKey": "k1",
                    "status": "Connected",
                    "connectionType": "P2P",
                    "relayAddress": ""
                },
                {
                    "fqdn": "build.netbird.cloud",
                    "netbirdIp": "100.75.12.4",
                    "netbirdIpv6": "fd00:4e42::4",
                    "status": "Idle",
                    "connectionType": "-"
                },
                {
                    "fqdn": "phone.netbird.cloud",
                    "netbirdIp": "100.75.12.5",
                    "status": "Connecting",
                    "connectionType": "Relayed"
                }
            ]
        },
        "cliVersion": "0.60.0",
        "daemonVersion": "0.60.0",
        "daemonStatus": "Connected",
        "management": {"url": "https://api.netbird.io:443", "connected": true},
        "netbirdIp": "100.75.143.239/16",
        "publicKey": "k0",
        "usesKernelInterface": true,
        "fqdn": "desk.netbird.cloud",
        "lazyConnectionEnabled": false
    }"#;

    #[test]
    fn status_json_gives_this_machine_and_its_peers() {
        let s = parse(STATUS).unwrap();
        assert_eq!(s.kind, Kind::NetBird);
        assert_eq!(s.me.name.as_deref(), Some("desk.netbird.cloud"));
        assert_eq!(s.me.host, "desk");
        assert_eq!(s.me.addrs, vec![ip("100.75.143.239")]);
        let peers: Vec<(&str, Vec<IpAddr>, bool)> = (s.peers.iter())
            .map(|p| (p.host.as_str(), p.addrs.clone(), p.online))
            .collect();
        assert_eq!(
            peers,
            vec![
                ("laptop", vec![ip("100.75.12.3")], true),
                ("build", vec![ip("100.75.12.4"), ip("fd00:4e42::4")], false),
                ("phone", vec![ip("100.75.12.5")], false),
            ]
        );
        // With lazy connections, an idle peer is reached when first used.
        let lazy = STATUS.replace(
            "\"lazyConnectionEnabled\": false",
            "\"lazyConnectionEnabled\": true",
        );
        assert!(parse(&lazy).unwrap().peers[1].online);
        assert!(!parse(&lazy).unwrap().peers[2].online);
    }

    #[test]
    fn status_json_of_netbird_not_connected_says_nothing() {
        for state in ["NeedsLogin", "Idle", "Connecting", "SessionExpired"] {
            let s = STATUS.replace(
                "\"daemonStatus\": \"Connected\"",
                &format!("\"daemonStatus\": \"{state}\""),
            );
            assert_eq!(parse(&s), None, "{state}");
        }
        let logged_out =
            r#"{"peers":{"total":0,"connected":0,"details":[]},"netbirdIp":"","fqdn":""}"#;
        assert_eq!(parse(logged_out), None);
        assert_eq!(parse("not json"), None);
        for none in ["[]", "null"] {
            let alone = format!(
                r#"{{"peers":{{"details":{none}}},"netbirdIp":"100.75.0.2/16","fqdn":""}}"#
            );
            let s = parse(&alone).unwrap();
            assert_eq!(s.me.name, None);
            assert!(s.peers.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn status_runs_the_command() {
        let td = tempfile::tempdir().unwrap();
        let json = td.path().join("status.json");
        std::fs::write(&json, STATUS).unwrap();
        let bin = td.path().join("netbird");
        super::super::fake_command(
            &bin,
            &format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"status --json\" ] || exit 2\ncat '{}'\n",
                json.display()
            ),
        );
        assert_eq!(look(&bin).unwrap().peers.len(), 3);
        let path = std::env::join_paths([td.path()]).unwrap();
        assert_eq!(find_cli(Some(&path)), Some(bin));
    }
}
