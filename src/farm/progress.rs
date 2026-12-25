//! Build progress. A build is one cargo process. Cargo
//! never calls the wrapper for fresh units, so "units seen / units of the last build" misleads
//! after a clean build: the expected count is the median of the last 3 completed builds with
//! the same key (checkout, target dir, cargo's command line), and a % shows only while the
//! units seen are at most that and the last 3 are within 2x of each other; otherwise counts.
//! Never above 99% before the cargo exits. The history is small, kept in the state dir
//! (`progress.json`), bounded and pruned.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The file in the state dir.
pub const FILE: &str = "progress.json";
/// Keys kept, at most (the least recently used go first).
pub const KEYS_KEPT: usize = 200;
/// Builds running at once that are followed, at most.
const LIVE_KEPT: usize = 256;
/// Completed builds kept per key.
const RUNS_KEPT: usize = 3;
/// Platforms kept per build, at most.
const TARGETS_KEPT: usize = 32;
/// The longest a build's command is shown, in characters.
const COMMAND_CHARS: usize = 80;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct Hist {
    /// Units of the last completed builds, oldest first.
    units: VecDeque<u32>,
    /// The last one's duration.
    last_ms: u64,
    /// Unix seconds it was last used (pruning).
    used: u64,
}

#[derive(Debug)]
struct Live {
    key: String,
    /// Its command, as shown ([`command_text`]).
    command: String,
    /// The platforms its command and its units named, first come first.
    targets: Vec<String>,
    seen: u32,
    started: Instant,
}

#[derive(Debug, Default)]
struct Inner {
    hist: HashMap<String, Hist>,
    live: HashMap<u32, Live>,
    /// Each running build's checkout ([`Progress::checkout`]), and whether a unit named it.
    checkouts: HashMap<u32, (Option<PathBuf>, bool)>,
    dirty: bool,
}

/// The progress history and the builds running now.
#[derive(Debug)]
pub struct Progress {
    path: PathBuf,
    inner: Mutex<Inner>,
}

/// What [`estimate`] makes of a build: a % when meaningful.
pub fn estimate(seen: u32, history: &[u32]) -> Option<u8> {
    if history.len() < RUNS_KEPT {
        return None;
    }
    let mut v = history.to_vec();
    v.sort_unstable();
    let (lo, hi) = (v[0], v[v.len() - 1]);
    let expected = v[v.len() / 2];
    if expected == 0 || seen > expected || u64::from(hi) > 2 * u64::from(lo.max(1)) {
        return None;
    }
    let pct = u64::from(seen) * 100 / u64::from(expected);
    Some(u8::try_from(pct.min(99)).unwrap_or(99))
}

/// A build's key: its checkout, target dir and cargo command line (blake3, 16 hex digits).
pub fn key(dir: &Path, target_dir: &Path, argv: &[String]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(dir.as_os_str().as_encoded_bytes());
    h.update(&[0]);
    h.update(target_dir.as_os_str().as_encoded_bytes());
    for a in argv {
        h.update(&[0]);
        h.update(a.as_bytes());
    }
    h.finalize().to_hex()[..16].to_string()
}

/// Cargo's command line `argv` as a build is shown by: its subcommand and what picks the
/// packages, targets and profile (`test -p core --lib`); no path, nothing after `--`.
pub fn command_text(argv: &[String]) -> String {
    const VALUED: [&str; 8] = [
        "--package",
        "--bin",
        "--test",
        "--example",
        "--bench",
        "--profile",
        "--features",
        "--exclude",
    ];
    const PLAIN: [&str; 11] = [
        "--release",
        "-r",
        "--workspace",
        "--all",
        "--all-targets",
        "--lib",
        "--bins",
        "--tests",
        "--examples",
        "--benches",
        "--doc",
    ];
    let args: Vec<std::ffi::OsString> = argv.iter().skip(1).map(Into::into).collect();
    let Some((at, sub)) = crate::fetch::subcommand(&args) else {
        return String::new();
    };
    // A package or target by its name: never the path or URL of one.
    let name = |v: &str| {
        let v = v.trim_end_matches(['/', '\\']);
        v.rsplit(['/', '\\']).next().unwrap_or(v).to_string()
    };
    let mut out = vec![name(sub)];
    // What another program's subcommand is asked to do (`xtask check`).
    let mut word = !crate::fetch::build_like(&args);
    let mut rest = argv.iter().skip(at + 2).map(String::as_str);
    while let Some(a) = rest.next() {
        if a == "--" {
            break;
        }
        let (flag, value) = match a.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None if a.starts_with("-p") && a.len() > 2 => ("-p", Some(&a[2..])),
            None => (a, None),
        };
        if flag == "-p" || VALUED.contains(&flag) {
            if let Some(v) = value.or_else(|| rest.next()) {
                let flag = if flag == "--package" { "-p" } else { flag };
                out.push(format!("{flag} {}", name(v)));
            }
        } else if PLAIN.contains(&a) {
            out.push(a.to_string());
        } else if word && !a.starts_with('-') {
            out.push(name(a));
        }
        word = false;
    }
    out.join(" ").chars().take(COMMAND_CHARS).collect()
}

/// Build dir `target` by its short name, as shown: its last component, or the start of one
/// that is a hash.
pub fn dir_text(target: &Path) -> String {
    let name = target
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    if name.len() > 12 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
        name[..8].to_string()
    } else {
        name
    }
}

/// Process `pid`'s argv (macOS `KERN_PROCARGS2`, Linux `/proc/<pid>/cmdline`, Windows the
/// process's own block); empty if it can't be read.
pub fn argv_of(pid: u32) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let Ok(p) = crate::sys::Pid::try_from(pid) else {
            return Vec::new();
        };
        crate::daemon::janitor::procargs(p)
            .map(|(a, _)| {
                a.into_iter()
                    .map(|s| s.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| {
                b.split(|&c| c == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
    #[cfg(windows)]
    {
        (crate::sys::Pid::try_from(pid).ok())
            .and_then(|p| crate::sys::winproc::block(p, false))
            .map(|b| {
                (b.args.iter())
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Process `pid`'s working dir (macOS `PROC_PIDVNODEPATHINFO`, Linux `/proc/<pid>/cwd`, Windows
/// the process's own block), if it can be read.
pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        use crate::sys::fs::OsStrExt;
        let p = crate::sys::Pid::try_from(pid).ok()?;
        // SAFETY: an all-zero proc_vnodepathinfo is valid; proc_pidinfo fills at most its size.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                p,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut info as *mut libc::proc_vnodepathinfo).cast::<std::ffi::c_void>(),
                size,
            )
        };
        if got != size {
            return None;
        }
        // SAFETY: vip_path is a NUL-terminated C string of at most MAXPATHLEN bytes.
        let raw = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
        let bytes = raw.to_bytes();
        (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(windows)]
    {
        crate::sys::winproc::block(crate::sys::Pid::try_from(pid).ok()?, false)?.cwd
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// One running build's progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub command: String,
    /// The platforms it builds for (empty: this machine's).
    pub targets: Vec<String>,
    pub seen: u32,
    pub percent: Option<u8>,
    pub elapsed_ms: u64,
}

impl Progress {
    /// The history in state dir `dir`.
    pub fn open(dir: &Path) -> Progress {
        let path = dir.join(FILE);
        let hist = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Progress {
            path,
            inner: Mutex::new(Inner {
                hist,
                ..Inner::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A unit of cargo `cargo_pid` came. `true` if it is the build's first (the caller watches
    /// the cargo's exit, then calls [`Progress::finished`]); `key` is asked only then.
    pub fn seen(&self, cargo_pid: u32, key: impl FnOnce() -> String) -> bool {
        let mut i = self.lock();
        if let Some(l) = i.live.get_mut(&cargo_pid) {
            l.seen += 1;
            return false;
        }
        // A build whose cargo could not be watched never finishes: the oldest go.
        if i.live.len() >= LIVE_KEPT
            && let Some(old) = i
                .live
                .iter()
                .min_by_key(|(_, l)| l.started)
                .map(|(p, _)| *p)
        {
            i.live.remove(&old);
        }
        i.live.insert(
            cargo_pid,
            Live {
                key: key(),
                command: String::new(),
                targets: Vec::new(),
                seen: 1,
                started: Instant::now(),
            },
        );
        true
    }

    /// Cargo `cargo_pid`'s command, as shown ([`command_text`]).
    pub fn named(&self, cargo_pid: u32, command: String) {
        if let Some(l) = self.lock().live.get_mut(&cargo_pid) {
            l.command = command;
        }
    }

    /// Cargo `cargo_pid` builds for platforms `targets` (its command's, or a unit's `--target`).
    pub fn targets(&self, cargo_pid: u32, targets: Vec<String>) {
        if let Some(l) = self.lock().live.get_mut(&cargo_pid) {
            for t in targets {
                if !l.targets.contains(&t) && l.targets.len() < TARGETS_KEPT {
                    l.targets.push(t);
                }
            }
        }
    }

    /// The checkout a unit of cargo `cargo_pid` is shown under: its own `src`,
    /// else its build's: the first checkout a unit of that cargo named, else the cargo's
    /// working dir (`cwd`, asked once per build). `None`: none known (the caller falls back).
    /// A registry or git unit has no checkout of its own: shown under its build's, never the
    /// folder that holds a shared target dir.
    pub fn checkout(
        &self,
        cargo_pid: u32,
        src: Option<&Path>,
        cwd: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        let mut i = self.lock();
        if !i.checkouts.contains_key(&cargo_pid) && i.checkouts.len() >= LIVE_KEPT {
            // Builds whose cargo could not be watched never finish: start over.
            i.checkouts.clear();
        }
        let e = i
            .checkouts
            .entry(cargo_pid)
            .or_insert_with(|| (if src.is_some() { None } else { cwd() }, false));
        match src {
            Some(s) => {
                if !e.1 {
                    *e = (Some(s.to_path_buf()), true);
                }
                Some(s.to_path_buf())
            }
            None => e.0.clone(),
        }
    }

    /// Cargo `cargo_pid` exited: its unit count joins its key's history.
    pub fn finished(&self, cargo_pid: u32) {
        let mut i = self.lock();
        i.checkouts.remove(&cargo_pid);
        let Some(l) = i.live.remove(&cargo_pid) else {
            return;
        };
        let h = i.hist.entry(l.key).or_default();
        h.units.push_back(l.seen);
        while h.units.len() > RUNS_KEPT {
            h.units.pop_front();
        }
        h.last_ms = u64::try_from(l.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        h.used = now_secs();
        if i.hist.len() > KEYS_KEPT {
            let mut by_age: Vec<(u64, String)> =
                i.hist.iter().map(|(k, h)| (h.used, k.clone())).collect();
            by_age.sort();
            let extra = i.hist.len() - KEYS_KEPT;
            for (_, k) in by_age.into_iter().take(extra) {
                i.hist.remove(&k);
            }
        }
        i.dirty = true;
    }

    /// Cargo `cargo_pid`'s build as shown now (`None`: not a build seen here).
    pub fn shown(&self, cargo_pid: u32) -> Option<Shown> {
        let i = self.lock();
        let l = i.live.get(&cargo_pid)?;
        let hist: Vec<u32> = i
            .hist
            .get(&l.key)
            .map(|h| h.units.iter().copied().collect())
            .unwrap_or_default();
        Some(Shown {
            command: l.command.clone(),
            targets: l.targets.clone(),
            seen: l.seen,
            percent: estimate(l.seen, &hist),
            elapsed_ms: u64::try_from(l.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    /// Save the history if it changed.
    pub fn save(&self) {
        let text = {
            let mut i = self.lock();
            if !i.dirty {
                return;
            }
            i.dirty = false;
            serde_json::to_vec(&i.hist)
        };
        let res = text
            .map_err(std::io::Error::other)
            .and_then(|t| crate::daemon::ingest::write_atomic(&self.path, &t, 0o644));
        if let Err(e) = res {
            self.lock().dirty = true;
            tracing::warn!("saving {}: {e}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every platform says a process's arguments and dir, by which builds find their history.
    #[test]
    fn a_process_says_its_arguments_and_dir() {
        let pid = std::process::id();
        assert_eq!(argv_of(pid), std::env::args().collect::<Vec<_>>());
        let real = |p: &Path| std::fs::canonicalize(p).unwrap();
        let cwd = cwd_of(pid).expect("its dir");
        assert_eq!(real(&cwd), real(&std::env::current_dir().unwrap()));
    }

    /// The median of the last 3, only while within it and the 3 agree within 2x;
    /// never above 99%.
    #[test]
    fn estimate_is_median_of_last_three() {
        assert_eq!(estimate(10, &[]), None, "no history: counts");
        assert_eq!(estimate(10, &[100, 100]), None, "fewer than 3");
        assert_eq!(estimate(71, &[100, 90, 110]), Some(71));
        assert_eq!(
            estimate(100, &[100, 100, 100]),
            Some(99),
            "never 100 before exit"
        );
        assert_eq!(
            estimate(120, &[100, 100, 100]),
            None,
            "past the expected count"
        );
        assert_eq!(
            estimate(5, &[10, 100, 100]),
            None,
            "a clean build then fresh ones"
        );
        assert_eq!(estimate(0, &[40, 40, 40]), Some(0));
    }

    /// A build is shown by what tells it from the others of its checkout, never by a path.
    #[test]
    fn commands_and_dirs_are_short() {
        let text = |c: &str| command_text(&c.split(' ').map(String::from).collect::<Vec<_>>());
        assert_eq!(
            text("/t/bin/cargo --config a.b=['/x'] test --offline -p core -p io -- --nocapture"),
            "test -p core -p io"
        );
        assert_eq!(
            text("cargo --color=auto test --no-run --message-format=json --package=core --lib"),
            "test -p core --lib"
        );
        assert_eq!(
            text("cargo build -p /home/me/core --target-dir /t --release"),
            "build -p core --release"
        );
        assert_eq!(text("cargo +nightly xtask check /home/me"), "xtask check");
        assert_eq!(text("cargo"), "");
        assert_eq!(command_text(&[]), "");
        assert_eq!(dir_text(Path::new("/w/core/target")), "target");
        assert_eq!(dir_text(Path::new("/s/pool/slot-3")), "slot-3");
        assert_eq!(dir_text(Path::new("/s/67/226f0123456789abcd")), "226f0123");
    }

    #[test]
    fn builds_join_their_history_and_persist() {
        let td = tempfile::tempdir().unwrap();
        let p = Progress::open(td.path());
        for (pid, n) in [(10, 40), (11, 40), (12, 44)] {
            assert!(p.seen(pid, || "k".into()));
            for _ in 1..n {
                assert!(!p.seen(pid, || unreachable!()));
            }
            p.finished(pid);
        }
        p.save();
        let p = Progress::open(td.path());
        p.seen(20, || "k".into());
        for _ in 0..19 {
            p.seen(20, || unreachable!());
        }
        let s = p.shown(20).unwrap();
        assert_eq!(s.seen, 20);
        assert_eq!(s.percent, Some(50), "20 of the median 40");
        p.seen(21, || "other".into());
        assert_eq!(p.shown(21).unwrap().percent, None);
        assert_eq!(p.shown(99), None);
    }

    /// A registry or git unit (no checkout of its own) is shown under its
    /// build's checkout: the first one a unit of that cargo named, else the cargo's working
    /// dir; never the folder holding a shared target dir.
    #[test]
    fn units_without_a_checkout_take_their_builds() {
        let td = tempfile::tempdir().unwrap();
        let p = Progress::open(td.path());
        let core = Path::new("/w/core");
        let asked = std::cell::Cell::new(0);
        let cwd = || {
            asked.set(asked.get() + 1);
            Some(PathBuf::from("/w/core/crates/app"))
        };
        // A registry unit first: the cargo's working dir.
        assert_eq!(
            p.checkout(7, None, cwd),
            Some(PathBuf::from("/w/core/crates/app"))
        );
        // A path unit names the checkout: it is the build's from now on.
        assert_eq!(p.checkout(7, Some(core), cwd), Some(core.to_path_buf()));
        assert_eq!(p.checkout(7, None, cwd), Some(core.to_path_buf()));
        assert_eq!(asked.get(), 1, "the working dir is asked once");
        // Another build, no working dir known: the caller's fallback.
        assert_eq!(p.checkout(8, None, || None), None);
        assert_eq!(p.checkout(8, Some(core), || None), Some(core.to_path_buf()));
        p.seen(7, || "k".into());
        p.finished(7);
        assert!(!p.lock().checkouts.contains_key(&7), "forgotten at the end");
    }

    /// A build's platforms: its command's and its units', each once; none for one that names none.
    #[test]
    fn a_build_says_what_it_builds_for() {
        let td = tempfile::tempdir().unwrap();
        let p = Progress::open(td.path());
        p.targets(7, vec!["before".into()]);
        assert!(p.seen(7, || "k".into()));
        assert_eq!(p.shown(7).unwrap().targets, Vec::<String>::new());
        p.targets(7, vec!["a".into(), "b".into()]);
        p.targets(7, vec!["b".into()]);
        p.targets(7, vec![]);
        assert_eq!(p.shown(7).unwrap().targets, ["a", "b"]);
    }

    /// Both platforms read a process's working dir.
    #[cfg(unix)]
    #[test]
    fn cwd_of_this_process() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        let got = cwd_of(std::process::id()).expect("a cwd on macOS and Linux");
        assert_eq!(got.canonicalize().unwrap(), here);
    }

    #[test]
    fn history_is_bounded() {
        let td = tempfile::tempdir().unwrap();
        let p = Progress::open(td.path());
        for pid in 0..(KEYS_KEPT as u32 + 20) {
            p.seen(pid, || format!("k{pid}"));
            p.finished(pid);
        }
        assert_eq!(p.lock().hist.len(), KEYS_KEPT);
    }

    #[test]
    fn key_differs_by_command_line() {
        let a = key(
            Path::new("/c"),
            Path::new("/c/target"),
            &["cargo".into(), "build".into()],
        );
        let b = key(
            Path::new("/c"),
            Path::new("/c/target"),
            &["cargo".into(), "build".into(), "--release".into()],
        );
        assert_ne!(a, b);
        assert_eq!(a.len(), 16);
    }
}
