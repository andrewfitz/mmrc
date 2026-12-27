//! `mmrc send` and the menu bar item's Compile On menu, in the daemon: show, set and remove
//! placement rules, let waiting units compile here, and claim alerts to show.

use super::live::{Live, Report, RuleView, choice, member_names};
use super::rule::{self, Pick, Scope};
use crate::daemon::state::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// When a rule ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Until {
    /// When it is changed.
    Changed,
    /// After this many seconds.
    For(u64),
    /// At this local time (`18:00`, `tomorrow`).
    At(String),
    /// At this moment, in unix seconds (a rule changed but kept to its end).
    Unix(u64),
}

/// A placement request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlacementControl {
    /// What is in force, and for `dir` if given.
    Show { dir: Option<PathBuf> },
    /// Compile on `machines` (names, labels or member ids; this machine's name or `here`
    /// for this one), and on this machine too if `here`. No machine but this one: this
    /// machine only.
    Set {
        scope: Scope,
        machines: Vec<String>,
        here: bool,
        until: Until,
        keep_serving: bool,
    },
    /// Remove the rule of `scope`; `None`: every rule (and the send switch goes back on).
    Auto { scope: Option<Scope> },
    /// Let the units waiting now compile here.
    Release,
    /// The menu bar item shows these alerts.
    Claim(Vec<u64>),
    /// Builds under `dir` get compile slots here before others; `None`: none does.
    First { dir: Option<PathBuf>, until: Until },
}

/// The daemon's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlacementReply {
    /// What was done.
    Done(String),
    /// Why not.
    Refused(String),
    /// What is in force, and the rule for the directory asked about (`None`: none there, or
    /// none asked).
    Report(Box<Report>, Option<RuleView>),
    /// The alerts the menu bar item is to show.
    Claimed(Vec<u64>),
}

/// Answer `c`.
pub fn control(state: &State, c: PlacementControl) -> PlacementReply {
    let live = &state.placement;
    match c {
        PlacementControl::Show { dir } => {
            let report = live.report(state);
            let at = dir.map(|d| rule::canonical(&d, &d));
            let for_dir = at.and_then(|d| {
                let (scope, _) = live.rule_for(&[d])?;
                match &scope {
                    Scope::Machine => report.machine.clone(),
                    Scope::Dir(p) => report
                        .dirs
                        .iter()
                        .find(|v| v.scope == Scope::Dir(p.clone()))
                        .cloned(),
                }
            });
            PlacementReply::Report(Box::new(report), for_dir)
        }
        PlacementControl::Set {
            scope,
            machines,
            here,
            until,
            keep_serving,
        } => set(state, scope, &machines, here, until, keep_serving),
        PlacementControl::Auto { scope } => auto(state, scope),
        PlacementControl::Release => match live.release() {
            0 => PlacementReply::Done("no unit is waiting".into()),
            1 => PlacementReply::Done("the waiting unit compiles here now".into()),
            n => PlacementReply::Done(format!("{n} waiting units compile here now")),
        },
        PlacementControl::Claim(ids) => PlacementReply::Claimed(live.claim(&ids)),
        PlacementControl::First { dir, until } => {
            let reply = first(live, dir, &until);
            crate::daemon::lead::first_dir_changed(state);
            reply
        }
    }
}

/// Whether `name` names this machine, which the farm shows as `own`.
fn is_here(name: &str, own: &str) -> bool {
    let n = name.trim();
    ["here", "local", "this", crate::placement::this_machine()]
        .iter()
        .any(|h| n.eq_ignore_ascii_case(h))
        || crate::placement::same_name(n, &crate::sys::hostname())
        || crate::placement::same_name(n, own)
}

/// The farm members `name` names among `members` (member id to the name shown): the one of
/// that id, else the one shown by that name, else every one that calls itself so or has that
/// label (`others`: these of the member shown by a name).
fn find(
    members: BTreeMap<String, String>,
    name: &str,
    others: &dyn Fn(&str) -> Vec<String>,
) -> Vec<Pick> {
    use crate::placement::same_name;
    let all: Vec<Pick> = (members.into_iter())
        .map(|(id, name)| Pick { id, name })
        .collect();
    let one = (all.iter())
        .find(|p| p.id.eq_ignore_ascii_case(name.trim()))
        .or_else(|| all.iter().find(|p| same_name(&p.name, name)));
    if let Some(p) = one {
        return vec![p.clone()];
    }
    all.into_iter()
        .filter(|p| others(&p.name).iter().any(|n| same_name(n, name)))
        .collect()
}

fn set(
    state: &State,
    scope: Scope,
    names: &[String],
    mut here: bool,
    until: Until,
    keep_serving: bool,
) -> PlacementReply {
    let mut picks: Vec<Pick> = Vec::new();
    let mut unknown = Vec::new();
    for n in names.iter().flat_map(|n| crate::placement::parse_list(n)) {
        if is_here(&n, state.membership.name()) {
            here = true;
            continue;
        }
        let found = find(member_names(state), &n, &|shown| {
            state.farm.peer_names(shown)
        });
        if found.is_empty() {
            unknown.push(n);
        }
        for p in found {
            if !picks.iter().any(|q| q.id == p.id) {
                picks.push(p);
            }
        }
    }
    if !unknown.is_empty() {
        let known: Vec<String> = member_names(state).into_values().collect();
        return PlacementReply::Refused(format!(
            "no machine {} in the farm (its machines: {})",
            unknown.join(", "),
            if known.is_empty() {
                "none but this one".to_string()
            } else {
                known.join(", ")
            }
        ));
    }
    if picks.is_empty() && !here {
        return PlacementReply::Refused("name at least one machine".into());
    }
    let scope = match scope {
        Scope::Dir(d) => Scope::Dir(rule::canonical(&d, &d)),
        s => s,
    };
    let now = Live::now();
    let end = match end_of(&until, now) {
        Ok(end) => end,
        Err(e) => return PlacementReply::Refused(e),
    };
    let choice = choice(picks, here);
    let (r, saved) = state
        .placement
        .change(|b, now| b.set(&scope, choice, end, keep_serving, now));
    state.peers.wake_waiting();
    let names = member_names(state);
    let what = r.what(&crate::placement::this_machine_in_text(), &|id| {
        names.get(id).cloned()
    });
    let mut text = format!("compiling on {what}");
    if let Scope::Dir(d) = &scope {
        text.push_str(&format!(" for {}", d.display()));
    }
    match r.until {
        Some(u) => text.push_str(&format!(" until {}", rule::when(u, now, &rule::offset_at))),
        None => text.push_str(" until changed"),
    }
    if matches!(scope, Scope::Machine) && r.keeps_here_free() && !keep_serving {
        text.push_str(". This machine takes no work from others meanwhile");
    }
    if let Err(e) = saved {
        text.push_str(&format!(" ({e}: it ends when the daemon does)"));
    }
    PlacementReply::Done(text)
}

/// The moment `until` names, seen at `now`: `None` when changed.
fn end_of(until: &Until, now: u64) -> Result<Option<u64>, String> {
    Ok(match until {
        Until::Changed => None,
        Until::For(secs) => Some(now.saturating_add(*secs)),
        Until::Unix(t) => Some(*t),
        Until::At(t) => Some(
            rule::parse_until(t, now, &rule::offset_at)
                .ok_or_else(|| format!("{t:?} is no time: give 18:00, 6:30 or tomorrow"))?,
        ),
    })
}

/// `mmrc priority`: set, or with no `dir` end, which folder's builds go first.
fn first(live: &Live, dir: Option<PathBuf>, until: &Until) -> PlacementReply {
    let now = Live::now();
    let end = match end_of(until, now) {
        Ok(end) => end,
        Err(e) => return PlacementReply::Refused(e),
    };
    let set = dir.map(|d| rule::First {
        dir: rule::canonical(&d, &d),
        until: end,
    });
    if let Some(f) = set.as_ref().filter(|f| !f.dir.is_dir()) {
        return PlacementReply::Refused(format!("{} is no folder here", f.dir.display()));
    }
    let (had, saved) = live.change(|b, _| std::mem::replace(&mut b.first, set.clone()));
    let mut text = match (&set, had) {
        (Some(f), _) => {
            let end = f.until.map_or("changed".to_string(), |u| {
                rule::when(u, now, &rule::offset_at)
            });
            format!(
                "builds in {} go first on this machine until {end}: they take three of every four \
                 compile slots that free up",
                f.dir.display()
            )
        }
        (None, Some(f)) => format!("builds in {} no longer go first", f.dir.display()),
        (None, None) => "no folder went first".to_string(),
    };
    if let Err(e) = saved {
        text.push_str(&format!(" ({e}: it ends when the daemon does)"));
    }
    PlacementReply::Done(text)
}

fn auto(state: &State, scope: Option<Scope>) -> PlacementReply {
    let scope = scope.map(|s| match s {
        Scope::Dir(d) => Scope::Dir(rule::canonical(&d, &d)),
        s => s,
    });
    let (had, saved) = state.placement.change(|b, _| match &scope {
        None => b.clear(),
        Some(s) => b.remove(s),
    });
    let mut text = match (&scope, had) {
        (_, false) if scope.is_none() => "no rule was in force".to_string(),
        (Some(Scope::Dir(d)), false) => format!("no rule for {}", d.display()),
        (Some(Scope::Machine), false) => "no machine-wide rule".to_string(),
        (Some(Scope::Dir(d)), true) => format!("removed the rule for {}", d.display()),
        _ => "compiles go anywhere again".to_string(),
    };
    if had && let Err(e) = saved {
        text.push_str(&format!(" ({e}: it is back once the daemon restarts)"));
    }
    let switches = &state.farm.switches;
    if scope.as_ref().is_none_or(|s| matches!(s, Scope::Machine))
        && !switches.on(crate::farm::switches::Which::Send)
    {
        let by = state.membership.name().to_string();
        if switches
            .set(crate::farm::switches::Which::Send, true, &by)
            .is_ok()
        {
            text.push_str(". Sending to other machines is on again");
        }
    }
    state.peers.wake_waiting();
    PlacementReply::Done(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine's name goes before another's label of the same text, a label picks every
    /// machine that has it, and this machine answers to the name the farm shows for it.
    #[test]
    fn a_name_goes_before_a_label_and_a_label_names_all() {
        let members: BTreeMap<String, String> = [("aa", "office"), ("bb", "desk"), ("cc", "box")]
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .into();
        let others = |shown: &str| -> Vec<String> {
            let of: &[&str] = match shown {
                "office" => &["office.example.com", "desk", "ci"],
                "box" => &["ci"],
                _ => &[],
            };
            of.iter().map(|n| n.to_string()).collect()
        };
        let ids = |name: &str| -> Vec<String> {
            (find(members.clone(), name, &others).into_iter())
                .map(|p| p.id)
                .collect()
        };
        assert_eq!(ids("desk"), ["bb"], "a name, not the label of another");
        assert_eq!(ids("ci"), ["aa", "cc"]);
        assert_eq!(ids("CC"), ["cc"], "a member id");
        assert_eq!(ids("office.example.com"), ["aa"]);
        assert!(ids("nope").is_empty());

        assert!(is_here("Farm-Name.local", "farm-name"));
        assert!(is_here("here", "farm-name"));
        assert!(!is_here("desk", "farm-name"));
    }

    /// A rule that can't be taken off the disk comes back with the next daemon: the reply says
    /// so.
    #[test]
    fn a_removed_rule_that_stays_on_disk_is_told() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(td.path());
        // The rules' file can't be replaced: a folder is there.
        std::fs::create_dir_all(paths.dir.join(rule::FILE).join("x")).unwrap();
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let here = ["here".to_string()];
        let set = set(&st, Scope::Machine, &here, true, Until::Changed, false);
        assert!(
            matches!(&set, PlacementReply::Done(t) if t.contains("it ends when the daemon does")),
            "{set:?}"
        );
        let gone = auto(&st, None);
        assert!(
            matches!(&gone, PlacementReply::Done(t) if t.contains("once the daemon restarts")),
            "{gone:?}"
        );
        assert!(st.placement.book().is_empty());
    }
}
