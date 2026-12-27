//! `mmrc send`: where this machine's compiles go. Shows the placement rule in force (for this
//! machine and the current directory), sets one (`mmrc send <machine>...`, `mmrc send
//! here`), removes one (`mmrc send auto`) and lets waiting units compile here (`mmrc send
//! release`).

use crate::placement::control::{PlacementControl, PlacementReply, Until};
use crate::placement::live::{Report, RuleView};
use crate::placement::rule::{self, Scope};
use crate::protocol::{Control, ControlReply};
use std::path::PathBuf;

/// What `mmrc send` was asked.
#[derive(Debug, PartialEq, Eq)]
enum Ask {
    Show { json: bool },
    Do(PlacementControl),
}

/// The usage line of `mmrc send`.
const USE: &str = "usage: mmrc send [--json] | mmrc send <machine>[,<machine>...] [--here] \
                   [--for 2h | --until 18:00|tomorrow] [--dir <path>] [--keep-serving] | mmrc send \
                   here [--for ...|--until ...] [--dir <path>] | mmrc send auto [--dir <path> \
                   | --all] | mmrc send release";

/// `mmrc send <rest>`, `cwd` the current directory.
fn parse(rest: &[String], cwd: &std::path::Path) -> Result<Ask, String> {
    let mut machines: Vec<String> = Vec::new();
    let (mut here, mut keep, mut all, mut json) = (false, false, false, false);
    let mut until = Until::Changed;
    let mut dir: Option<PathBuf> = None;
    let mut it = rest.iter();
    let mut verb: Option<&str> = None;
    while let Some(a) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match a.as_str() {
            "--here" => here = true,
            "--keep-serving" => keep = true,
            "--all" => all = true,
            "--json" => json = true,
            "--for" => {
                let v = value("--for")?;
                let secs =
                    rule::parse_for(&v).ok_or(format!("--for {v:?}: give 30m, 2h or 1h30m"))?;
                until = Until::For(secs);
            }
            "--until" => until = Until::At(value("--until")?),
            "--dir" => dir = Some(rule::canonical(&PathBuf::from(value("--dir")?), cwd)),
            f if f.starts_with('-') => return Err(format!("unknown option {f}")),
            "auto" | "release" | "here" if verb.is_none() && machines.is_empty() => {
                verb = Some(a.as_str())
            }
            m => machines.push(m.to_string()),
        }
    }
    let scope = match &dir {
        Some(d) => Scope::Dir(d.clone()),
        None => Scope::Machine,
    };
    let timed = until != Until::Changed;
    if json && (verb.is_some() || !machines.is_empty()) {
        return Err("--json only shows the rules: it takes no machine and no command".into());
    }
    Ok(match verb {
        Some("auto") => {
            if !machines.is_empty() || here || keep || timed || (all && dir.is_some()) {
                return Err("mmrc send auto takes --dir <path> or --all only".into());
            }
            Ask::Do(PlacementControl::Auto {
                scope: if all { None } else { Some(scope) },
            })
        }
        Some("release") => {
            if !machines.is_empty() || here || keep || timed || dir.is_some() || all {
                return Err("mmrc send release takes nothing more".into());
            }
            Ask::Do(PlacementControl::Release)
        }
        Some(_) => {
            if !machines.is_empty() || all || keep {
                return Err("mmrc send here takes --for, --until and --dir only".into());
            }
            Ask::Do(PlacementControl::Set {
                scope,
                machines: Vec::new(),
                here: true,
                until,
                keep_serving: false,
            })
        }
        None if machines.is_empty() => {
            if here || keep || timed || all || dir.is_some() {
                return Err("name the machines to compile on".into());
            }
            Ask::Show { json }
        }
        None => {
            if all {
                return Err("--all goes with mmrc send auto".into());
            }
            Ask::Do(PlacementControl::Set {
                scope,
                machines,
                here,
                until,
                keep_serving: keep,
            })
        }
    })
}

/// `mmrc send <rest>`.
pub(super) fn main(rest: &[String]) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let ask = match parse(rest, &cwd) {
        Ok(a) => a,
        Err(e) => return super::usage_error(&format!("mmrc send: {e}\n{USE}")),
    };
    let socket = crate::config::paths().socket;
    let (c, json) = match ask {
        Ask::Show { json } => (
            PlacementControl::Show {
                dir: Some(cwd.clone()),
            },
            json,
        ),
        Ask::Do(c) => (c, false),
    };
    let reply = match super::control(&socket, Control::Placement(c)) {
        Ok(ControlReply::Placement(r)) => r,
        Ok(other) => anyhow::bail!("unexpected answer: {other:?}"),
        Err(e) if super::no_daemon(&e) => {
            anyhow::bail!("the daemon is not running (mmrc daemon, or any build, starts it)")
        }
        Err(e) => return Err(super::unanswered(&socket, e)),
    };
    match reply {
        PlacementReply::Done(t) => {
            println!("{}", super::farm_printable(&t));
            Ok(0)
        }
        PlacementReply::Refused(t) => {
            eprintln!("mmrc send: {}", super::farm_printable(&t));
            Ok(1)
        }
        PlacementReply::Report(r, here) if json => {
            let v = serde_json::json!({ "rules": r, "for_this_dir": here });
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(0)
        }
        PlacementReply::Report(r, here) => {
            let text = show(&r, here.as_ref(), &cwd);
            print!("{}", super::farm_printable(&text));
            Ok(0)
        }
        PlacementReply::Claimed(_) => anyhow::bail!("unexpected answer"),
    }
}

/// One rule in a line: `office-mac only, until 16:40 (1h 20m left)`.
fn rule_line(v: &RuleView, now: u64) -> String {
    let mut s = v.what.clone();
    match (v.rule.until, &v.until_text) {
        (Some(u), Some(t)) => s.push_str(&format!(", until {t} ({} left)", rule::left(u, now))),
        _ => s.push_str(", until changed"),
    }
    s
}

/// What `mmrc send` prints: the rules, the one for `cwd`, what waits and what stayed here.
fn show(r: &Report, here: Option<&RuleView>, cwd: &std::path::Path) -> String {
    let mut out = String::new();
    if let Some(e) = &r.error {
        out.push_str(&format!(
            "the rules cannot be read ({e}): none is in force\n"
        ));
    }
    match &r.machine {
        Some(m) => out.push_str(&format!("this machine: {}\n", rule_line(m, r.now))),
        None if r.send_off => out.push_str(
            "this machine: this machine only (sending is off: mmrc farm send local on)\n",
        ),
        None => out.push_str("this machine: automatic (no rule)\n"),
    }
    match here {
        Some(v) if matches!(v.scope, Scope::Dir(_)) => {
            let Scope::Dir(d) = &v.scope else {
                unreachable!()
            };
            out.push_str(&format!(
                "this directory: {} (the rule for {})\n",
                rule_line(v, r.now),
                d.display()
            ));
        }
        _ => {
            if !r.dirs.is_empty() {
                out.push_str(&format!(
                    "this directory ({}): the machine's placement\n",
                    cwd.display()
                ));
            }
        }
    }
    for d in &r.dirs {
        if let Scope::Dir(p) = &d.scope {
            out.push_str(&format!(
                "  rule for {}: {}\n",
                p.display(),
                rule_line(d, r.now)
            ));
        }
    }
    if let Some(c) = &r.config {
        out.push_str(&format!("config: {c} (a rule above wins over it)\n"));
    }
    for v in r.machine.iter().chain(&r.dirs) {
        if !v.gone.is_empty() {
            out.push_str(&format!(
                "gone from the farm: {} (still in the rule)\n",
                v.gone.join(", ")
            ));
        }
    }
    match r.serving_held.then_some(r.serving_until) {
        Some(Some(t)) => out.push_str(&format!(
            "serving: this machine takes no work from others until {} (--keep-serving keeps \
             it serving)\n",
            crate::farm::view::clock(t)
        )),
        Some(None) => out.push_str(
            "serving: this machine takes no work from others while the rule lasts \
             (--keep-serving keeps it serving)\n",
        ),
        None => {}
    }
    if !r.waiting.is_empty() {
        let mut by: Vec<(String, usize)> = Vec::new();
        for w in &r.waiting {
            let line = if w.cause.alerts() {
                format!(
                    "for {}, which {}: {}",
                    w.machines,
                    w.cause.said_of(&w.machines),
                    w.cause.fix()
                )
            } else {
                format!("for {} (busy: they go as it frees up)", w.machines)
            };
            match by.iter_mut().find(|(l, _)| *l == line) {
                Some((_, n)) => *n += 1,
                None => by.push((line, 1)),
            }
        }
        for (line, n) in by {
            let units = if n == 1 { "unit" } else { "units" };
            out.push_str(&format!("waiting: {n} {units} {line}\n"));
        }
        out.push_str(
            "  mmrc send release   compiles the waiting units and the rest of their builds here (the rule stays)\n",
        );
        let waited = |v: &RuleView| r.waiting.iter().any(|w| w.rule == Some(v.rule.id));
        for v in r.machine.iter().chain(&r.dirs).filter(|v| waited(v)) {
            out.push_str(&match &v.scope {
                Scope::Machine => "  mmrc send auto      turns the rule off\n".to_string(),
                Scope::Dir(d) => {
                    let d = d.display().to_string();
                    let d = if d.contains(char::is_whitespace) {
                        format!("\"{d}\"")
                    } else {
                        d
                    };
                    format!("  mmrc send auto --dir {d}  turns that folder's rule off\n")
                }
            });
        }
    }
    for (why, n) in &r.stayed {
        out.push_str(&format!("ran here anyway: {n} ({why})\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::live::{Cause, WaitView};
    use crate::placement::rule::{Choice, Pick, Rule};
    use std::path::Path;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    fn set(machines: &[&str], here: bool, until: Until, scope: Scope, keep: bool) -> Ask {
        Ask::Do(PlacementControl::Set {
            scope,
            machines: machines.iter().map(|m| m.to_string()).collect(),
            here,
            until,
            keep_serving: keep,
        })
    }

    #[test]
    fn arguments_say_what_to_do() {
        let cwd = Path::new("/nonexistent-cwd");
        let p = |s: &str| parse(&args(s), cwd);
        assert_eq!(p(""), Ok(Ask::Show { json: false }));
        assert_eq!(p("--json"), Ok(Ask::Show { json: true }));
        assert_eq!(
            p("office-mac --for 2h"),
            Ok(set(
                &["office-mac"],
                false,
                Until::For(7200),
                Scope::Machine,
                false
            ))
        );
        assert_eq!(
            p("a,b --here --until 18:00 --keep-serving"),
            Ok(set(
                &["a,b"],
                true,
                Until::At("18:00".into()),
                Scope::Machine,
                true
            ))
        );
        assert_eq!(
            p("here --dir sub"),
            Ok(set(
                &[],
                true,
                Until::Changed,
                Scope::Dir(PathBuf::from("/nonexistent-cwd/sub")),
                false
            ))
        );
        assert_eq!(
            p("auto"),
            Ok(Ask::Do(PlacementControl::Auto {
                scope: Some(Scope::Machine)
            }))
        );
        assert_eq!(
            p("auto --all"),
            Ok(Ask::Do(PlacementControl::Auto { scope: None }))
        );
        assert_eq!(p("release"), Ok(Ask::Do(PlacementControl::Release)));
        for bad in [
            "--for 2h",
            "x --for soon",
            "release x",
            "auto --for 1h",
            "here x",
            "x --all",
            "x --bogus",
            "--json x",
            "--json here",
            "auto --json",
            "release --json",
            "x --dir",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_report_reads_plainly() {
        let rule = Rule {
            choice: Choice::Selected {
                machines: vec![Pick {
                    id: "aa".into(),
                    name: "office-mac".into(),
                }],
                here: false,
            },
            until: Some(1000 + 4800),
            keep_serving: false,
            set_at: 1000,
            id: 1,
        };
        let r = Report {
            machine: Some(RuleView {
                scope: Scope::Machine,
                rule,
                what: "office-mac only".into(),
                gone: Vec::new(),
                until_text: Some("16:40".into()),
            }),
            waiting: vec![
                WaitView {
                    krate: "a".into(),
                    dir: "/w".into(),
                    rule: Some(1),
                    machines: "office-mac".into(),
                    cause: Cause::Offline,
                    secs: 3,
                };
                2
            ],
            stayed: vec![("a link with a custom -C linker".into(), 4)],
            serving_held: true,
            now: 1000,
            ..Report::default()
        };
        let text = show(&r, None, Path::new("/w"));
        assert!(
            text.contains("this machine: office-mac only, until 16:40 (1h 20m left)\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "waiting: 2 units for office-mac, which is offline: wake it or check its network"
            ),
            "{text}"
        );
        assert!(text.contains("mmrc send release"), "{text}");
        assert!(text.contains("  mmrc send auto  "), "{text}");
        // What is offered turns off the rule they wait under, and no other.
        let mut both = r.clone();
        let mut folder = r.machine.clone().unwrap();
        folder.scope = Scope::Dir("/my w".into());
        folder.rule.id = 2;
        both.dirs = vec![folder];
        let of_machine = show(&both, None, Path::new("/w"));
        assert!(of_machine.contains("  mmrc send auto  "), "{of_machine}");
        assert!(!of_machine.contains("send auto --"), "{of_machine}");
        both.waiting[0].rule = Some(2);
        let of_both = show(&both, None, Path::new("/w"));
        assert!(of_both.contains("  mmrc send auto  "), "{of_both}");
        assert!(
            of_both.contains("  mmrc send auto --dir \"/my w\"  "),
            "{of_both}"
        );
        both.waiting.truncate(1);
        let of_folder = show(&both, None, Path::new("/w"));
        assert!(!of_folder.contains("  mmrc send auto  "), "{of_folder}");
        assert!(
            text.contains("ran here anyway: 4 (a link with a custom -C linker)"),
            "{text}"
        );
        assert!(text.contains("takes no work from others"), "{text}");
        let none = show(&Report::default(), None, Path::new("/w"));
        assert_eq!(none, "this machine: automatic (no rule)\n");
    }
}
