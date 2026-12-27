//! Which of a project's own packages fast development builds ([`crate::dev`]) compile above
//! `opt-level=0`. That level is the shortest compile and the longest run: a test program can take
//! ten times as long as at 1. What is shorter in all depends on the package and on what is done
//! with it, so both are measured, in CPU time (how long either takes by the clock says more about
//! what else the machine does):
//! - the compiles of its units, at each level;
//! - the runs of its test programs, at each level.
//!
//! A package whose programs run for much longer than its compiles take is tried one level up,
//! and stays there if compiles and runs together take less then ([`Book::judge`]); if it alone
//! gains nothing, it is tried with the workspace's packages its programs link. Packages go by
//! name, as compile times do, so worktrees and copies of a project share what was learned.
//!
//! Wrappers read the choice from [`crate::dev::RAISED_FILE`]. It counts from the next compile
//! cargo asks for: nothing is compiled anew for it.

use crate::args::RustcArgs;
use crate::dev::{Raised, RaisedPackage};
use crate::key::Roots;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// `<state dir>/<FILE>`: [`Book`], kept across restarts.
pub const FILE: &str = "level-history";

const KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 13,
    format: 1,
    max_age: Duration::from_secs(90 * DAY),
};

const DAY: u64 = 24 * 3600;
/// How often something was compiled or run counts half as much after this long.
const HALF_LIFE: f64 = (7 * DAY) as f64;
/// A package is tried once its programs ran for this many CPU seconds (faded like the counts)...
const LEAST_RUN: f64 = 60.0;
/// ...and for this many times what its compiles took: a level up takes about half as long again
/// to compile.
const RUN_SHARE: f64 = 2.0;
/// Runs at the level tried before it is judged.
const TRIAL_RUNS: u32 = 3;
/// A level must take at most this part of what the other takes to replace it: neither noise nor a
/// small shift moves a package back and forth.
const CLEARLY: f64 = 0.85;
/// A trial that did not pay off is repeated after this long at the earliest, and one that came to
/// no verdict in this time ends.
const AGAIN: u64 = 14 * DAY;
/// What a compile a level up takes, until it was measured.
const RAISED_COST: f64 = 1.6;
/// Units whose level is known, packages, and one package's programs kept.
const NOTES: usize = 8192;
const PACKAGES: usize = 1024;
const PROGRAMS: usize = 512;
/// How often a running program's CPU time is read.
const EVERY: Duration = Duration::from_millis(500);

/// The mean of what one thing took at one level, in CPU seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Mean {
    secs: f64,
    n: u32,
}

impl Mean {
    /// The newest weighs a quarter at least: code changes.
    fn add(&mut self, secs: f64) {
        self.n = self.n.saturating_add(1);
        self.secs += (secs - self.secs) / f64::from(self.n.min(4));
    }

    fn get(&self) -> Option<f64> {
        (self.n > 0).then_some(self.secs)
    }
}

/// A unit's compiles or a program's runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Cost {
    /// How often, faded.
    count: f64,
    low: Mean,
    raised: Mean,
}

impl Cost {
    fn at(&mut self, raised: bool) -> &mut Mean {
        match raised {
            true => &mut self.raised,
            false => &mut self.low,
        }
    }

    fn both(&self) -> Option<(f64, f64)> {
        Some((self.low.get()?, self.raised.get()?))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Package {
    raised: bool,
    /// With the packages in `links`.
    deep: bool,
    /// On trial since (Unix seconds).
    trial: Option<u64>,
    /// When a trial last did not pay off.
    lost: Option<u64>,
    /// The compiles of its units, by crate name (` test` behind that of a test harness).
    units: BTreeMap<String, Cost>,
    /// The runs of its test programs, by crate name (and a digest of the arguments, if any).
    programs: BTreeMap<String, Cost>,
    /// The workspace's other packages that its programs link.
    links: BTreeSet<String>,
    /// When the counts last faded, and it was last used.
    at: u64,
}

impl Package {
    fn fade(&mut self, now: u64) {
        let by = 0.5f64.powf(now.saturating_sub(self.at) as f64 / HALF_LIFE);
        self.at = self.at.max(now);
        for c in self.units.values_mut().chain(self.programs.values_mut()) {
            c.count *= by;
        }
        let kept = |_: &String, c: &mut Cost| c.count > 0.01;
        self.units.retain(kept);
        self.programs.retain(kept);
    }

    /// What its compiles take at each level (low, raised), in all.
    fn compiles(&self) -> (f64, f64) {
        let (l, r) = (self.units.values())
            .filter_map(Cost::both)
            .fold((0.0, 0.0), |(a, b), (l, r)| (a + l, b + r));
        let ratio = if l > 0.0 && r > 0.0 {
            r / l
        } else {
            RAISED_COST
        };
        self.units.values().fold((0.0, 0.0), |(a, b), c| {
            let (low, raised) = match (c.low.get(), c.raised.get()) {
                (Some(l), Some(r)) => (l, r),
                (Some(l), None) => (l, l * ratio),
                (None, Some(r)) => (r / ratio, r),
                (None, None) => (0.0, 0.0),
            };
            (a + c.count * low, b + c.count * raised)
        })
    }

    /// What its programs' runs take at the low level.
    fn runs_low(&self) -> f64 {
        (self.programs.values())
            .filter_map(|c| Some(c.count * c.low.get()?))
            .sum()
    }

    /// What the runs of the programs measured at both levels take at each, and how many of those
    /// were measured raised.
    fn runs(&self) -> (f64, f64, u32) {
        (self.programs.values())
            .filter_map(|c| Some((c, c.both()?)))
            .fold((0.0, 0.0, 0), |(a, b, n), (c, (l, r))| {
                (
                    a + c.count * l,
                    b + c.count * r,
                    n.saturating_add(c.raised.n),
                )
            })
    }

    fn start(&mut self, now: u64, deep: bool) {
        self.raised = true;
        self.deep = deep;
        self.trial = Some(now);
        self.forget_raised_runs();
    }

    fn forget_raised_runs(&mut self) {
        for c in self.programs.values_mut() {
            c.raised = Mean::default();
        }
    }

    fn back(&mut self, now: u64) {
        (self.raised, self.deep, self.trial) = (false, false, None);
        self.lost = Some(now);
    }
}

/// What is known of every package, and the level of each unit lately asked for.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Book {
    packages: BTreeMap<String, Package>,
    /// By target dir and file stem (`name-<hash>`).
    notes: HashMap<(PathBuf, String), Note>,
    /// Orders the notes by age.
    seq: u64,
}

/// One unit of a workspace package in a target dir, as it was last asked for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    package: String,
    krate: String,
    test: bool,
    raised: bool,
    /// The stems of the libraries it is compiled against.
    externs: Vec<String>,
    seq: u64,
}

impl Book {
    fn note(&mut self, target: &Path, stem: String, mut n: Note) {
        self.seq += 1;
        n.seq = self.seq;
        // Those of the workspace alone, and by package for a program.
        n.externs
            .retain(|e| self.notes.contains_key(&(target.to_path_buf(), e.clone())));
        if n.test {
            let links = self.linked(target, &n);
            let p = self.packages.entry(n.package.clone()).or_default();
            p.links.extend(links);
        }
        self.notes.insert((target.to_path_buf(), stem), n);
        if self.notes.len() > NOTES + NOTES / 4 {
            let mut ages: Vec<u64> = self.notes.values().map(|n| n.seq).collect();
            ages.sort_unstable();
            let oldest = ages[ages.len() - NOTES];
            self.notes.retain(|_, n| n.seq >= oldest);
        }
    }

    /// The other packages `n` links.
    fn linked(&self, target: &Path, n: &Note) -> BTreeSet<String> {
        (n.externs.iter())
            .filter_map(|e| self.notes.get(&(target.to_path_buf(), e.clone())))
            .filter(|e| e.package != n.package)
            .map(|e| e.package.clone())
            .collect()
    }

    /// The packages a level up now.
    fn raised(&self) -> BTreeSet<&str> {
        let up = self.packages.iter().filter(|(_, p)| p.raised);
        up.flat_map(|(name, p)| {
            let with = p.deep.then_some(&p.links).into_iter().flatten();
            std::iter::once(name.as_str()).chain(with.map(String::as_str))
        })
        .collect()
    }

    /// The level program `stem` runs at: raised once it and what it links of the packages to be
    /// raised are, low if none is. `None` between the two: it says nothing of either.
    fn level(&self, target: &Path, n: &Note) -> Option<bool> {
        let deep = self.packages.get(&n.package).is_some_and(|p| p.deep);
        let mut levels = (n.externs.iter())
            .filter_map(|e| self.notes.get(&(target.to_path_buf(), e.clone())))
            .filter(|e| deep || e.package == n.package)
            .map(|e| e.raised);
        levels.all(|r| r == n.raised).then_some(n.raised)
    }

    fn package(&mut self, name: &str, now: u64) -> &mut Package {
        if self.packages.len() >= PACKAGES && !self.packages.contains_key(name) {
            let oldest = (self.packages.iter())
                .min_by_key(|(_, p)| p.at)
                .map(|(n, _)| n.clone());
            if let Some(o) = oldest {
                self.packages.remove(&o);
            }
        }
        let p = self.packages.entry(name.to_string()).or_default();
        p.fade(now);
        p
    }

    /// Unit `unit` of `package` was compiled at a level, in `secs` of CPU time (`None`: on another
    /// machine).
    fn compiled(&mut self, package: &str, unit: &str, raised: bool, secs: Option<f64>, now: u64) {
        let p = self.package(package, now);
        let c = p.units.entry(unit.to_string()).or_default();
        c.count += 1.0;
        if let Some(s) = secs {
            c.at(raised).add(s);
        }
    }

    /// Program `krate` of `package` ran at a level for `secs` of CPU time. Whether the packages to
    /// raise changed.
    fn ran(&mut self, package: &str, krate: &str, raised: bool, secs: f64, now: u64) -> bool {
        let p = self.package(package, now);
        if p.programs.len() >= PROGRAMS && !p.programs.contains_key(krate) {
            let weight = |c: &Cost| c.count * c.low.get().or(c.raised.get()).unwrap_or(0.0);
            let least = (p.programs.iter())
                .min_by(|(_, a), (_, b)| weight(a).total_cmp(&weight(b)))
                .map(|(n, _)| n.clone());
            if let Some(l) = least {
                p.programs.remove(&l);
            }
        }
        let c = p.programs.entry(krate.to_string()).or_default();
        c.count += 1.0;
        c.at(raised).add(secs);
        self.judge(package, now)
    }

    /// Choose the level of `package` anew by what is known of it. Whether that changed.
    fn judge(&mut self, package: &str, now: u64) -> bool {
        let Some(p) = self.packages.get(package) else {
            return false;
        };
        let (mut low, mut up) = p.compiles();
        // Raised along with it, for it.
        if p.deep {
            for name in &p.links {
                let other = self.packages.get(name).filter(|o| !o.raised);
                let (l, u) = other.map_or((0.0, 0.0), Package::compiles);
                (low, up) = (low + l, up + u);
            }
        }
        let (runs_low, runs_up, seen) = p.runs();
        let known = seen >= TRIAL_RUNS && runs_low >= p.runs_low() / 2.0;
        let (all_low, all_up) = (low + runs_low, up + runs_up);
        let long = p.runs_low() >= least_run() && p.runs_low() > RUN_SHARE * p.compiles().0;
        let since = |t: Option<u64>| t.map(|t| now.saturating_sub(t));
        let before = (p.raised, p.deep, p.trial);

        let p = self.packages.get_mut(package).expect("looked up above");
        match p.trial {
            Some(_) if known && all_up <= all_low * CLEARLY => p.trial = None,
            // Its own code is not what takes the time.
            Some(_) if known && !p.deep && long && !p.links.is_empty() => p.start(now, true),
            Some(_) if known || since(p.trial) >= Some(AGAIN) => p.back(now),
            Some(_) => {}
            None if p.raised => {
                if known && all_low <= all_up * CLEARLY {
                    p.back(now);
                }
            }
            None if known && !p.deep && all_up <= all_low * CLEARLY => p.raised = true,
            None if long && since(p.lost).is_none_or(|s| s >= AGAIN) => p.start(now, false),
            None => {}
        }
        before != (p.raised, p.deep, p.trial)
    }

    /// For the wrappers, and `mmrc dev`.
    fn choice(&self) -> Raised {
        let mut packages = BTreeMap::new();
        for name in self.raised() {
            let p = self.packages.get(name).filter(|p| p.raised);
            let figures = p.map(|p| {
                let ((cl, cu), (rl, ru, _)) = (p.compiles(), p.runs());
                (p.trial.is_some(), cl + rl, cu + ru)
            });
            let one = match figures {
                Some((false, low, raised)) if low > 0.0 => RaisedPackage {
                    trial: false,
                    less: Some((1.0 - raised / low).clamp(0.0, 1.0)),
                },
                Some((trial, ..)) => RaisedPackage { trial, less: None },
                None => RaisedPackage::default(),
            };
            packages.insert(name.to_string(), one);
        }
        Raised { packages }
    }
}

/// The unit `a` compiles, if fast development builds may choose its level: a workspace package's,
/// in cargo's `debug` dir, neither a proc macro nor a build script. With its target dir and stem.
fn unit(a: &RustcArgs, roots: &Roots, env: &[(String, String)]) -> Option<(PathBuf, String, Note)> {
    let level = crate::dev::level_to_choose(a, roots)?;
    let package = crate::envutil::lookup(env, "CARGO_PKG_NAME")?;
    let krate = a.crate_name.clone()?;
    let externs = (a.externs.iter())
        .filter_map(|e| stem_of(e.path.as_deref()?))
        .collect();
    let stem = format!("{krate}{}", a.extra_filename);
    let note = Note {
        package: package.to_string(),
        krate,
        test: a.test,
        raised: level != "0",
        externs,
        seq: 0,
    };
    Some((roots.target.clone()?, stem, note))
}

/// `name-<hash>` of a library or a program at `p`.
fn stem_of(p: &Path) -> Option<String> {
    let file = p.file_name()?.to_str()?;
    let stem = match p.extension().and_then(|e| e.to_str()) {
        Some("rlib" | "rmeta") => {
            let f = file.strip_prefix("lib").unwrap_or(file);
            f.rsplit_once('.')?.0
        }
        Some("exe") => file.strip_suffix(".exe")?,
        _ => file,
    };
    Some(stem.to_string())
}

/// A process whose CPU time is read while it runs.
#[derive(Debug)]
struct Run {
    pid: crate::sys::Pid,
    what: What,
    began: Instant,
    /// CPU time in ns when last read, and when that was.
    cpu: Option<(u64, Instant)>,
}

#[derive(Clone, Debug)]
enum What {
    Compile(Unit),
    Program {
        package: String,
        /// Its crate, and which of its tests it was asked for: runs of others say nothing of it.
        name: String,
        raised: bool,
    },
}

/// The unit a compile is of ([`Levels::asked`]).
#[derive(Clone, Debug)]
pub struct Unit {
    package: String,
    name: String,
    raised: bool,
}

/// A process followed for [`Levels`]: what it took counts once it is [`Followed::done`], not if
/// this is dropped before (a compile that failed or was killed).
#[derive(Debug)]
pub struct Followed {
    levels: Arc<Levels>,
    id: u64,
}

impl Followed {
    /// It ended, and did all its work.
    pub fn done(self) {
        self.levels.ended(self.id);
    }
}

impl Drop for Followed {
    fn drop(&mut self) {
        self.levels.runs().remove(&self.id);
    }
}

/// The daemon's part: it notes the units asked for, measures, and writes the choice.
#[derive(Debug, Default)]
pub struct Levels {
    book: Mutex<Book>,
    dirty: AtomicBool,
    runs: Mutex<HashMap<u64, Run>>,
    /// The next run's id, and whether the thread that reads their CPU times runs.
    next: AtomicU64,
    reading: AtomicBool,
    dir: PathBuf,
}

impl Levels {
    pub fn open(dir: &Path) -> Arc<Levels> {
        Arc::new(Levels {
            book: Mutex::new(crate::daemon::keep::load(&dir.join(FILE), KIND).unwrap_or_default()),
            dir: dir.to_path_buf(),
            ..Levels::default()
        })
    }

    fn lock(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn runs(&self) -> MutexGuard<'_, HashMap<u64, Run>> {
        self.runs.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn touched(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Save what was learned, if anything changed. Best effort.
    pub fn save(&self) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let book = self.lock().clone();
        if let Err(e) = crate::daemon::keep::save(&self.dir.join(FILE), KIND, &book) {
            tracing::debug!("{FILE}: {e}");
        }
    }

    /// Note the unit `a` asks for, cached or not; what its compile is recorded under.
    pub fn asked(&self, a: &RustcArgs, roots: &Roots, env: &[(String, String)]) -> Option<Unit> {
        let (target, stem, note) = unit(a, roots, env)?;
        let of = Unit {
            package: note.package.clone(),
            name: match note.test {
                true => format!("{} test", note.krate),
                false => note.krate.clone(),
            },
            raised: note.raised,
        };
        self.lock().note(&target, stem, note);
        self.touched();
        Some(of)
    }

    /// `u` was compiled on another machine.
    pub fn compiled_elsewhere(&self, u: &Unit) {
        (self.lock()).compiled(&u.package, &u.name, u.raised, None, now());
        self.touched();
    }

    /// Follow rustc `pid`, which compiles `u`.
    pub fn compile(self: &Arc<Self>, pid: crate::sys::Pid, u: Unit) -> Followed {
        self.follow(pid, What::Compile(u))
    }

    /// Follow test program `pid` of target dir `target`, run by `argv`: the runner's own command
    /// line, or already the program's. `None` for one that says nothing of a level.
    pub fn program(
        self: &Arc<Self>,
        pid: crate::sys::Pid,
        target: &Path,
        argv: &[String],
    ) -> Option<Followed> {
        let argv = match argv {
            [_, run, rest @ ..] if run == "run" => rest,
            all => all,
        };
        let (bin, args) = argv.split_first()?;
        // It lists its tests, and runs none.
        if args.iter().any(|a| a == "--list") {
            return None;
        }
        let what = self.lock().of(target, &stem_of(Path::new(bin))?, args)?;
        Some(self.follow(pid, what))
    }

    fn follow(self: &Arc<Self>, pid: crate::sys::Pid, what: What) -> Followed {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let run = Run {
            pid,
            what,
            began: Instant::now(),
            cpu: None,
        };
        self.runs().insert(id, run);
        if !self.reading.swap(true, Ordering::SeqCst) {
            let me = self.clone();
            let started = std::thread::Builder::new()
                .name("mmrc-levels".into())
                .stack_size(256 * 1024)
                .spawn(move || me.read());
            if started.is_err() {
                self.reading.store(false, Ordering::SeqCst);
            }
        }
        Followed {
            levels: self.clone(),
            id,
        }
    }

    /// Read the CPU times of what is followed, while anything is.
    fn read(&self) {
        loop {
            std::thread::sleep(EVERY);
            let mut runs = self.runs();
            if runs.is_empty() {
                // Under the lock: one followed from here on starts another reader.
                self.reading.store(false, Ordering::SeqCst);
                return;
            }
            for r in runs.values_mut() {
                if let Some(ns) = cpu(r) {
                    r.cpu = Some((ns, Instant::now()));
                }
            }
        }
    }

    fn ended(&self, id: u64) {
        let Some(r) = self.runs().remove(&id) else {
            return;
        };
        // What it took since the last look is at most about the time since.
        let secs = match r.cpu {
            Some((ns, at)) => ns as f64 / 1e9 + at.elapsed().min(EVERY).as_secs_f64(),
            None => r.began.elapsed().min(EVERY * 2).as_secs_f64(),
        };
        self.touched();
        let mut book = self.lock();
        let (package, name, raised) = match r.what {
            What::Compile(u) => {
                book.compiled(&u.package, &u.name, u.raised, Some(secs), now());
                return;
            }
            What::Program {
                package,
                name,
                raised,
            } => (package, name, raised),
        };
        if !book.ran(&package, &name, raised, secs, now()) {
            return;
        }
        let choice = book.choice();
        drop(book);
        if let Err(e) = choice.save(&self.dir) {
            tracing::warn!("{}: {e}", crate::dev::RAISED_FILE);
        }
        let now = choice.packages.get(&package);
        tracing::info!(
            "fast builds: {package} {}",
            now.map_or("is compiled at opt-level 0 again".into(), |p| p.to_string())
        );
    }
}

/// The CPU time of `r`'s process so far, in ns.
fn cpu(r: &Run) -> Option<u64> {
    // On Windows no process becomes another: the program is the runner's child.
    #[cfg(windows)]
    if let What::Program { .. } = r.what {
        let all = crate::daemon::procwatch::tree_cpus(r.pid);
        return (!all.is_empty()).then(|| all.iter().map(|(_, ns)| ns).sum());
    }
    crate::daemon::procwatch::sample_cpu(r.pid)
}

impl Book {
    /// Program `stem` in `target`, run with `args`: its package, and the level it runs at.
    fn of(&self, target: &Path, stem: &str, args: &[String]) -> Option<What> {
        let n = (self.notes.get(&(target.to_path_buf(), stem.to_string()))).filter(|n| n.test)?;
        let name = match args {
            [] => n.krate.clone(),
            some => {
                let digest = blake3::hash(some.join("\n").as_bytes()).to_hex();
                format!("{} {}", n.krate, &digest[..8])
            }
        };
        Some(What::Program {
            package: n.package.clone(),
            name,
            raised: self.level(target, n)?,
        })
    }
}

/// [`LEAST_RUN`]; tests can't run that long (`MMRC_TEST_LEAST_RUN`).
fn least_run() -> f64 {
    #[cfg(feature = "test-hooks")]
    if let Some(s) = std::env::var("MMRC_TEST_LEAST_RUN")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return s;
    }
    LEAST_RUN
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A package with one library and one test program, used as `rounds` say: each compiles both
    /// and runs the program. `times` gives (compile, run) at low and raised.
    struct Life {
        book: Book,
        now: u64,
        low: (f64, f64),
        up: (f64, f64),
    }

    impl Life {
        fn new(low: (f64, f64), up: (f64, f64)) -> Life {
            Life {
                book: Book::default(),
                now: 1_000_000,
                low,
                up,
            }
        }

        fn is_up(&self, package: &str) -> bool {
            self.book.raised().contains(package)
        }

        /// One hour's edit: `runs` runs after a compile. The program is fast only if `needs` is
        /// raised.
        fn round(&mut self, runs: u32, needs: &str) {
            self.now += 3600;
            for p in ["app", "engine"] {
                let up = self.is_up(p);
                let c = if up { self.up.0 } else { self.low.0 };
                self.book.compiled(p, p, up, Some(c), self.now);
            }
            self.book
                .packages
                .get_mut("app")
                .unwrap()
                .links
                .insert("engine".into());
            for _ in 0..runs {
                let up = self.is_up("app");
                let r = if self.is_up(needs) {
                    self.up.1
                } else {
                    self.low.1
                };
                self.book.ran("app", "suite", up, r, self.now);
            }
        }
    }

    #[test]
    fn a_package_whose_tests_run_long_is_raised_and_stays() {
        let mut l = Life::new((2.0, 40.0), (4.0, 4.0));
        l.round(1, "app");
        assert!(!l.is_up("app"), "too little seen");
        l.round(1, "app");
        assert!(l.is_up("app"), "tried");
        assert!(l.book.packages["app"].trial.is_some());
        for _ in 0..3 {
            l.round(1, "app");
        }
        let p = &l.book.packages["app"];
        assert!(p.raised && p.trial.is_none() && !p.deep, "{p:?}");
        assert!(!l.is_up("engine"));
        let less = l.book.choice().packages["app"].less.unwrap();
        assert!(less > 0.5, "{less}");
    }

    #[test]
    fn a_package_that_compiles_for_longer_than_it_runs_is_left_alone() {
        let mut l = Life::new((30.0, 10.0), (60.0, 1.0));
        for _ in 0..50 {
            l.round(1, "app");
        }
        assert!(l.book.raised().is_empty());
        assert!(l.book.packages["app"].lost.is_none(), "never tried");
    }

    /// Its time goes into another package's code: that one is raised with it.
    #[test]
    fn the_packages_it_links_are_tried_next() {
        let mut l = Life::new((2.0, 40.0), (4.0, 4.0));
        for _ in 0..12 {
            l.round(1, "engine");
        }
        let p = &l.book.packages["app"];
        assert!(p.raised && p.deep && p.trial.is_none(), "{p:?}");
        assert!(l.is_up("engine"));
    }

    /// No level helps: back to the shortest compile, and not tried again every hour.
    #[test]
    fn a_trial_that_gains_nothing_ends() {
        let mut l = Life::new((2.0, 40.0), (4.0, 39.0));
        for _ in 0..12 {
            l.round(1, "app");
        }
        assert!(l.book.raised().is_empty());
        let lost = l.book.packages["app"].lost.expect("tried");
        for _ in 0..24 {
            l.round(1, "app");
        }
        assert_eq!(l.book.packages["app"].lost, Some(lost), "once");
        l.now += AGAIN;
        l.round(2, "app");
        assert!(l.is_up("app"), "things change: another look");
    }

    /// The work shifts to compiling it: the level follows.
    #[test]
    fn a_raised_package_goes_back_when_it_is_mostly_compiled() {
        let mut l = Life::new((20.0, 90.0), (60.0, 10.0));
        for _ in 0..8 {
            l.round(2, "app");
        }
        assert!(l.is_up("app"));
        for _ in 0..400 {
            l.round(0, "app");
        }
        l.round(1, "app");
        assert!(!l.is_up("app"), "{:?}", l.book.packages["app"]);
    }

    fn note(package: &str, test: bool, raised: bool, externs: &[&str]) -> Note {
        Note {
            package: package.into(),
            krate: "suite".into(),
            test,
            raised,
            externs: externs.iter().map(|e| e.to_string()).collect(),
            seq: 0,
        }
    }

    /// A program counts at a level only when its package's library is at it too, which cargo
    /// compiled some other time.
    #[test]
    fn a_program_between_two_levels_says_nothing() {
        let t = Path::new("/t");
        let mut b = Book::default();
        b.note(t, "app-1".into(), note("app", false, false, &[]));
        b.note(t, "engine-1".into(), note("engine", false, false, &[]));
        let with = &["app-1", "engine-1", "serde-9"];
        b.note(t, "suite-1".into(), note("app", true, true, with));
        let level = |b: &Book| match b.of(t, "suite-1", &[]) {
            Some(What::Program { raised, .. }) => Some(raised),
            _ => None,
        };
        assert_eq!(level(&b), None);
        b.note(t, "app-1".into(), note("app", false, true, &[]));
        assert_eq!(level(&b), Some(true));
        // Tried with what it links: that counts too.
        assert!(b.packages["app"].links.contains("engine"));
        b.packages.get_mut("app").unwrap().start(1, true);
        assert_eq!(level(&b), None);
        assert!(b.of(t, "app-1", &[]).is_none(), "a library");
    }

    /// Some of a program's tests are not compared with all of them.
    #[test]
    fn a_filtered_run_counts_by_itself() {
        let td = tempfile::tempdir().unwrap();
        let l = Levels::open(td.path());
        let t = Path::new("/t");
        (l.lock()).note(t, "suite-1".into(), note("app", true, false, &[]));
        let me = std::process::id() as crate::sys::Pid;
        let run = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let f = l.program(me, t, &argv)?;
            f.done();
            Some(())
        };
        run(&["/bin/mmrc", "run", "/t/debug/deps/suite-1"]).unwrap();
        run(&["/t/debug/deps/suite-1", "one"]).unwrap();
        run(&["/t/debug/deps/suite-1", "one"]).unwrap();
        assert!(run(&["/t/debug/deps/suite-1", "--list"]).is_none());
        assert!(run(&["/t/debug/deps/other-1"]).is_none());
        let counts: Vec<f64> = {
            let b = l.lock();
            b.packages["app"]
                .programs
                .values()
                .map(|c| c.count.round())
                .collect()
        };
        assert_eq!(counts, [1.0, 2.0]);
        // One that was killed says nothing.
        let argv = ["/t/debug/deps/suite-1".to_string()];
        drop(l.program(me, t, &argv).unwrap());
        assert!(l.runs().is_empty());
        assert_eq!(
            l.lock().packages["app"].programs["suite"].count.round(),
            1.0
        );
    }

    #[test]
    fn stems_of_libraries_and_programs() {
        let s = |p: &str| stem_of(Path::new(p)).unwrap();
        assert_eq!(s("/t/debug/deps/libapp-0a.rlib"), "app-0a");
        assert_eq!(s("/t/debug/deps/libapp-0a.rmeta"), "app-0a");
        assert_eq!(s("/t/debug/deps/suite-0a"), "suite-0a");
        assert_eq!(s("/t/debug/deps/suite-0a.exe"), "suite-0a");
    }

    /// What was learned outlasts the daemon, and old notes go.
    #[test]
    fn the_book_is_kept_and_bounded() {
        let td = tempfile::tempdir().unwrap();
        let l = Levels::open(td.path());
        {
            let mut b = l.lock();
            for i in 0..(NOTES + NOTES / 4 + 1) {
                let n = note("app", false, false, &[]);
                b.note(Path::new("/t"), format!("app-{i}"), n);
            }
            assert_eq!(b.notes.len(), NOTES);
            b.ran("app", "suite", false, 5.0, now());
        }
        l.touched();
        l.save();
        let again = Levels::open(td.path());
        assert_eq!(again.lock().packages, l.lock().packages);
    }
}
