//! Whole cargo commands on an idle machine of the farm. While compiles wait for a slot here, a
//! `cargo check` or `clippy`, and where the user says so the tests, go to a machine of the same
//! platform that has room, by [`crate::remote::run`]: the units no other machine can compile for
//! this one (build scripts, tests that name their directory, incremental ones) then don't wait
//! here either, nor do the tests themselves.
//!
//! What goes is the user's call ([`Mode`]), per directory, kept in the state dir
//! ([`crate::choices`]). The daemon says where ([`room`]); [`Notes`] remembers which commands
//! did not do there what they do here, and those stay.

use crate::choices::Choice;
use crate::daemon::slots::Use;
use crate::daemon::state::State;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Which commands go to another machine while this one is busy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// None.
    Off,
    /// `cargo check` and `cargo clippy`: they only compile.
    #[default]
    Checks,
    /// Those, `cargo test` and `cargo nextest run`: for tests that need nothing of this machine.
    Tests,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Checks => "checks",
            Mode::Tests => "tests",
        }
    }

    /// Whether commands of `kind` go.
    pub fn sends(self, kind: Kind) -> bool {
        match kind {
            Kind::Check => self != Mode::Off,
            Kind::Tests => self == Mode::Tests,
        }
    }
}

impl Choice for Mode {
    const FILE: &'static str = "offload.json";
    const ENV: &'static str = "MMRC_OFFLOAD";
    const NAME: &'static str = "offload";

    /// `off`, `checks` or `tests`.
    fn parse(s: &str) -> Result<Mode, String> {
        match s.trim() {
            "off" => Ok(Mode::Off),
            "checks" => Ok(Mode::Checks),
            "tests" => Ok(Mode::Tests),
            _ => Err(format!("{s:?}: give tests, checks, off or default")),
        }
    }

    fn explain(&self) -> String {
        match self {
            Mode::Off => "every command runs here",
            Mode::Checks => {
                "while compiles wait for a slot here, cargo check and clippy run on an idle \
                 machine of the farm; tests run here"
            }
            Mode::Tests => {
                "while compiles wait for a slot here, cargo check, clippy, test and nextest run \
                 on an idle machine of the farm"
            }
        }
        .into()
    }

    fn more(dir: &Path) -> String {
        Notes::load(dir).shown(now())
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Check,
    Tests,
}

// ---- Where to ----

/// A command that could run elsewhere, as `mmrc` asks its daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wish {
    /// The copy it would run in, as [`crate::remote::proto::RunSpec::roots`] names it.
    pub copy: String,
    /// The host triple it is for.
    pub host: String,
    /// Where it runs here, for the placement rules.
    pub dirs: Vec<PathBuf>,
}

/// A command stays here while a compile would wait less than this.
const LEAST_WAIT: Duration = Duration::from_secs(10);

/// The compile one looks for a slot for.
const COMPILE_BYTES: u64 = 1 << 30;

/// A machine takes a command with at least this much memory left for compiles.
const LEAST_MEMORY_MB: u64 = 2048;

/// The files of a checkout that go to a machine that has no copy yet, about.
const FIRST_BYTES: u64 = 100 << 20;

/// How long a machine is kept for a command that was told to go there and hasn't come.
const KEPT_FOR: Duration = Duration::from_secs(30);

/// The commands of this machine that run elsewhere, or are about to.
#[derive(Debug, Default)]
pub struct Sent(Mutex<Inner>);

#[derive(Debug, Default)]
struct Inner {
    next: u64,
    commands: HashMap<u64, One>,
    /// When a copy was last used on a machine.
    used: HashMap<(String, String), Instant>,
}

/// A machine that has room for a command.
#[derive(Clone, Debug)]
struct Free {
    machine: String,
    /// Its free slots, and all it has.
    free: u32,
    slots: u32,
    /// How long [`FIRST_BYTES`] take to get there.
    moving: Duration,
}

#[derive(Debug)]
struct One {
    machine: String,
    copy: String,
    /// `Some`: it is only on its way, and counts until then.
    until: Option<Instant>,
}

/// A command that runs on another machine; it no longer does when dropped.
pub struct Running<'a> {
    sent: &'a Sent,
    id: u64,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.sent.lock().commands.remove(&self.id);
    }
}

impl Sent {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A command starts on `machine`, in the copy `copy`.
    pub fn begin(&self, machine: &str, copy: &str) -> Running<'_> {
        let mut g = self.lock();
        g.come(machine);
        g.used
            .insert((copy.to_string(), machine.to_string()), Instant::now());
        let id = g.add(machine, copy, None);
        Running { sent: self, id }
    }

    /// A command `machine` was kept for doesn't go there.
    pub fn give_back(&self, machine: &str) {
        self.lock().come(machine);
    }

    /// The best of `free` for the copy `copy`, kept for it: one that has the copy, else of
    /// those the files are at soonest the one with the largest share of its slots free. A
    /// machine gets one command per four slots at once, and of one copy no more than it keeps
    /// versions of.
    fn keep(&self, copy: &str, free: &[Free], now: Instant) -> Option<String> {
        let mut g = self.lock();
        g.commands.retain(|_, c| c.until.is_none_or(|t| now < t));
        let used = |m: &str| g.used.get(&(copy.to_string(), m.to_string())).copied();
        let count = |m: &str, only: Option<&str>| {
            let on = g.commands.values().filter(|c| c.machine == m);
            on.filter(|c| only.is_none_or(|o| c.copy == o)).count()
        };
        let takes = |f: &&Free| {
            count(&f.machine, None) < (f.slots as usize / 4).max(1)
                && count(&f.machine, Some(copy)) < crate::remote::run::TREES
        };
        let soonest = free.iter().filter(takes).map(|f| f.moving).min()?;
        let near = |f: &Free| f.moving <= soonest * 2 + Duration::from_secs(2);
        let best = (free.iter().filter(takes))
            .max_by_key(|f| (used(&f.machine), near(f), f.free * 1000 / f.slots.max(1)))?;
        let machine = best.machine.clone();
        g.add(&machine, copy, Some(now + KEPT_FOR));
        Some(machine)
    }
}

impl Inner {
    /// One of the commands on their way to `machine` is no longer.
    fn come(&mut self, machine: &str) {
        let id = (self.commands.iter())
            .find(|(_, c)| c.machine == machine && c.until.is_some())
            .map(|(id, _)| *id);
        if let Some(id) = id {
            self.commands.remove(&id);
        }
    }

    fn add(&mut self, machine: &str, copy: &str, until: Option<Instant>) -> u64 {
        self.next += 1;
        let one = One {
            machine: machine.to_string(),
            copy: copy.to_string(),
            until,
        };
        self.commands.insert(self.next, one);
        self.next
    }
}

/// The machine `wish` runs on now; `None`: here. Only while compiles wait here that no slot is
/// free for, on a connected machine that has none waiting and a third of its slots free.
pub fn room(state: &State, wish: &Wish) -> Option<String> {
    if !state.peers.sending() {
        return None;
    }
    let adm = &state.admission;
    let waits = adm.waiting_local() > 0
        && !adm.can_start_now(COMPILE_BYTES, Use::Compile)
        && (adm.queue_wait(None, None, Use::Compile)).is_some_and(|w| w >= LEAST_WAIT);
    let anyway = state.opts.hooks.always_offloads();
    if !waits && !anyway {
        return None;
    }
    // Where its compiles go is the user's choice then.
    let (rules, bad) = state.placement.rules_for(state, &[], &wish.dirs);
    if !rules.is_default() || bad.is_some() {
        return None;
    }
    let free: Vec<Free> = (state.peers.connected().iter())
        .filter_map(|h| {
            let w = h.welcome();
            let (l, _) = h.load()?;
            let idle = !l.metered
                && l.queued == 0
                && l.free >= (l.slots_total.div_ceil(3)).max(2)
                && l.mem_headroom_mb >= LEAST_MEMORY_MB;
            let fits = w.takes_commands && w.host_triple == wish.host && (idle || anyway);
            fits.then(|| Free {
                machine: h.host().to_string(),
                free: l.free,
                slots: l.slots_total,
                moving: h.pull_time(FIRST_BYTES),
            })
        })
        .collect();
    state.offloaded.keep(&wish.copy, &free, Instant::now())
}

// ---- What stays ----

/// The file of the [`Notes`], in the state dir.
const NOTES: &str = "offload-notes.json";

const DAY: u64 = 24 * 3600;

/// How long a command stays here that failed elsewhere and not here.
const FAILED_FOR: u64 = DAY;

/// How long one stays here that changes files of the checkout.
const WRITES_FOR: u64 = 30 * DAY;

/// How long those of a checkout stay here that can't go as it is.
const UNFIT_FOR: u64 = 600;

/// A note says nothing any more once it is this old.
const FORGET: u64 = 30 * DAY;

/// What is known of a command, or of all checks or tests of a repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    /// It stays here until then (seconds since 1970).
    #[serde(default)]
    until: u64,
    /// How often in a row one failed elsewhere and not here.
    #[serde(default)]
    misses: u32,
    /// One that did not compile elsewhere did not compile here either.
    #[serde(default)]
    trusted: bool,
    /// When it was written.
    #[serde(default)]
    at: u64,
    /// What stays, and why.
    #[serde(default)]
    what: String,
    #[serde(default)]
    why: String,
}

/// What became of the commands that ran elsewhere, by a hash of each.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notes(BTreeMap<String, Note>);

/// A command as [`Notes`] knows it.
#[derive(Clone, Debug)]
pub struct Known {
    /// Itself.
    command: String,
    /// All of its kind in its repository.
    all: String,
    /// Both in words.
    named: [String; 2],
}

impl Known {
    /// Command `args` of `kind`, run in `dir` of repository `repo`, both of this machine.
    pub fn of(repo: &Path, kind: Kind, dir: &Path, args: &[std::ffi::OsString]) -> Known {
        let name = |parts: &[&[u8]]| {
            let mut h = blake3::Hasher::new();
            for p in parts {
                h.update(&(p.len() as u64).to_le_bytes()).update(p);
            }
            crate::hashcache::hex(h.finalize().as_bytes())[..24].to_string()
        };
        let words = args.iter().map(|a| a.to_string_lossy());
        let mut line = format!("cargo {}", words.collect::<Vec<_>>().join(" "));
        if let Some((at, _)) = line.char_indices().nth(80) {
            line.truncate(at);
            line.push('…');
        }
        let (kind, all): (&[u8], _) = match kind {
            Kind::Check => (b"check", "checks"),
            Kind::Tests => (b"tests", "tests"),
        };
        let named = [
            format!("{line} in {}", repo.join(dir).display()),
            format!("{all} in {}", repo.display()),
        ];
        let repo = repo.as_os_str().as_encoded_bytes();
        let mut parts: Vec<&[u8]> = vec![repo, kind, dir.as_os_str().as_encoded_bytes()];
        parts.extend(args.iter().map(|a| a.as_encoded_bytes()));
        Known {
            command: name(&parts),
            all: name(&[repo, kind]),
            named,
        }
    }
}

/// What a command that ran elsewhere came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It did what it does.
    Fine,
    /// It failed there and not here.
    OnlyThere,
    /// What did not compile there does not here either.
    SameError,
    /// It changes files of the checkout.
    Writes,
    /// It did not go: its checkout can't.
    Unfit,
    /// It did not go, as it was run.
    Stayed,
}

impl Notes {
    /// The notes in state dir `dir`; none if they can't be read.
    pub fn load(dir: &Path) -> Notes {
        std::fs::read(dir.join(NOTES))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Whether `k` stays here at `now`.
    pub fn stays(&self, k: &Known, now: u64) -> bool {
        [&k.command, &k.all]
            .iter()
            .any(|n| self.0.get(*n).is_some_and(|n| now < n.until))
    }

    /// Whether what does not compile elsewhere is known to be wrong here too.
    pub fn trusts(&self, k: &Known) -> bool {
        self.0.get(&k.all).is_some_and(|n| n.trusted)
    }

    fn add(&mut self, k: &Known, what: Outcome, now: u64) {
        self.0.retain(|_, n| now < n.until.max(n.at + FORGET));
        let mut note = |name: &str, change: &dyn Fn(&mut Note)| {
            let n = self.0.entry(name.to_string()).or_default();
            n.at = now;
            change(n);
        };
        match what {
            Outcome::Fine => note(&k.all, &|n| n.misses = 0),
            Outcome::SameError => note(&k.all, &|n| n.trusted = true),
            Outcome::Writes => note(&k.command, &|n| n.until = now + WRITES_FOR),
            Outcome::Stayed => note(&k.command, &|_| {}),
            Outcome::Unfit => note(&k.all, &|n| n.until = n.until.max(now + UNFIT_FOR)),
            Outcome::OnlyThere => {
                note(&k.command, &|n| n.until = now + FAILED_FOR);
                // Two commands in a row: it is this repository, not the command.
                note(&k.all, &|n| {
                    n.misses += 1;
                    n.trusted = false;
                    if n.misses > 1 {
                        n.until = now + stays_for(n.misses - 1);
                    }
                });
            }
        }
    }

    /// What stays here at `now`, a line each.
    fn shown(&self, now: u64) -> String {
        let mut out = String::new();
        let time = |secs: u64| match secs.div_ceil(60) {
            m if m < 120 => format!("{m} min"),
            m => format!("{} h", m / 60),
        };
        for n in self.0.values().filter(|n| !n.what.is_empty()) {
            let when = match now < n.until {
                true => format!("stays here for {}", time(n.until - now)),
                false if now < n.at + 3600 => format!("stayed here {} ago", time(now - n.at)),
                false => continue,
            };
            out.push_str(&format!("{when}: {}: {}\n", n.what, n.why));
        }
        out
    }

    /// Note in state dir `dir` what `k` came to, and why.
    pub fn note(dir: &Path, k: &Known, what: Outcome, why: &str) {
        let _one = crate::pool::open_lock(&dir.join("offload.lock"))
            .ok()
            .inspect(|f| {
                crate::pool::flock(f, crate::sys::LOCK_EX);
            });
        let had = Notes::load(dir);
        let mut notes = had.clone();
        let at = now();
        notes.add(k, what, at);
        for (name, said) in [&k.command, &k.all].into_iter().zip(&k.named) {
            if let Some(n) = notes
                .0
                .get_mut(name)
                .filter(|n| n.at == at && (at < n.until || what == Outcome::Stayed))
            {
                (n.what, n.why) = (said.clone(), why.to_string());
            }
        }
        if what == Outcome::Fine && !had.0.contains_key(&k.all) {
            return;
        }
        if let Ok(text) = serde_json::to_vec_pretty(&notes) {
            let _ = crate::daemon::ingest::write_atomic(&dir.join(NOTES), &text, 0o644);
        }
    }
}

/// How long all of a repository's commands stay here after `times` more misses: ten minutes, six
/// times as long each time, at most a week.
fn stays_for(times: u32) -> u64 {
    600u64
        .saturating_mul(6u64.saturating_pow(times.saturating_sub(1)))
        .min(7 * DAY)
}

/// Seconds since 1970.
pub fn now() -> u64 {
    (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_parse_and_send() {
        for m in [Mode::Off, Mode::Checks, Mode::Tests] {
            assert_eq!(Mode::parse(m.as_str()), Ok(m));
        }
        assert!(Mode::parse("on").is_err());
        let sends = |m: Mode| [m.sends(Kind::Check), m.sends(Kind::Tests)];
        assert_eq!(sends(Mode::Off), [false, false]);
        assert_eq!(sends(Mode::default()), [true, false]);
        assert_eq!(sends(Mode::Tests), [true, true]);
    }

    #[test]
    fn a_machine_gets_a_command_per_four_slots() {
        let s = Sent::default();
        let now = Instant::now();
        let free = [has("small", 4, 4, 1), has("big", 6, 12, 1)];
        // The larger free share first; then the other.
        assert_eq!(s.keep("a", &free, now).as_deref(), Some("small"));
        assert_eq!(s.keep("b", &free, now).as_deref(), Some("big"));
        assert_eq!(s.keep("c", &free, now).as_deref(), Some("big"));
        assert_eq!(s.keep("d", &free, now).as_deref(), Some("big"));
        assert_eq!(s.keep("e", &free, now), None, "all have what they take");
        s.give_back("big");
        assert_eq!(s.keep("e", &free, now).as_deref(), Some("big"));
        // One that never came is not waited for.
        let later = now + KEPT_FOR;
        assert_eq!(s.keep("e", &free, later).as_deref(), Some("small"));
        assert_eq!(s.keep("e", &[], later), None);
    }

    #[test]
    fn a_command_goes_where_its_copy_is() {
        let s = Sent::default();
        let now = Instant::now();
        let free = [has("small", 4, 4, 1), has("big", 6, 12, 1)];
        let runs = s.begin("big", "a");
        assert_eq!(s.keep("a", &free, now).as_deref(), Some("big"));
        // What starts there takes the place kept for it.
        let second = s.begin("big", "a");
        assert_eq!(s.lock().commands.len(), 2);
        drop((runs, second));
        assert!(s.lock().commands.is_empty());
        assert_eq!(s.keep("b", &free, now).as_deref(), Some("small"));
    }

    fn has(machine: &str, free: u32, slots: u32, moving: u64) -> Free {
        Free {
            machine: machine.into(),
            free,
            slots,
            moving: Duration::from_secs(moving),
        }
    }

    #[test]
    fn a_copy_is_made_where_its_files_get_soon() {
        let s = Sent::default();
        let now = Instant::now();
        let free = [
            has("far", 16, 16, 50),
            has("near", 4, 4, 5),
            has("busy", 6, 12, 7),
        ];
        assert_eq!(s.keep("a", &free, now).as_deref(), Some("near"));
        assert_eq!(s.keep("b", &free, now).as_deref(), Some("busy"));
        drop(s.begin("far", "c"));
        assert_eq!(s.keep("c", &free, now).as_deref(), Some("far"), "it has it");
        assert_eq!(s.keep("d", &free[..1], now).as_deref(), Some("far"));
    }

    #[test]
    fn a_machine_gets_as_many_of_a_copy_as_it_keeps() {
        let s = Sent::default();
        let now = Instant::now();
        let free = [has("big", 32, 32, 1)];
        for _ in 0..crate::remote::run::TREES {
            assert!(s.keep("a", &free, now).is_some());
        }
        assert_eq!(s.keep("a", &free, now), None);
        assert!(s.keep("b", &free, now).is_some());
    }

    #[test]
    fn a_checkout_that_cannot_go_is_asked_about_again_later() {
        let mut n = Notes::default();
        let (a, b) = (known("a"), known("b"));
        n.add(&a, Outcome::Unfit, 100);
        assert!(n.stays(&b, 101) && !n.stays(&b, 100 + UNFIT_FOR));
        n.add(&a, Outcome::OnlyThere, 200);
        assert!(!n.stays(&b, 100 + UNFIT_FOR), "it is no miss");
    }

    fn known(command: &str) -> Known {
        let args = ["test".into(), command.into()];
        Known::of(Path::new("/r"), Kind::Tests, Path::new("/r/d"), &args)
    }

    #[test]
    fn what_fails_only_elsewhere_stays_here() {
        let mut n = Notes::default();
        let (a, b, c) = (known("a"), known("b"), known("c"));
        n.add(&a, Outcome::OnlyThere, 100);
        assert!(n.stays(&a, 101));
        assert!(!n.stays(&b, 101), "one miss says nothing of the others");
        assert!(!n.stays(&a, 100 + FAILED_FOR));
        n.add(&b, Outcome::OnlyThere, 200);
        assert!(n.stays(&c, 201), "two in a row do");
        assert!(!n.stays(&c, 200 + 600));
        // One that works there starts over.
        n.add(&c, Outcome::Fine, 900);
        n.add(&c, Outcome::OnlyThere, 1000);
        assert!(!n.stays(&known("d"), 1001));
        // Checks are not tests.
        let check = Known::of(Path::new("/r"), Kind::Check, Path::new("/r"), &[]);
        assert!(!n.stays(&check, 201));
    }

    #[test]
    fn an_error_seen_on_both_is_trusted_until_one_is_only_there() {
        let mut n = Notes::default();
        let (a, b) = (known("a"), known("b"));
        assert!(!n.trusts(&a));
        n.add(&a, Outcome::SameError, 1);
        assert!(n.trusts(&b));
        n.add(&b, Outcome::OnlyThere, 2);
        assert!(!n.trusts(&a));
    }

    #[test]
    fn notes_are_kept_and_forgotten() {
        let td = tempfile::tempdir().unwrap();
        let (a, b) = (known("a"), known("b"));
        Notes::note(td.path(), &a, Outcome::Fine, "");
        assert!(!td.path().join(NOTES).exists(), "nothing to say");
        Notes::note(td.path(), &a, Outcome::Writes, "it writes made.txt");
        let mut n = Notes::load(td.path());
        assert_eq!(
            n.shown(now() + WRITES_FOR - 90),
            format!(
                "stays here for 2 min: cargo test a in {}: it writes made.txt\n",
                "/r/d"
            )
        );
        assert_eq!(n.shown(now() + WRITES_FOR), "");
        Notes::note(td.path(), &b, Outcome::Stayed, "it reads DB");
        assert!(!Notes::load(td.path()).stays(&b, now()));
        assert!(
            Notes::load(td.path())
                .shown(now())
                .contains(" ago: cargo test b in ")
        );
        assert!(n.stays(&a, now()) && !n.stays(&b, now()));
        n.add(&b, Outcome::SameError, now() + WRITES_FOR + FORGET);
        assert_eq!(n.0.len(), 1);
    }

    #[test]
    fn stays_grow_to_a_week() {
        assert_eq!([1, 2, 3].map(stays_for), [600, 3600, 21600]);
        assert_eq!(stays_for(40), 7 * DAY);
    }
}
