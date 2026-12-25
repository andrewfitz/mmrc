//! Tailscale: what `tailscale status --json` says of this machine and the others on its
//! tailnet, and how this machine reaches each (straight, through a peer relay, or through a
//! DERP server). Headscale's clients are Tailscale's, and so is their command.

use super::{Kind, Look, Node};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Where the `tailscale` command is installed when it is not on `PATH`: the macOS app's own
/// binary (which acts as the command when given arguments), Homebrew, the Linux packages, and
/// the Windows installer.
#[cfg(unix)]
const KNOWN_PATHS: &[&str] = &[
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/local/bin/tailscale",
    "/usr/bin/tailscale",
    "/usr/sbin/tailscale",
    "/snap/bin/tailscale",
];
#[cfg(windows)]
const KNOWN_PATHS: &[&str] = &[r"C:\Program Files\Tailscale\tailscale.exe"];

/// Set, the macOS app's own binary acts as the command. Without it, one started from no shell
/// (by a daemon launchd runs) takes itself for the app, says it can't show its window, and
/// exits with success.
pub(super) const BE_CLI: &str = "TAILSCALE_BE_CLI";

/// How this machine reaches another on the tailnet, as `tailscale status` says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Via {
    /// No connection is active.
    #[default]
    Idle,
    /// Straight to its address (`CurAddr` set).
    Direct,
    /// Through another machine of the tailnet that relays (`PeerRelay` set).
    PeerRelay,
    /// Through a DERP relay server (active, with neither).
    Derp,
}

impl Via {
    /// Whether the connection goes through a relay.
    pub fn relayed(self) -> bool {
        matches!(self, Via::PeerRelay | Via::Derp)
    }
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "BackendState", default)]
    backend: String,
    #[serde(rename = "Self")]
    me: Option<RawNode>,
    #[serde(rename = "Peer", default)]
    peers: Option<BTreeMap<String, RawNode>>,
}

#[derive(Deserialize)]
struct RawNode {
    #[serde(rename = "DNSName", default)]
    dns: String,
    #[serde(rename = "HostName", default)]
    host: String,
    #[serde(rename = "TailscaleIPs", default)]
    ips: Option<Vec<String>>,
    #[serde(rename = "Online", default)]
    online: bool,
    #[serde(rename = "Active", default)]
    active: bool,
    #[serde(rename = "CurAddr", default)]
    cur_addr: String,
    #[serde(rename = "PeerRelay", default)]
    peer_relay: String,
}

impl RawNode {
    fn node(self) -> Node {
        let name = self.dns.trim().trim_end_matches('.').to_ascii_lowercase();
        let via = if !self.active {
            Via::Idle
        } else if !self.cur_addr.trim().is_empty() {
            Via::Direct
        } else if !self.peer_relay.trim().is_empty() {
            Via::PeerRelay
        } else {
            Via::Derp
        };
        Node {
            name: (!name.is_empty()).then_some(name),
            host: self.host,
            addrs: (self.ips.unwrap_or_default().iter())
                .filter_map(|s| s.parse().ok())
                .collect(),
            online: self.online,
            via: Some(via),
        }
    }
}

/// `tailscale status --json`'s text as a [`Look`]; `None` unless it parses and Tailscale is
/// running.
pub fn parse(json: &str) -> Option<Look> {
    let raw: RawStatus = serde_json::from_str(json).ok()?;
    if raw.backend != "Running" {
        return None;
    }
    Some(Look {
        kind: Kind::Tailscale,
        me: raw.me?.node(),
        peers: (raw.peers.unwrap_or_default().into_values())
            .map(RawNode::node)
            .collect(),
        iface: None,
    })
}

/// The `tailscale` command: on `path` (a `PATH` value), else where it is usually installed.
pub fn find_cli(path: Option<&OsStr>) -> Option<PathBuf> {
    super::find_cli("tailscale", KNOWN_PATHS, path)
}

/// What `cli status --json` says (`None`: it can't run, fails, takes too long, or Tailscale is
/// not running).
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
        "Version": "1.80.0",
        "BackendState": "Running",
        "Self": {
            "HostName": "desk",
            "DNSName": "desk.example.ts.net.",
            "TailscaleIPs": ["100.80.1.2", "fd7a:115c:a1e0::5"],
            "Online": true
        },
        "Peer": {
            "nodekey:1": {
                "HostName": "laptop",
                "DNSName": "Laptop.example.ts.net.",
                "TailscaleIPs": ["100.80.1.3"],
                "Online": true
            },
            "nodekey:2": {
                "HostName": "phone",
                "DNSName": "",
                "TailscaleIPs": null,
                "Online": false
            }
        }
    }"#;

    /// The macOS app's binary is told to act as the command: this machine's daemon is started
    /// from no shell.
    #[test]
    #[cfg(unix)]
    fn the_app_is_told_to_act_as_the_command() {
        let td = tempfile::tempdir().unwrap();
        let cli = td.path().join("Tailscale");
        let script = r#"#!/bin/sh
if [ -z "$TAILSCALE_BE_CLI" ]; then
  echo "The Tailscale GUI failed to start: Cannot run Tailscale GUI."
  exit 0
fi
echo '{"BackendState":"Running","Self":{"HostName":"desk","TailscaleIPs":["100.80.1.2"]}}'
"#;
        crate::net::vpn::fake_command(&cli, script);
        assert_eq!(look(&cli).expect("it answered").me.host, "desk");
    }

    #[test]
    fn status_json_gives_this_machine_and_its_peers() {
        let s = parse(STATUS).unwrap();
        assert_eq!(s.kind, Kind::Tailscale);
        assert_eq!(s.me.name.as_deref(), Some("desk.example.ts.net"));
        assert_eq!(s.me.addrs, vec![ip("100.80.1.2"), ip("fd7a:115c:a1e0::5")]);
        assert_eq!(s.peers.len(), 2);
        assert_eq!(s.peers[0].name.as_deref(), Some("laptop.example.ts.net"));
        assert_eq!(s.peers[0].host, "laptop");
        assert!(s.peers[0].online);
        assert_eq!(s.peers[1].name, None);
        assert!(s.peers[1].addrs.is_empty());
        assert!(!s.peers[1].online);
        let stopped = STATUS.replace("\"Running\"", "\"Stopped\"");
        assert_eq!(parse(&stopped), None);
        assert_eq!(parse("not json"), None);
        let alone = r#"{"BackendState":"Running","Self":{"HostName":"a","TailscaleIPs":["100.64.0.9"]},"Peer":null}"#;
        let s = parse(alone).unwrap();
        assert!(s.peers.is_empty());
        assert_eq!(s.me.name, None);
    }

    /// An active peer with an address is direct; with none, relayed: through a peer relay
    /// when one is named, else DERP; an inactive one is idle.
    #[test]
    fn status_json_tells_direct_relayed_and_idle_peers() {
        let peer = |extra: &str| {
            format!(
                r#"{{"BackendState":"Running","Self":{{"HostName":"a"}},"Peer":{{"k":{{"HostName":"b","TailscaleIPs":["100.64.0.2"],"Online":true{extra}}}}}}}"#
            )
        };
        let via = |extra: &str| parse(&peer(extra)).unwrap().peers[0].via.unwrap();
        assert_eq!(
            via(r#","Active":true,"CurAddr":"192.168.1.5:41641","Relay":"fra""#),
            Via::Direct
        );
        assert_eq!(
            via(r#","Active":true,"CurAddr":"","Relay":"fra""#),
            Via::Derp
        );
        assert_eq!(
            via(r#","Active":true,"CurAddr":"","PeerRelay":"100.64.0.7:40000""#),
            Via::PeerRelay
        );
        assert_eq!(via(r#","Active":false,"CurAddr":"""#), Via::Idle);
        assert_eq!(via(""), Via::Idle);
        assert!(Via::Derp.relayed() && Via::PeerRelay.relayed() && !Via::Direct.relayed());
    }

    #[cfg(unix)]
    #[test]
    fn status_runs_the_command() {
        let td = tempfile::tempdir().unwrap();
        let json = td.path().join("status.json");
        std::fs::write(&json, STATUS).unwrap();
        let bin = td.path().join("tailscale");
        super::super::fake_command(
            &bin,
            &format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"status --json\" ] || exit 2\ncat '{}'\n",
                json.display()
            ),
        );
        assert_eq!(look(&bin).unwrap().me.host, "desk");
        let path = std::env::join_paths([td.path()]).unwrap();
        assert_eq!(find_cli(Some(&path)), Some(bin));
        let failing = td.path().join("failing");
        super::super::fake_command(&failing, "#!/bin/sh\nexit 1\n");
        assert_eq!(look(&failing), None);
    }
}
