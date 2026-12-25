//! Placement: how many compiles this machine runs itself (`local_compiles`) and which peers may
//! receive its compiles (`send_to`). Each is a config key (this machine's default) and an
//! environment variable a build sets for itself ([`LOCAL_ENV`], [`SEND_TO_ENV`]).
//!
//! Neither changes a key: `MMRC_*` variables are never keyed and never shipped.
//!
//! A rule set with `mmrc send` or the menu bar item ([`rule`]) comes between the two: a
//! build's variable wins over a directory's rule, which wins over this machine's rule, which
//! wins over the config. [`live`] holds the rules in force in the daemon, the units waiting
//! for a chosen machine, and what the user is told.

pub mod control;
pub mod live;
pub mod rule;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// A build's `local_compiles`.
pub const LOCAL_ENV: &str = "MMRC_LOCAL_COMPILES";
/// A build's `send_to`, comma-separated.
pub const SEND_TO_ENV: &str = "MMRC_SEND_TO";

/// How many compiles this machine runs itself at once for units a chosen peer could take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalCompiles {
    /// No limit: a free local slot is taken first, peers get the overflow.
    #[default]
    All,
    /// At most this many local compiles; past it a unit goes to a chosen peer or waits for
    /// one. `AtMost(0)`: every such unit goes to a peer.
    AtMost(u32),
}

impl LocalCompiles {
    /// `all` (any case) or a count; `None` for anything else.
    pub fn parse(s: &str) -> Option<LocalCompiles> {
        let s = s.trim();
        if s.eq_ignore_ascii_case("all") {
            return Some(LocalCompiles::All);
        }
        s.parse().ok().map(LocalCompiles::AtMost)
    }

    /// The limit, if there is one.
    pub fn cap(self) -> Option<u32> {
        match self {
            LocalCompiles::All => None,
            LocalCompiles::AtMost(n) => Some(n),
        }
    }
}

impl fmt::Display for LocalCompiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LocalCompiles::All => f.write_str("all"),
            LocalCompiles::AtMost(n) => write!(f, "{n}"),
        }
    }
}

impl Serialize for LocalCompiles {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            LocalCompiles::All => s.serialize_str("all"),
            LocalCompiles::AtMost(n) => s.serialize_u32(*n),
        }
    }
}

impl<'de> Deserialize<'de> for LocalCompiles {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Count(u32),
            Text(String),
        }
        let bad = || serde::de::Error::custom("local_compiles is \"all\" or a count (0 or more)");
        match Raw::deserialize(d).map_err(|_| bad())? {
            Raw::Count(n) => Ok(LocalCompiles::AtMost(n)),
            Raw::Text(t) => LocalCompiles::parse(&t).ok_or_else(bad),
        }
    }
}

/// Where one request's compiles may run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    pub local: LocalCompiles,
    /// The peers (names or labels) that may receive its compiles; `None`: every peer;
    /// empty: none.
    pub send_to: Option<Vec<String>>,
    /// The member ids of a rule's machines: they are chosen by these, `send_to` only names them.
    pub members: Option<Vec<String>>,
    /// A rule keeps this machine free: a unit a chosen peer could take waits for one rather
    /// than compile here.
    pub wait: bool,
    /// The id of the rule they come from, if any.
    pub rule: Option<u64>,
}

impl Rules {
    /// The rules for a request with environment `env`, from this machine's defaults `local`
    /// and `send_to`: a variable the build set replaces the default. Also the value of
    /// [`LOCAL_ENV`] if it was set but is no count and not `all` (the default applies then).
    pub fn for_request(
        local: LocalCompiles,
        send_to: Option<&[String]>,
        env: &[(String, String)],
    ) -> (Rules, Option<String>) {
        let mut bad = None;
        let local = match crate::envutil::lookup(env, LOCAL_ENV) {
            Some(v) if !v.trim().is_empty() => LocalCompiles::parse(v).unwrap_or_else(|| {
                bad = Some(v.to_string());
                local
            }),
            _ => local,
        };
        let send_to = match crate::envutil::lookup(env, SEND_TO_ENV).map(parse_list) {
            Some(list) if !list.is_empty() => Some(list),
            _ => send_to.filter(|l| !l.is_empty()).map(<[String]>::to_vec),
        };
        (
            Rules {
                local,
                send_to,
                members: None,
                wait: false,
                rule: None,
            },
            bad,
        )
    }

    /// [`Rules::for_request`], with `rule` (a directory's or this machine's) in the place of
    /// the config's defaults when there is one. A variable the build set still wins, and then
    /// no unit waits.
    pub fn resolve(
        local: LocalCompiles,
        send_to: Option<&[String]>,
        rule: Option<Rules>,
        env: &[(String, String)],
    ) -> (Rules, Option<String>) {
        let Some(rule) = rule else {
            return Rules::for_request(local, send_to, env);
        };
        let set = |k: &str| crate::envutil::lookup(env, k).is_some_and(|v| !v.trim().is_empty());
        if !set(LOCAL_ENV) && !set(SEND_TO_ENV) {
            return (rule, None);
        }
        let mut r = Rules::for_request(rule.local, rule.send_to.as_deref(), env);
        if r.1.is_some() && !set(SEND_TO_ENV) {
            return (rule, r.1);
        }
        if !set(SEND_TO_ENV) {
            r.0.send_to = rule.send_to;
            r.0.members = rule.members;
        }
        r.0.rule = rule.rule;
        r
    }

    /// Whether these are the defaults (today's behavior).
    pub fn is_default(&self) -> bool {
        self.local == LocalCompiles::All && self.send_to.is_none() && !self.wait
    }

    /// Whether a peer known by `names` (its configured host, the name it reports, its labels)
    /// may receive work.
    pub fn chooses(&self, names: &[String]) -> bool {
        match &self.send_to {
            None => true,
            Some(list) => list.iter().any(|e| names.iter().any(|n| same_name(e, n))),
        }
    }

    /// Whether the peer of member id `id`, known by `names`, may receive work: under a rule,
    /// one it picked, whatever another is named or labelled.
    pub fn picks(&self, id: &str, names: &dyn Fn() -> Vec<String>) -> bool {
        match (&self.members, &self.send_to) {
            (Some(ids), _) => ids.iter().any(|m| m == id),
            (None, None) => true,
            (None, Some(_)) => self.chooses(&names()),
        }
    }

    /// The `send_to` entries that match none of `peers` (each peer's names, as for
    /// [`Rules::chooses`]).
    pub fn unknown(&self, peers: &[Vec<String>]) -> Vec<String> {
        let Some(list) = &self.send_to else {
            return Vec::new();
        };
        list.iter()
            .filter(|e| !peers.iter().flatten().any(|n| same_name(e, n)))
            .cloned()
            .collect()
    }

    /// One line for `status`, `None` for the defaults: `local 0, send to office-mac`.
    pub fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.local != LocalCompiles::All {
            parts.push(format!("local {}", self.local));
        }
        match &self.send_to {
            Some(list) if list.is_empty() => parts.push("send to no machine".into()),
            Some(list) => parts.push(format!("send to {}", list.join(", "))),
            None => {}
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// What this machine is called in menus and messages.
pub fn this_machine() -> &'static str {
    if cfg!(target_os = "macos") {
        "This Mac"
    } else if cfg!(windows) {
        "This PC"
    } else {
        "This computer"
    }
}

/// [`this_machine`] inside a sentence: `this Mac`.
pub fn this_machine_in_text() -> String {
    let me = this_machine();
    format!("t{}", &me[1..])
}

/// A comma-separated list of names, trimmed, empty entries dropped.
pub fn parse_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether two machine names or labels are the same: case-insensitive, a trailing `.` or
/// `.local` (Bonjour's domain) ignored.
pub fn same_name(a: &str, b: &str) -> bool {
    fn bare(s: &str) -> String {
        let s = s.trim().trim_end_matches('.').to_ascii_lowercase();
        s.strip_suffix(".local").map(str::to_string).unwrap_or(s)
    }
    let a = bare(a);
    !a.is_empty() && a == bare(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn names(ns: &[&str]) -> Vec<String> {
        ns.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn local_compiles_parses_all_and_counts() {
        assert_eq!(LocalCompiles::parse("all"), Some(LocalCompiles::All));
        assert_eq!(LocalCompiles::parse(" ALL "), Some(LocalCompiles::All));
        assert_eq!(LocalCompiles::parse("0"), Some(LocalCompiles::AtMost(0)));
        assert_eq!(LocalCompiles::parse("4"), Some(LocalCompiles::AtMost(4)));
        assert_eq!(LocalCompiles::parse("banana"), None);
        assert_eq!(LocalCompiles::parse("-1"), None);
        assert_eq!(LocalCompiles::AtMost(3).to_string(), "3");
        assert_eq!(LocalCompiles::All.to_string(), "all");
    }

    #[test]
    fn local_compiles_in_toml() {
        #[derive(Deserialize, Serialize, Debug, PartialEq)]
        struct C {
            local_compiles: LocalCompiles,
        }
        let c: C = toml::from_str("local_compiles = 0").unwrap();
        assert_eq!(c.local_compiles, LocalCompiles::AtMost(0));
        let c: C = toml::from_str("local_compiles = \"all\"").unwrap();
        assert_eq!(c.local_compiles, LocalCompiles::All);
        let e = toml::from_str::<C>("local_compiles = \"some\"").unwrap_err();
        assert!(e.to_string().contains("\"all\" or a count"), "{e}");
        assert!(toml::from_str::<C>("local_compiles = -2").is_err());
        let back = toml::to_string(&C {
            local_compiles: LocalCompiles::AtMost(2),
        })
        .unwrap();
        assert_eq!(back.trim(), "local_compiles = 2");
    }

    #[test]
    fn the_build_overrides_the_config() {
        let cfg_to = names(&["desk"]);
        let (r, bad) = Rules::for_request(LocalCompiles::AtMost(2), Some(&cfg_to), &[]);
        assert_eq!(r.local, LocalCompiles::AtMost(2));
        assert_eq!(r.send_to, Some(cfg_to.clone()));
        assert_eq!(bad, None);

        let e = env(&[(LOCAL_ENV, "0"), (SEND_TO_ENV, " office-mac , ,linux-box")]);
        let (r, bad) = Rules::for_request(LocalCompiles::All, Some(&cfg_to), &e);
        assert_eq!(r.local, LocalCompiles::AtMost(0));
        assert_eq!(r.send_to, Some(names(&["office-mac", "linux-box"])));
        assert_eq!(bad, None);

        // A bad value: the config's applies, and the value is reported.
        let e = env(&[(LOCAL_ENV, "banana")]);
        let (r, bad) = Rules::for_request(LocalCompiles::AtMost(1), None, &e);
        assert_eq!(r.local, LocalCompiles::AtMost(1));
        assert_eq!(bad.as_deref(), Some("banana"));

        // Empty values count as unset.
        let e = env(&[(LOCAL_ENV, " "), (SEND_TO_ENV, ",")]);
        let (r, bad) = Rules::for_request(LocalCompiles::All, None, &e);
        assert!(r.is_default());
        assert_eq!(bad, None);
        assert_eq!(r.describe(), None);
    }

    #[test]
    fn a_rule_comes_between_the_build_and_the_config() {
        let rule = Rules {
            local: LocalCompiles::AtMost(0),
            send_to: Some(names(&["office-mac"])),
            members: Some(names(&["aa"])),
            wait: true,
            rule: Some(3),
        };
        let cfg_to = names(&["desk"]);
        let (r, _) = Rules::resolve(LocalCompiles::All, Some(&cfg_to), Some(rule.clone()), &[]);
        assert_eq!(r, rule);
        let (r, _) = Rules::resolve(LocalCompiles::All, Some(&cfg_to), None, &[]);
        assert_eq!(r.send_to, Some(cfg_to.clone()));
        // The build's variable wins, and nothing waits.
        let e = env(&[(LOCAL_ENV, "all")]);
        let (r, _) = Rules::resolve(LocalCompiles::All, None, Some(rule.clone()), &e);
        assert_eq!(r.local, LocalCompiles::All);
        assert_eq!(r.send_to, rule.send_to);
        assert!(!r.wait);
        // Another machine labelled with the picked one's name is not picked.
        let named = || names(&["linux-box", "office-mac"]);
        assert!(r.picks("aa", &named) && !r.picks("bb", &named));
        let e = env(&[(SEND_TO_ENV, "linux-box")]);
        let (r, _) = Rules::resolve(LocalCompiles::All, None, Some(rule.clone()), &e);
        assert_eq!(r.local, LocalCompiles::AtMost(0));
        assert_eq!(r.send_to, Some(names(&["linux-box"])));
        assert!(r.picks("bb", &|| names(&["linux-box"])) && !r.picks("aa", &|| names(&["a"])));
        assert!(!r.wait);
        // One with no meaning changes nothing, and is named.
        let e = env(&[(LOCAL_ENV, "banana")]);
        let (r, bad) = Rules::resolve(LocalCompiles::All, None, Some(rule.clone()), &e);
        assert_eq!((r, bad.as_deref()), (rule.clone(), Some("banana")));
        // A rule that sends nothing stays so.
        let none = Rules {
            local: LocalCompiles::All,
            send_to: Some(Vec::new()),
            members: None,
            wait: false,
            rule: Some(4),
        };
        let (r, _) = Rules::resolve(LocalCompiles::All, None, Some(none), &[]);
        assert!(!r.chooses(&names(&["office-mac"])));
        assert_eq!(r.describe().as_deref(), Some("send to no machine"));
    }

    #[test]
    fn names_match_by_host_name_or_label() {
        let (r, _) = Rules::for_request(
            LocalCompiles::AtMost(0),
            None,
            &env(&[(SEND_TO_ENV, "Office-Mac,desk")]),
        );
        assert!(r.chooses(&names(&["office-mac.local", "Office-Mac"])));
        assert!(r.chooses(&names(&["linux-box", "ci", "desk"])));
        assert!(!r.chooses(&names(&["laptop", "ci"])));
        assert!(Rules::default().chooses(&names(&["anything"])));
        assert!(!same_name("", ""));
        assert!(same_name("box.local.", "BOX"));

        let peers = vec![names(&["office-mac.local"]), names(&["linux-box", "ci"])];
        assert_eq!(r.unknown(&peers), names(&["desk"]));
        assert_eq!(
            r.describe().as_deref(),
            Some("local 0, send to Office-Mac, desk")
        );
    }
}
