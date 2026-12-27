//! The placement rules in force in the daemon ([`super::rule::Book`]), the units waiting
//! for a machine a rule chose, and the alerts the user gets about them: each once per cause
//! per rule, shown by the menu bar item when it runs, else by the daemon itself
//! ([`crate::sys::notify`]).

use super::Rules;
use super::rule::{self, Book, Choice, Pick, Rule, Scope};
use crate::daemon::slots::Waker;
use crate::daemon::state::State;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long an alert waits for the menu bar item to claim it before the daemon shows it.
pub const CLAIM_WAIT: Duration = Duration::from_secs(6);
/// How long an alert is listed in the status.
const ALERT_KEPT: Duration = Duration::from_secs(120);
/// The most recent workspaces the status lists.
pub const WORKSPACES: usize = 8;
/// How often the rules are checked for an end.
pub const TICK: Duration = Duration::from_secs(1);

/// Why a unit waits for a chosen machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Cause {
    /// Every chosen machine that could take it is busy: ordinary queueing.
    Busy,
    /// No chosen machine is connected.
    Offline,
    /// Every chosen machine has left the farm.
    Gone,
    /// The chosen machines lack its toolchain; `syncing`: mmrc is installing it there.
    Toolchain { syncing: bool },
    /// The chosen machines run an mmrc this one can't work with.
    Refused,
    /// The chosen machines can't take a unit of its kind (another host, link identity).
    CantCross,
    /// This machine sends no work out: the farm's send switch is off here.
    SendOff,
}

/// Whether `machines` (a name, or a list of them) is more than one.
fn several(machines: &str) -> bool {
    machines.contains(", ") || machines.contains(" and ") || machines == "the chosen machines"
}

impl Cause {
    /// Whether the user is told: not for ordinary queueing.
    pub fn alerts(&self) -> bool {
        !matches!(self, Cause::Busy)
    }

    /// What holds it up, said of `machines` (a name, or several: `desktop, laptop`): `is
    /// offline`, `are offline`.
    pub fn said_of(&self, machines: &str) -> &'static str {
        let (one, all) = match self {
            Cause::Busy => ("is busy", "are busy"),
            Cause::Offline => ("is offline", "are offline"),
            Cause::Gone => ("has left the farm", "have left the farm"),
            Cause::Toolchain { syncing: true } => (
                "is installing this build's toolchain",
                "are installing this build's toolchain",
            ),
            Cause::Toolchain { syncing: false } => (
                "lacks this build's toolchain",
                "lack this build's toolchain",
            ),
            Cause::Refused => (
                "runs an mmrc this machine cannot work with",
                "run an mmrc this machine cannot work with",
            ),
            Cause::CantCross => (
                "cannot take this kind of unit",
                "cannot take this kind of unit",
            ),
            Cause::SendOff => (
                "gets nothing, as sending work is switched off here",
                "get nothing, as sending work is switched off here",
            ),
        };
        if several(machines) { all } else { one }
    }

    /// The same with a pronoun for the machines: `it is offline`, `they are offline`.
    pub fn said_of_it(&self, machines: &str) -> String {
        let who = if several(machines) { "they" } else { "it" };
        format!("{who} {}", self.said_of(machines))
    }

    /// How to get going again.
    pub fn fix(&self) -> &'static str {
        match self {
            Cause::Busy | Cause::Toolchain { syncing: true } => "it starts when there is room",
            Cause::Offline => "wake it or check its network",
            Cause::Gone => "choose another machine",
            Cause::Toolchain { syncing: false } => "install the toolchain there (rustup)",
            Cause::Refused => "upgrade mmrc on both (mmrc farm upgrade)",
            Cause::CantCross => "add a machine of this kind to the rule",
            Cause::SendOff => "turn it on (mmrc farm send local on)",
        }
    }

    /// A short key for "once per cause".
    fn key(&self) -> &'static str {
        match self {
            Cause::Busy => "busy",
            Cause::Offline => "offline",
            Cause::Gone => "gone",
            Cause::Toolchain { .. } => "toolchain",
            Cause::Refused => "refused",
            Cause::CantCross => "cross",
            Cause::SendOff => "send off",
        }
    }
}

/// A notification for the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub id: u64,
    pub title: String,
    pub body: String,
    /// When, in unix seconds.
    pub unix: u64,
    /// Units wait: the menu bar item offers to compile them here or turn the rule off.
    pub waiting: bool,
}

/// A rule as the status shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleView {
    pub scope: Scope,
    pub rule: Rule,
    /// In words: `office-mac only`.
    pub what: String,
    /// Its machines no longer in the farm.
    pub gone: Vec<String>,
    /// When it ends, in local time (`16:40`), if it does.
    pub until_text: Option<String>,
}

/// A unit waiting for a chosen machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitView {
    pub krate: String,
    /// Its build's checkout.
    pub dir: PathBuf,
    /// The rule it waits under, by its id.
    pub rule: Option<u64>,
    /// The machines it waits for.
    pub machines: String,
    pub cause: Cause,
    pub secs: u64,
}

/// Placement as `status` shows it: the rules, what waits, what stays here, and what the
/// menu needs to offer rules.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub machine: Option<RuleView>,
    pub dirs: Vec<RuleView>,
    pub waiting: Vec<WaitView>,
    /// Units that ran here under a rule that keeps this machine free, because they can't
    /// leave it: each reason and its count.
    pub stayed: Vec<(String, u64)>,
    /// This machine's serving is held by a rule.
    pub serving_held: bool,
    /// When that rule ends, in unix seconds, if it does.
    pub serving_until: Option<u64>,
    /// The send switch is off: nothing goes out (`mmrc farm send local off`).
    pub send_off: bool,
    /// Recent alerts, newest last.
    pub alerts: Vec<Alert>,
    /// Workspaces built here lately, the most recent first.
    pub workspaces: Vec<PathBuf>,
    /// The farm's other machines, by member id and current name.
    pub members: Vec<Pick>,
    /// The folder whose builds go first here, and when that ends, in local time.
    pub first: Option<(rule::First, Option<String>)>,
    /// Why the rules' file can't be read (the rules are then none).
    pub error: Option<String>,
    /// The config's placement (`local_compiles`, `send_to`), if not the default.
    pub config: Option<String>,
    /// The daemon's clock, unix seconds.
    pub now: u64,
}

impl Report {
    /// Whether any rule is in force.
    pub fn any_rule(&self) -> bool {
        self.machine.is_some() || !self.dirs.is_empty()
    }
}

/// A waiting unit as kept.
#[derive(Debug)]
struct Waiting {
    krate: String,
    dir: PathBuf,
    rule: Option<u64>,
    /// The cargo it is part of.
    cargo_pid: u32,
    machines: String,
    cause: Cause,
    since: SystemTime,
    waker: Waker,
}

/// The running cargo `cargo_pid` with its start time, which tell it from a later process of
/// the same pid: `None` if it is gone or not known (pid 0).
fn build_id(cargo_pid: u32) -> Option<(u32, u64)> {
    let pid = crate::sys::Pid::try_from(cargo_pid)
        .ok()
        .filter(|p| *p > 1)?;
    Some((cargo_pid, crate::daemon::procwatch::start_time(pid)?))
}

/// The most builds a release keeps let through; past it the set starts over.
const MAX_RELEASED_BUILDS: usize = 1024;

/// What a daemon that follows this one (an upgrade, a restart) has to know, beside the rules.
const SEEN_FILE: &str = "placement-seen.json";

/// What [`SEEN_FILE`] holds.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Seen {
    /// [`Live::released_builds`].
    released: HashSet<(u32, u64)>,
    /// [`Live::told`].
    told: HashSet<(u64, String)>,
}

/// The rules in force and what goes with them.
#[derive(Debug)]
pub struct Live {
    path: PathBuf,
    /// Its [`SEEN_FILE`]; held while it is written.
    seen: Mutex<PathBuf>,
    book: Mutex<Book>,
    error: Mutex<Option<String>>,
    /// Bumped at every change of the rules.
    generation: AtomicU64,
    /// Bumped by [`Live::release`].
    released: AtomicU64,
    /// The builds a release let compile here, by their cargo's pid and start time: their
    /// later units don't wait either, until the rules change.
    released_builds: Mutex<HashSet<(u32, u64)>>,
    waiting: Mutex<BTreeMap<u64, Waiting>>,
    next_wait: AtomicU64,
    /// (rule id, cause) pairs told already.
    told: Mutex<HashSet<(u64, String)>>,
    /// Recent alerts, and whether each was shown or claimed.
    alerts: Mutex<VecDeque<(Alert, bool)>>,
    next_alert: AtomicU64,
    stayed: Mutex<BTreeMap<String, u64>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Live {
    /// The rules kept in state dir `dir`.
    pub fn open(dir: &Path) -> Live {
        let path = dir.join(rule::FILE);
        let (book, error) = match Book::load(&path) {
            Ok(b) => (b, None),
            Err(e) => {
                tracing::warn!("placement rules: {e}: none in force");
                (Book::default(), Some(e))
            }
        };
        // Lost or unreadable, it costs a second notice or a second release.
        let seen_file = dir.join(SEEN_FILE);
        let mut seen: Seen = (std::fs::read(&seen_file).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        seen.released.retain(|b| build_id(b.0) == Some(*b));
        Live {
            path,
            seen: Mutex::new(seen_file),
            book: Mutex::new(book),
            error: Mutex::new(error),
            generation: AtomicU64::new(0),
            released: AtomicU64::new(0),
            released_builds: Mutex::new(seen.released),
            waiting: Mutex::new(BTreeMap::new()),
            next_wait: AtomicU64::new(1),
            told: Mutex::new(seen.told),
            alerts: Mutex::new(VecDeque::new()),
            next_alert: AtomicU64::new(1),
            stayed: Mutex::new(BTreeMap::new()),
        }
    }

    /// The rules' clock, unix seconds. A test-hooks build reads it from the file
    /// `MMRC_TEST_CLOCK_FILE` names, when set.
    pub fn now() -> u64 {
        #[cfg(feature = "test-hooks")]
        if let Some(f) = std::env::var_os("MMRC_TEST_CLOCK_FILE")
            && let Some(t) = std::fs::read_to_string(f)
                .ok()
                .and_then(|s| s.trim().parse().ok())
        {
            return t;
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    pub fn book(&self) -> Book {
        lock(&self.book).clone()
    }

    /// Changes so far: a waiting unit that saw another looks at the rules again.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Releases so far ([`Live::release`]).
    pub fn released(&self) -> u64 {
        self.released.load(Ordering::SeqCst)
    }

    /// Change the rules with `f` and save them; the waiting units look again. A release ends
    /// when a rule changed, not when only the folder that goes first did. With what `f`
    /// gave, `Err` if they could not be saved (they are in force all the same).
    pub fn change<T>(&self, f: impl FnOnce(&mut Book, u64) -> T) -> (T, Result<(), String>) {
        let mut b = lock(&self.book);
        let before = (b.machine.clone(), b.dirs.clone());
        let out = f(&mut b, Live::now());
        let changed = before != (b.machine.clone(), b.dirs.clone());
        let saved = b
            .save(&self.path)
            .map_err(|e| format!("saving the rules: {e}"));
        drop(b);
        if let Err(e) = &saved {
            tracing::warn!("placement: {e}");
        }
        *lock(&self.error) = None;
        if changed {
            lock(&self.stayed).clear();
            lock(&self.released_builds).clear();
            self.save_seen();
        }
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.wake();
        (out, saved)
    }

    /// Write [`SEEN_FILE`], without what rules no longer there were told for.
    fn save_seen(&self) {
        let path = lock(&self.seen);
        let ids: HashSet<u64> = {
            let b = lock(&self.book);
            let dirs = b.dirs.iter().map(|d| d.rule.id);
            b.machine.iter().map(|r| r.id).chain(dirs).collect()
        };
        let mut told = lock(&self.told).clone();
        told.retain(|(rule, _)| ids.contains(rule));
        let released = lock(&self.released_builds).clone();
        let saved = serde_json::to_vec(&Seen { released, told })
            .map_err(std::io::Error::other)
            .and_then(|b| crate::daemon::ingest::write_atomic(&path, &b, 0o644));
        if let Err(e) = saved {
            tracing::debug!("placement: {}: {e}", path.display());
        }
    }

    /// Let the units waiting now compile here, and the later units of their builds until
    /// the rules change (also under a daemon that follows this one).
    pub fn release(&self) -> usize {
        self.released.fetch_add(1, Ordering::SeqCst);
        let n = {
            let waiting = lock(&self.waiting);
            let mut builds = lock(&self.released_builds);
            if builds.len() > MAX_RELEASED_BUILDS {
                builds.clear();
            }
            builds.extend(waiting.values().filter_map(|w| build_id(w.cargo_pid)));
            waiting.len()
        };
        self.save_seen();
        self.wake();
        n
    }

    /// Whether a release let the build of cargo `cargo_pid` compile here.
    pub fn build_released(&self, cargo_pid: u32) -> bool {
        build_id(cargo_pid).is_some_and(|b| lock(&self.released_builds).contains(&b))
    }

    /// Wake every waiting unit to look again.
    pub fn wake(&self) {
        for w in lock(&self.waiting).values() {
            w.waker.wake();
        }
    }

    /// The rule for a request in `dirs` (canonical), with its scope.
    pub fn rule_for(&self, dirs: &[PathBuf]) -> Option<(Scope, Rule)> {
        let b = lock(&self.book);
        b.for_dirs(dirs).map(|(s, r)| (s, r.clone()))
    }

    /// The folder whose builds go first here, if one is set and its time is not up.
    pub fn first_dir(&self) -> Option<PathBuf> {
        let b = lock(&self.book);
        let f = b.first.as_ref()?;
        let ended = f.until.is_some_and(|t| t <= Live::now());
        (!ended).then(|| f.dir.clone())
    }

    /// Whether any directory has a rule.
    pub fn has_dir_rules(&self) -> bool {
        !lock(&self.book).dirs.is_empty()
    }

    /// This machine's serving is held by its machine-wide rule: until when, if it ends.
    pub fn holds_serving(&self) -> Option<Option<u64>> {
        let b = lock(&self.book);
        let r = b.machine.as_ref()?;
        (r.keeps_here_free() && !r.keep_serving && !r.ended(Live::now())).then_some(r.until)
    }

    /// A unit of `krate` in `dir` starts waiting for `machines`, as rule `rule` says: its id.
    pub fn wait_start(
        &self,
        krate: &str,
        dir: &Path,
        rule: Option<u64>,
        machines: &str,
        cargo_pid: u32,
        waker: Waker,
    ) -> u64 {
        let id = self.next_wait.fetch_add(1, Ordering::Relaxed);
        lock(&self.waiting).insert(
            id,
            Waiting {
                krate: krate.into(),
                dir: dir.into(),
                rule,
                cargo_pid,
                machines: machines.into(),
                cause: Cause::Busy,
                since: SystemTime::now(),
                waker,
            },
        );
        id
    }

    /// Waiting unit `id` waits for `cause` now.
    pub fn wait_cause(&self, id: u64, cause: &Cause) {
        if let Some(w) = lock(&self.waiting).get_mut(&id) {
            w.cause = cause.clone();
        }
    }

    /// Waiting unit `id` is done waiting.
    pub fn wait_end(&self, id: u64) {
        lock(&self.waiting).remove(&id);
    }

    /// How many units wait now.
    pub fn waiting(&self) -> usize {
        lock(&self.waiting).len()
    }

    /// A unit ran here under a rule that keeps this machine free, as it can't leave:
    /// `reason`.
    pub fn stayed(&self, reason: &str) {
        *lock(&self.stayed).entry(reason.to_string()).or_default() += 1;
    }

    /// Whether `cause` under rule `rule` is told for the first time (then it is told).
    pub fn first_time(&self, rule: u64, cause: &str) -> bool {
        let first = lock(&self.told).insert((rule, cause.to_string()));
        if first {
            self.save_seen();
        }
        first
    }

    /// Tell the user `title`: `body`, once per `cause` under rule `rule`; `waiting`: units
    /// wait, so the way out is offered.
    pub fn alert(&self, rule: u64, cause: &str, title: String, body: String, waiting: bool) {
        if !self.first_time(rule, cause) {
            return;
        }
        let a = Alert {
            id: self.next_alert.fetch_add(1, Ordering::Relaxed),
            title,
            body,
            unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            waiting,
        };
        tracing::info!("placement: {}: {}", a.title, a.body);
        let mut q = lock(&self.alerts);
        q.push_back((a, false));
        while q.len() > 16 {
            q.pop_front();
        }
    }

    /// Alert `cause` for units waiting under `rule` for `machines`.
    pub fn alert_waiting(&self, rule: u64, machines: &str, cause: &Cause) {
        if !cause.alerts() {
            return;
        }
        self.alert(
            rule,
            cause.key(),
            "Compiles are waiting".into(),
            format!(
                "{machines} {}: {}. Compile them here, or turn the rule off.",
                cause.said_of(machines),
                cause.fix()
            ),
            true,
        );
    }

    /// The menu bar item shows the alerts `ids`: those not shown yet are its to show.
    pub fn claim(&self, ids: &[u64]) -> Vec<u64> {
        let mut q = lock(&self.alerts);
        let mut got = Vec::new();
        for (a, shown) in q.iter_mut() {
            if ids.contains(&a.id) && !*shown {
                *shown = true;
                got.push(a.id);
            }
        }
        got
    }

    /// The alerts no menu bar item claimed within [`CLAIM_WAIT`]: now the daemon's to show.
    pub fn unclaimed(&self) -> Vec<Alert> {
        let now = SystemTime::now();
        let mut q = lock(&self.alerts);
        let mut out = Vec::new();
        for (a, shown) in q.iter_mut() {
            let at = UNIX_EPOCH + Duration::from_secs(a.unix);
            if !*shown && now.duration_since(at).unwrap_or_default() >= CLAIM_WAIT {
                *shown = true;
                out.push(a.clone());
            }
        }
        out
    }

    /// End the rules whose time is up: each is said once, and the units waiting look again.
    /// Also says once when every machine of a rule has left the farm.
    pub fn tick(&self, name_of: &dyn Fn(&str) -> Option<String>, here: &str) {
        let now = Live::now();
        let due = lock(&self.book).next_end().is_some_and(|t| t <= now);
        if due {
            let (ended, _) = self.change(|b, now| b.expire(now));
            self.ended(&ended, name_of, here);
        }
        let b = self.book();
        let rules = b
            .machine
            .iter()
            .map(|r| (Scope::Machine, r))
            .chain(b.dirs.iter().map(|d| (Scope::Dir(d.dir.clone()), &d.rule)));
        for (scope, r) in rules {
            let machines = r.machines();
            if !machines.is_empty() && r.gone(name_of).len() == machines.len() {
                self.alert(
                    r.id,
                    "all_gone",
                    "Chosen machines left the farm".into(),
                    format!(
                        "{} {}: every machine it chose has left the farm. Choose others, or \
                         turn it off.",
                        scope_text(&scope),
                        r.what(here, name_of)
                    ),
                    false,
                );
            }
        }
    }

    fn ended(&self, ended: &[(Scope, Rule)], name_of: &dyn Fn(&str) -> Option<String>, here: &str) {
        for (scope, r) in ended {
            let serving = if matches!(scope, Scope::Machine) && r.keeps_here_free() {
                " Serving other machines resumes."
            } else {
                ""
            };
            self.alert(
                r.id,
                "ended",
                "Placement rule ended".into(),
                format!(
                    "{} {} is over: compiles go anywhere again.{serving}",
                    scope_text(scope),
                    r.what(here, name_of)
                ),
                false,
            );
        }
    }

    /// Placement as `status` shows it.
    pub fn report(&self, state: &State) -> Report {
        let names = member_names(state);
        let name_of = |id: &str| names.get(id).cloned();
        let here = super::this_machine();
        let now = Live::now();
        let offset = |t: u64| rule::offset_at(t);
        let view = |scope: Scope, r: &Rule| RuleView {
            what: r.what(here, &name_of),
            gone: r.gone(&name_of),
            until_text: r.until.map(|u| rule::when(u, now, &offset)),
            scope,
            rule: r.clone(),
        };
        let b = self.book();
        let waiting = lock(&self.waiting)
            .values()
            .map(|w| WaitView {
                krate: w.krate.clone(),
                dir: w.dir.clone(),
                rule: w.rule,
                machines: w.machines.clone(),
                cause: w.cause.clone(),
                secs: w.since.elapsed().map_or(0, |d| d.as_secs()),
            })
            .collect();
        let alert_since = SystemTime::now() - ALERT_KEPT;
        let alerts = lock(&self.alerts)
            .iter()
            .filter(|(a, _)| UNIX_EPOCH + Duration::from_secs(a.unix) >= alert_since)
            .map(|(a, _)| a.clone())
            .collect();
        let mut members: Vec<Pick> = names
            .iter()
            .map(|(id, name)| Pick {
                id: id.clone(),
                name: name.clone(),
            })
            .collect();
        members.sort_by_key(|m| m.name.to_lowercase());
        Report {
            machine: b.machine.as_ref().map(|r| view(Scope::Machine, r)),
            dirs: (b.dirs.iter())
                .map(|d| view(Scope::Dir(d.dir.clone()), &d.rule))
                .collect(),
            first: b.first.as_ref().map(|f| {
                let until = f.until.map(|u| rule::when(u, now, &offset));
                (f.clone(), until)
            }),
            waiting,
            stayed: lock(&self.stayed)
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
            serving_held: self.holds_serving().is_some(),
            serving_until: self.holds_serving().flatten(),
            send_off: !state.farm.switches.on(crate::farm::switches::Which::Send),
            alerts,
            workspaces: workspaces(state),
            members,
            error: lock(&self.error).clone(),
            config: {
                let cfg = state.cfg();
                Rules::for_request(cfg.local_compiles(), cfg.send_to(), &[])
                    .0
                    .describe()
            },
            now,
        }
    }

    /// The placement of a request with environment `env` in `dirs`: its build's variables,
    /// else its directory's or this machine's rule, else the config.
    pub fn rules_for(
        &self,
        state: &State,
        env: &[(String, String)],
        dirs: &[PathBuf],
    ) -> (Rules, Option<String>) {
        let cfg = state.cfg();
        let rule = self.rule_for(dirs).map(|(_, r)| {
            let names = member_names(state);
            r.rules(&|id| names.get(id).cloned())
        });
        Rules::resolve(cfg.local_compiles(), cfg.send_to(), rule, env)
    }
}

/// `This machine's rule` or `The rule for <dir>`.
fn scope_text(scope: &Scope) -> String {
    match scope {
        Scope::Machine => "The rule".into(),
        Scope::Dir(d) => format!("The rule for {}", d.display()),
    }
}

/// The farm's other members: member id (key, in hex) to the name this machine shows.
pub fn member_names(state: &State) -> BTreeMap<String, String> {
    let me = state.membership.key();
    state
        .membership
        .members()
        .into_iter()
        .filter(|m| m.key != me)
        .filter_map(|m| {
            let name = state.membership.name_of(&m.key)?;
            Some((crate::net::identity::hex(&m.key), name))
        })
        .collect()
}

/// The checkouts built here lately, the most recent first (at most [`WORKSPACES`]).
pub fn workspaces(state: &State) -> Vec<PathBuf> {
    let mut all: Vec<(SystemTime, PathBuf)> = state
        .targets
        .list()
        .into_iter()
        .flat_map(|t| t.checkouts.into_iter().map(|c| (c.last_used, c.path)))
        .collect();
    all.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out: Vec<PathBuf> = Vec::new();
    for (_, p) in all {
        if !out.contains(&p) {
            out.push(p);
        }
        if out.len() == WORKSPACES {
            break;
        }
    }
    out
}

/// What [`Choice`] a set of picks and `here` make: this machine only without picks.
pub fn choice(machines: Vec<Pick>, here: bool) -> Choice {
    if machines.is_empty() {
        Choice::Here
    } else {
        Choice::Selected { machines, here }
    }
}

/// Where a request builds, canonical: its working dir `cwd`, its `target` dir, its checkout
/// `src`, and the checkouts recorded for its target dir (a registry crate's request names
/// none of its own).
pub fn dirs_of(
    state: &State,
    cwd: &Path,
    target: Option<&Path>,
    src: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = vec![rule::canonical(cwd, cwd)];
    out.extend(target.map(|t| rule::canonical(t, cwd)));
    out.extend(src.map(|s| rule::canonical(s, cwd)));
    if let Some(t) = target {
        let recorded = state.targets.list().into_iter().find(|r| r.dir == t);
        out.extend(
            recorded
                .into_iter()
                .flat_map(|r| r.checkouts)
                .map(|c| rule::canonical(&c.path, cwd)),
        );
    }
    out.dedup();
    out
}

/// End the rules whose time is up, and show the alerts no menu bar item claimed.
pub fn tick(state: &State) {
    let names = member_names(state);
    let live = &state.placement;
    let generation = live.generation();
    // Once it hands over, the next daemon ends them and keeps their file: this one's copy may
    // lack a rule set there since.
    if !state.handoff.handing() {
        live.tick(&|id| names.get(id).cloned(), super::this_machine());
    }
    if live.generation() != generation {
        state.peers.wake_waiting();
        crate::daemon::lead::first_dir_changed(state);
    }
    let unclaimed = live.unclaimed();
    if unclaimed.is_empty() || !state.cfg().notices_on() {
        return;
    }
    for a in unclaimed {
        if let Err(e) = crate::sys::notify(&a.title, &a.body) {
            tracing::debug!("placement: no notification shown: {e}");
        }
    }
}

/// This machine's placement rule and its waiting units in a line, for its farm summary
/// (`office-mac only until 16:40 · 3 waiting: office-mac is offline`), and the folder whose
/// builds go first (`app first`); `None`: nothing of these.
pub fn summary_line(state: &State) -> Option<String> {
    let live = &state.placement;
    let b = live.book();
    let mut parts = Vec::new();
    if let Some(r) = &b.machine {
        let names = member_names(state);
        let mut s = r.what(super::this_machine(), &|id| names.get(id).cloned());
        if let Some(u) = r.until {
            s.push_str(&format!(
                " until {}",
                rule::when(u, Live::now(), &rule::offset_at)
            ));
        }
        parts.push(s);
    } else if !b.dirs.is_empty() {
        let n = b.dirs.len();
        parts.push(format!("{n} folder rule{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(d) = live.first_dir() {
        let name = d.file_name().unwrap_or(d.as_os_str()).to_string_lossy();
        parts.push(format!("{name} first"));
    }
    let w = lock(&live.waiting);
    if !w.is_empty() {
        let cause = w
            .values()
            .find(|w| w.cause.alerts())
            .map(|w| format!(": {} {}", w.machines, w.cause.said_of(&w.machines)));
        parts.push(format!("{} waiting{}", w.len(), cause.unwrap_or_default()));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::slots::Admission;

    /// A release lets the units waiting now through and the later units of their builds,
    /// until the rules change; other builds still wait.
    #[test]
    fn a_release_lets_the_rest_of_its_builds_through() {
        let d = tempfile::tempdir().unwrap();
        let live = Live::open(d.path());
        let adm = Admission::new(1, 0, None);
        let t = adm.parked_ticket(0, true);
        let me = std::process::id();
        live.wait_start("a", Path::new("/w"), None, "office-mac", me, t.waker());
        live.wait_start("b", Path::new("/w"), None, "office-mac", 0, t.waker());
        assert!(!live.build_released(me));
        assert_eq!(live.release(), 2);
        assert!(live.build_released(me));
        assert!(
            !live.build_released(0),
            "a build not known is not let through"
        );
        // Another process that had the same pid.
        let (pid, start) = build_id(me).unwrap();
        *lock(&live.released_builds) = HashSet::from([(pid, start + 1)]);
        assert!(!live.build_released(me));
        assert_eq!(live.release(), 2);
        assert!(live.build_released(me));
        // The folder that goes first is no rule about where units compile.
        let first = rule::First {
            dir: "/w".into(),
            until: None,
        };
        let _ = live.change(|b, _| b.first = Some(first));
        assert!(live.build_released(me));
        let _ = live.change(|b, now| b.set(&Scope::Machine, Choice::Here, None, false, now));
        assert!(!live.build_released(me));
    }

    /// The daemon that follows (an upgrade in the middle of a build) knows which builds were
    /// released and what the user was told; a build that ended, and a rule that is gone, are
    /// forgotten.
    #[test]
    fn a_release_outlives_its_daemon() {
        let d = tempfile::tempdir().unwrap();
        let live = Live::open(d.path());
        let adm = Admission::new(1, 0, None);
        let t = adm.parked_ticket(0, true);
        let me = std::process::id();
        let (rule, _) = live.change(|b, now| {
            b.set(&Scope::Machine, Choice::Here, None, false, now);
            b.machine.as_ref().unwrap().id
        });
        live.wait_start(
            "a",
            Path::new("/w"),
            Some(rule),
            "office-mac",
            me,
            t.waker(),
        );
        assert!(live.first_time(rule, "offline"));
        assert!(live.first_time(rule + 1, "offline"), "a rule not there");
        assert_eq!(live.release(), 1);
        let (pid, start) = build_id(me).unwrap();
        lock(&live.released_builds).insert((pid, start + 1));
        live.save_seen();

        let next = Live::open(d.path());
        assert!(next.build_released(me));
        assert_eq!(lock(&next.released_builds).len(), 1, "one that ended");
        assert!(!next.first_time(rule, "offline"));
        assert!(next.first_time(rule + 1, "offline"));
        // A changed rule ends a release for the next daemon too.
        let _ = next.change(|b, _| b.machine = None);
        assert!(!Live::open(d.path()).build_released(me));
    }

    /// A daemon that hands over writes no rules any more: the next one may have been given a
    /// longer rule before the one both know of ends.
    #[test]
    fn a_daemon_handing_over_leaves_the_rules_to_the_next() {
        let d = tempfile::tempdir().unwrap();
        let paths = crate::test_util::state_paths(d.path());
        std::fs::create_dir_all(&paths.dir).unwrap();
        let cfg = crate::config::Config {
            notices: Some(crate::config::Notices::Off),
            ..Default::default()
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let old = State::new(&paths, cfg, opts);
        let set = |live: &Live, until: Option<u64>| {
            let _ = live.change(|b, now| b.set(&Scope::Machine, Choice::Here, until, false, now));
        };
        set(&old.placement, Some(1));
        assert!(old.handoff.begin(&old));
        let next = Live::open(&paths.dir);
        set(&next, None);
        tick(&old);
        let kept = Live::open(&paths.dir).book().machine;
        assert_eq!(kept.map(|r| r.until), Some(None));
        // The handover came to nothing: it ends its rules again.
        old.handoff.abandon();
        tick(&old);
        assert!(old.placement.book().machine.is_none());
    }

    /// Two machines "are" offline, one "is".
    #[test]
    fn an_alert_agrees_with_its_machines() {
        let d = tempfile::tempdir().unwrap();
        let live = Live::open(d.path());
        live.alert_waiting(1, "desktop, laptop", &Cause::Offline);
        live.alert_waiting(2, "desktop", &Cause::Gone);
        let said: Vec<String> = (lock(&live.alerts).iter())
            .map(|(a, _)| a.body.clone())
            .collect();
        assert!(
            said[0].starts_with("desktop, laptop are offline"),
            "{said:?}"
        );
        assert!(said[1].starts_with("desktop has left"), "{said:?}");
    }
}
