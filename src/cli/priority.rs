//! `mmrc priority`: the folder whose builds get this machine's compile slots before others.

use crate::placement::control::{PlacementControl, PlacementReply, Until};
use crate::placement::rule;
use crate::protocol::{Control, ControlReply};
use std::path::{Path, PathBuf};

const USE: &str = "usage: mmrc priority [--json] | mmrc priority <folder> [--for 2h | --until \
                   18:00|tomorrow] | mmrc priority off";

#[derive(Debug, PartialEq, Eq)]
enum Ask {
    Show { json: bool },
    Do(PlacementControl),
}

/// `mmrc priority <rest>`, `cwd` the current directory.
fn parse(rest: &[String], cwd: &Path) -> Result<Ask, String> {
    let (mut json, mut until, mut name) = (false, Until::Changed, None);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json = true,
            "--for" => {
                let v = it.next().ok_or("--for needs a value")?;
                let secs =
                    rule::parse_for(v).ok_or(format!("--for {v:?}: give 30m, 2h or 1h30m"))?;
                until = Until::For(secs);
            }
            "--until" => {
                until = Until::At(it.next().ok_or("--until needs a value")?.clone());
            }
            f if f.starts_with('-') => return Err(format!("unknown option {f}")),
            _ if name.is_some() => return Err("one folder at a time goes first".into()),
            n => name = Some(n),
        }
    }
    let timed = until != Until::Changed;
    match name {
        None if timed => Err("name the folder that goes first".into()),
        None => Ok(Ask::Show { json }),
        Some(_) if json => Err("--json only shows what is set".into()),
        Some("off") if timed => Err("mmrc priority off takes nothing more".into()),
        Some(n) => Ok(Ask::Do(PlacementControl::First {
            dir: (n != "off").then(|| rule::canonical(&PathBuf::from(n), cwd)),
            until,
        })),
    }
}

/// `mmrc priority <rest>`.
pub(super) fn main(rest: &[String]) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let (c, json) = match parse(rest, &cwd) {
        Ok(Ask::Show { json }) => (PlacementControl::Show { dir: None }, json),
        Ok(Ask::Do(c)) => (c, false),
        Err(e) => return super::usage_error(&format!("mmrc priority: {e}\n{USE}")),
    };
    let socket = crate::config::paths().socket;
    let reply = match super::control(&socket, Control::Placement(c)) {
        Ok(ControlReply::Placement(r)) => r,
        Ok(other) => anyhow::bail!("unexpected answer: {other:?}"),
        Err(e) if super::no_daemon(&e) => {
            anyhow::bail!("the daemon is not running (mmrc daemon, or any build, starts it)")
        }
        Err(e) => return Err(super::unanswered(&socket, e)),
    };
    match reply {
        PlacementReply::Done(t) => println!("{t}"),
        PlacementReply::Refused(t) => {
            eprintln!("mmrc priority: {t}");
            return Ok(1);
        }
        PlacementReply::Report(r, _) if json => {
            let first = r.first.map(|(f, _)| f);
            println!("{}", serde_json::to_string_pretty(&first)?);
        }
        PlacementReply::Report(r, _) => match r.first {
            Some((f, until)) => println!(
                "{} goes first, until {}",
                f.dir.display(),
                until.unwrap_or_else(|| "changed".into())
            ),
            None => println!("no folder goes first: builds take turns"),
        },
        PlacementReply::Claimed(_) => anyhow::bail!("unexpected answer"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_say_what_to_do() {
        let p = |s: &str| {
            let v: Vec<String> = s.split_whitespace().map(str::to_string).collect();
            parse(&v, Path::new("/nonexistent-cwd"))
        };
        let first = |dir: Option<&str>, until| {
            let dir = dir.map(PathBuf::from);
            Ok(Ask::Do(PlacementControl::First { dir, until }))
        };
        assert_eq!(p(""), Ok(Ask::Show { json: false }));
        assert_eq!(p("--json"), Ok(Ask::Show { json: true }));
        assert_eq!(
            p("sub"),
            first(Some("/nonexistent-cwd/sub"), Until::Changed)
        );
        assert_eq!(p("/w --for 2h"), first(Some("/w"), Until::For(7200)));
        let evening = Until::At("18:00".into());
        assert_eq!(p("--until 18:00 /w"), first(Some("/w"), evening));
        assert_eq!(p("off"), first(None, Until::Changed));
        for bad in [
            "a b",
            "--for 2h",
            "off --for 2h",
            "a --json",
            "a --x",
            "a --for",
        ] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
