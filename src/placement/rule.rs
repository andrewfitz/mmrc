//! Placement rules: where compiles go, set with `mmrc send` or the menu bar item, for this
//! machine or for one directory, until changed or until a time. Kept in
//! `<state dir>/`[`FILE`]; never in a repository.
//!
//! A rule picks farm machines by member id and remembers the name each was last seen by, so
//! a machine renamed or gone from the farm stays in the rule and shows as gone.

use super::{LocalCompiles, Rules};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The rules' file in the state dir.
pub const FILE: &str = "placement.json";

/// The local hour "until tomorrow" ends at.
pub const TOMORROW_HOUR: u32 = 6;

/// A farm machine a rule picks: its member id (its key, in hex) and the name it was last
/// seen by.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub id: String,
    pub name: String,
}

/// Where a rule lets compiles go.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// Only these machines, and this one too if `here`. Units go to them as they would go to
    /// any machine with no rule.
    Selected { machines: Vec<Pick>, here: bool },
    /// This machine only: nothing is sent.
    Here,
}

/// One rule.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub choice: Choice,
    /// When it ends, in unix seconds (`None`: when changed).
    #[serde(default)]
    pub until: Option<u64>,
    /// This machine keeps serving other machines although the rule keeps it free.
    #[serde(default)]
    pub keep_serving: bool,
    /// Set at, in unix seconds; also what tells one rule from the next.
    pub set_at: u64,
    /// A number no other rule of this machine had: notices are said once per rule.
    pub id: u64,
}

/// A rule for the requests under `dir`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DirRule {
    pub dir: PathBuf,
    pub rule: Rule,
}

/// Where a rule applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    /// This machine's every build.
    Machine,
    /// Builds under this directory.
    Dir(PathBuf),
}

/// The folder whose builds get compile slots here before others (`mmrc priority`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct First {
    /// Canonical.
    pub dir: PathBuf,
    /// When that ends, in unix seconds (`None`: when changed).
    #[serde(default)]
    pub until: Option<u64>,
}

/// Every rule of this machine: what [`FILE`] holds.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Book {
    #[serde(default)]
    pub machine: Option<Rule>,
    #[serde(default)]
    pub dirs: Vec<DirRule>,
    /// No placement rule: it says in what order, not where.
    #[serde(default)]
    pub first: Option<First>,
    /// The last rule id given.
    #[serde(default)]
    pub last_id: u64,
}

impl Rule {
    /// Whether it leaves this machine out: its compiles go elsewhere.
    pub fn keeps_here_free(&self) -> bool {
        matches!(&self.choice, Choice::Selected { here: false, .. })
    }

    /// The machines it picks (none for [`Choice::Here`]).
    pub fn machines(&self) -> &[Pick] {
        match &self.choice {
            Choice::Selected { machines, .. } => machines,
            Choice::Here => &[],
        }
    }

    /// Whether it has ended at `now` (unix seconds).
    pub fn ended(&self, now: u64) -> bool {
        self.until.is_some_and(|u| u <= now)
    }

    /// Its placement, as a request's: the machines it picks by their names now (`name_of`
    /// a member id; one that is gone is left out). Units wait for those machines when this
    /// machine is left out.
    pub fn rules(&self, name_of: &dyn Fn(&str) -> Option<String>) -> Rules {
        match &self.choice {
            Choice::Here => Rules {
                local: LocalCompiles::All,
                send_to: Some(Vec::new()),
                members: None,
                wait: false,
                rule: Some(self.id),
            },
            Choice::Selected { machines, here } => Rules {
                local: if *here {
                    LocalCompiles::All
                } else {
                    LocalCompiles::AtMost(0)
                },
                send_to: Some(machines.iter().filter_map(|p| name_of(&p.id)).collect()),
                members: Some(machines.iter().map(|p| p.id.clone()).collect()),
                wait: !*here,
                rule: Some(self.id),
            },
        }
    }

    /// The names of the machines it picks that are no longer in the farm.
    pub fn gone(&self, name_of: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
        self.machines()
            .iter()
            .filter(|p| name_of(&p.id).is_none())
            .map(|p| p.name.clone())
            .collect()
    }

    /// The rule in a few words, `here` being what this machine is called: `office-mac only`,
    /// `office-mac and This Mac`, `This Mac only`.
    pub fn what(&self, here: &str, name_of: &dyn Fn(&str) -> Option<String>) -> String {
        match &self.choice {
            Choice::Here => format!("{here} only"),
            Choice::Selected { machines, here: me } => {
                let mut names: Vec<String> = machines
                    .iter()
                    .map(|p| name_of(&p.id).unwrap_or_else(|| format!("{} (gone)", p.name)))
                    .collect();
                if *me {
                    names.push(here.to_string());
                }
                match names.as_slice() {
                    [] => "no machine".into(),
                    [one] => format!("{one} only"),
                    [a, b] => format!("{a} and {b}"),
                    [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
                }
            }
        }
    }
}

impl Book {
    /// The rules kept at `path`: none if there is no file; `Err` with why if it can't be
    /// read (the rules are then none).
    pub fn load(path: &Path) -> Result<Book, String> {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Write the rules to `path` (aside, then renamed into place).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::daemon::ingest::write_atomic(path, &text, 0o644)
    }

    /// Whether there is no rule.
    pub fn is_empty(&self) -> bool {
        self.machine.is_none() && self.dirs.is_empty()
    }

    /// Put `choice` in force for `scope` from `now` until `until`, replacing its rule: the
    /// rule.
    pub fn set(
        &mut self,
        scope: &Scope,
        choice: Choice,
        until: Option<u64>,
        keep_serving: bool,
        now: u64,
    ) -> Rule {
        self.last_id += 1;
        let rule = Rule {
            choice,
            until,
            keep_serving,
            set_at: now,
            id: self.last_id,
        };
        match scope {
            Scope::Machine => self.machine = Some(rule.clone()),
            Scope::Dir(dir) => {
                self.dirs.retain(|d| &d.dir != dir);
                self.dirs.push(DirRule {
                    dir: dir.clone(),
                    rule: rule.clone(),
                });
                self.dirs.sort_by(|a, b| a.dir.cmp(&b.dir));
            }
        }
        rule
    }

    /// Remove the rule of `scope`: whether there was one.
    pub fn remove(&mut self, scope: &Scope) -> bool {
        match scope {
            Scope::Machine => self.machine.take().is_some(),
            Scope::Dir(dir) => {
                let before = self.dirs.len();
                self.dirs.retain(|d| &d.dir != dir);
                self.dirs.len() != before
            }
        }
    }

    /// Remove every rule: whether there was one.
    pub fn clear(&mut self) -> bool {
        let had = !self.is_empty();
        self.machine = None;
        self.dirs.clear();
        had
    }

    /// Remove the rules that ended at `now`: each with its scope.
    pub fn expire(&mut self, now: u64) -> Vec<(Scope, Rule)> {
        let mut out = Vec::new();
        (self.first).take_if(|f| f.until.is_some_and(|t| t <= now));
        if let Some(r) = self.machine.take_if(|r| r.ended(now)) {
            out.push((Scope::Machine, r));
        }
        let (ended, kept): (Vec<DirRule>, Vec<DirRule>) = std::mem::take(&mut self.dirs)
            .into_iter()
            .partition(|d| d.rule.ended(now));
        self.dirs = kept;
        out.extend(ended.into_iter().map(|d| (Scope::Dir(d.dir), d.rule)));
        out
    }

    /// The rule for a request in `dirs` (its working dir, target dir and checkouts, each
    /// canonical): the rule of the deepest directory that holds one of them, else this
    /// machine's; with its scope.
    pub fn for_dirs(&self, dirs: &[PathBuf]) -> Option<(Scope, &Rule)> {
        let dir = self
            .dirs
            .iter()
            .filter(|d| dirs.iter().any(|p| p.starts_with(&d.dir)))
            .max_by_key(|d| d.dir.components().count());
        match dir {
            Some(d) => Some((Scope::Dir(d.dir.clone()), &d.rule)),
            None => self.machine.as_ref().map(|r| (Scope::Machine, r)),
        }
    }

    /// The soonest end of a rule, if any rule ends.
    pub fn next_end(&self) -> Option<u64> {
        let dirs = self.dirs.iter().filter_map(|d| d.rule.until);
        self.machine
            .as_ref()
            .and_then(|r| r.until)
            .into_iter()
            .chain(dirs)
            .chain(self.first.as_ref().and_then(|f| f.until))
            .min()
    }
}

/// A duration as `--for` takes it: `90m`, `2h`, `1h30m`, `45s`, `1d` (a bare number is
/// minutes): its seconds.
pub fn parse_for(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Ok(m) = s.parse::<u64>() {
        return m.checked_mul(60).filter(|&t| t > 0);
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    let mut spaced = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            // `1 30m` is no number.
            if spaced && !num.is_empty() {
                return None;
            }
            num.push(c);
            spaced = false;
            continue;
        }
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            ' ' => {
                spaced = true;
                continue;
            }
            _ => return None,
        };
        let n: u64 = std::mem::take(&mut num).parse().ok()?;
        total = total.checked_add(n.checked_mul(unit)?)?;
    }
    (num.is_empty() && total > 0).then_some(total)
}

/// A moment's local offset from UTC in seconds, as [`crate::sys::local_time`] says (0 if it
/// can't).
pub fn offset_at(unix: u64) -> i64 {
    crate::sys::local_time(unix as i64).map_or(0, |t| t.offset)
}

/// The first moment after `now` at local `hour:minute` (`offset` gives a moment's local
/// offset from UTC): today's, else tomorrow's.
pub fn next_at(now: u64, hour: u32, minute: u32, offset: &dyn Fn(u64) -> i64) -> u64 {
    let local = now as i64 + offset(now);
    let midnight = local - local.rem_euclid(86_400);
    let mut at = midnight + i64::from(hour) * 3600 + i64::from(minute) * 60;
    if at <= local {
        at += 86_400;
    }
    // From local to unix seconds with the offset in force then (a clock change between).
    let guess = at - offset(now);
    let unix = at - offset(guess.max(0) as u64);
    unix.max(0) as u64
}

/// An end as `--until` takes it, after `now`: `18:00`, `6:30`, `9` (the next such local
/// time) or `tomorrow` (the next local [`TOMORROW_HOUR`]:00).
pub fn parse_until(s: &str, now: u64, offset: &dyn Fn(u64) -> i64) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    if s == "tomorrow" {
        return Some(next_at(now, TOMORROW_HOUR, 0, offset));
    }
    let (h, m) = match s.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (s.parse::<u32>().ok()?, 0),
    };
    (h < 24 && m < 60).then(|| next_at(now, h, m, offset))
}

/// When `until` is, from `now`, in local time: `16:40` today, `tomorrow 06:00`, else
/// `Dec 22 16:40`.
pub fn when(until: u64, now: u64, offset: &dyn Fn(u64) -> i64) -> String {
    let day = |t: u64| (t as i64 + offset(t)).div_euclid(86_400);
    let local = until as i64 + offset(until);
    let (hh, mm) = (local.rem_euclid(86_400) / 3600, local.rem_euclid(3600) / 60);
    let clock = format!("{hh:02}:{mm:02}");
    match day(until) - day(now) {
        0 => clock,
        1 => format!("tomorrow {clock}"),
        _ => format!("{} {clock}", month_day(local.div_euclid(86_400))),
    }
}

/// Day `days` since the epoch as `Dec 22`.
fn month_day(days: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let z = days + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{} {d}", MONTHS[(m - 1) as usize])
}

/// How long until `until` from `now`, short: `1h 20m`, `45m`, `under a minute`.
pub fn left(until: u64, now: u64) -> String {
    let s = until.saturating_sub(now);
    match (s / 3600, (s % 3600) / 60) {
        (0, 0) => "under a minute".into(),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

/// `dir` made absolute against `cwd` and canonical where it exists (`..` and symlinks
/// resolved), as rules and requests compare directories.
pub fn canonical(dir: &Path, cwd: &Path) -> PathBuf {
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        cwd.join(dir)
    };
    std::fs::canonicalize(&abs).unwrap_or(abs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(id: &str, name: &str) -> Pick {
        Pick {
            id: id.into(),
            name: name.into(),
        }
    }

    fn names(id: &str) -> Option<String> {
        match id {
            "aa" => Some("office-mac".into()),
            "bb" => Some("linux-box".into()),
            _ => None,
        }
    }

    fn utc(_: u64) -> i64 {
        0
    }

    #[test]
    fn durations_read_plainly() {
        assert_eq!(parse_for("2h"), Some(7200));
        assert_eq!(parse_for("90m"), Some(5400));
        assert_eq!(parse_for("1h30m"), Some(5400));
        assert_eq!(parse_for("1h 30m"), Some(5400));
        assert_eq!(parse_for("1 h"), Some(3600));
        assert_eq!(parse_for("45s"), Some(45));
        assert_eq!(parse_for("1d"), Some(86_400));
        assert_eq!(parse_for("30"), Some(1800));
        for bad in ["", "0", "0m", "h", "2x", "1h30", "-1h", "1 30m"] {
            assert_eq!(parse_for(bad), None, "{bad}");
        }
    }

    #[test]
    fn until_is_the_next_such_local_time() {
        // 2026-12-20 10:00 UTC.
        let now = 1_797_760_800;
        assert_eq!(parse_until("18:00", now, &utc), Some(now + 8 * 3600));
        assert_eq!(parse_until("9", now, &utc), Some(now + 23 * 3600));
        assert_eq!(parse_until("tomorrow", now, &utc), Some(now + 20 * 3600));
        // Two hours east of UTC: 12:00 local now, 06:00 local tomorrow is 04:00 UTC.
        let east = |_: u64| 7200;
        assert_eq!(parse_until("tomorrow", now, &east), Some(now + 18 * 3600));
        assert_eq!(parse_until("25:00", now, &utc), None);
        assert_eq!(parse_until("noon", now, &utc), None);
        assert_eq!(when(now + 8 * 3600, now, &utc), "18:00");
        assert_eq!(when(now + 20 * 3600, now, &utc), "tomorrow 06:00");
        assert_eq!(when(now + 3 * 86_400, now, &utc), "Dec 23 10:00");
        assert_eq!(left(now + 5400, now), "1h 30m");
        assert_eq!(left(now + 7200, now), "2h");
        assert_eq!(left(now + 30, now), "under a minute");
    }

    #[test]
    fn a_rule_becomes_a_requests_placement() {
        let only = Rule {
            choice: Choice::Selected {
                machines: vec![pick("aa", "office-mac"), pick("cc", "old-box")],
                here: false,
            },
            until: None,
            keep_serving: false,
            set_at: 1,
            id: 1,
        };
        let r = only.rules(&names);
        assert_eq!(r.local, LocalCompiles::AtMost(0));
        assert_eq!(r.send_to, Some(vec!["office-mac".to_string()]));
        assert!(r.wait);
        assert!(only.keeps_here_free());
        assert_eq!(only.gone(&names), vec!["old-box".to_string()]);
        assert_eq!(
            only.what("This Mac", &names),
            "office-mac and old-box (gone)"
        );

        let with_me = Rule {
            choice: Choice::Selected {
                machines: vec![pick("bb", "linux-box")],
                here: true,
            },
            ..only.clone()
        };
        let r = with_me.rules(&names);
        assert_eq!(r.local, LocalCompiles::All);
        assert!(!r.wait);
        assert_eq!(with_me.what("This Mac", &names), "linux-box and This Mac");

        let here = Rule {
            choice: Choice::Here,
            ..only
        };
        let r = here.rules(&names);
        assert_eq!(r.send_to, Some(Vec::new()));
        assert!(!r.chooses(&["office-mac".to_string()]));
        assert_eq!(here.what("This Mac", &names), "This Mac only");
    }

    #[test]
    fn the_deepest_directory_wins() {
        let mut b = Book::default();
        let here = |b: &mut Book, scope: Scope| b.set(&scope, Choice::Here, None, false, 10);
        here(&mut b, Scope::Machine);
        let repo = PathBuf::from("/w/repo");
        let sub = PathBuf::from("/w/repo/crates/sub");
        let r1 = here(&mut b, Scope::Dir(repo.clone()));
        let r2 = here(&mut b, Scope::Dir(sub.clone()));
        assert_ne!(r1.id, r2.id);
        let of = |b: &Book, p: &str| b.for_dirs(&[PathBuf::from(p)]).map(|(s, _)| s);
        assert_eq!(of(&b, "/w/repo/src"), Some(Scope::Dir(repo.clone())));
        assert_eq!(
            of(&b, "/w/repo/crates/sub/x"),
            Some(Scope::Dir(sub.clone()))
        );
        assert_eq!(of(&b, "/w/repository"), Some(Scope::Machine));
        // A registry crate's working dir matches nothing; its target dir does.
        let both = [
            PathBuf::from("/reg/foo-1.0"),
            PathBuf::from("/w/repo/target"),
        ];
        assert_eq!(
            b.for_dirs(&both).map(|(s, _)| s),
            Some(Scope::Dir(repo.clone()))
        );
        assert!(b.remove(&Scope::Machine));
        assert_eq!(of(&b, "/elsewhere"), None);
        assert!(b.remove(&Scope::Dir(sub)));
        assert!(!b.remove(&Scope::Dir(PathBuf::from("/nope"))));
        assert!(b.clear());
        assert!(b.is_empty());
    }

    #[test]
    fn rules_end_and_are_kept() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(FILE);
        assert_eq!(Book::load(&path), Ok(Book::default()));
        let mut b = Book::default();
        b.set(&Scope::Machine, Choice::Here, Some(100), true, 10);
        b.set(
            &Scope::Dir("/w/a".into()),
            Choice::Selected {
                machines: vec![pick("aa", "office-mac")],
                here: false,
            },
            Some(50),
            false,
            10,
        );
        b.set(&Scope::Dir("/w/b".into()), Choice::Here, None, false, 10);
        assert_eq!(b.next_end(), Some(50));
        b.save(&path).unwrap();
        assert_eq!(Book::load(&path).as_ref(), Ok(&b));
        let ended = b.expire(60);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].0, Scope::Dir("/w/a".into()));
        assert_eq!(b.next_end(), Some(100));
        let ended = b.expire(100);
        assert_eq!(ended[0].0, Scope::Machine);
        assert_eq!(b.dirs.len(), 1);
        std::fs::write(&path, "{nope").unwrap();
        assert!(Book::load(&path).is_err());
    }
}
