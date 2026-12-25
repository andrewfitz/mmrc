//! Compiles that run outside mmrc: rustc (and clippy-driver) processes of this user that
//! mmrc's wrapper did not run ([`RAN_BY_MMRC`] is not in their environment) and that run under
//! no mmrc process (the daemon's own jobs, a wrapper's child). A cargo run with an empty
//! `RUSTC_WRAPPER`, and without mmrc's `build.rustc` or with `RUSTC` set, makes them.
//!
//! A compile of another mmrc instance (its `MMRC_DIR` or `MMRC_SOCKET` names another state
//! dir or socket) is that instance's, and not looked at. One bypassed on purpose
//! (`MMRC_DISABLE=1`) is load only, never a problem ([`judge`]).
//!
//! The daemon looks every [`EVERY`] ([`Unmanaged::scan`]). What it finds is:
//! - load: the cores they used over the last look, taken out of the compile slots
//!   ([`Unmanaged::slots_taken`]), so admission and the free slots peers see account for it;
//! - a farm problem naming the dir with the most of them over [`SPAN`]
//!   ([`Unmanaged::problem`]);
//! - rows for `mmrc top` ([`Unmanaged::running`]).
//!
//! A process's dir is its cargo's current dir (the nearest ancestor named `cargo`), else its
//! own. A mmrc between it and that cargo (a wrapper, the daemon) makes it mmrc's.
//!
//! Each OS's process tables give the same: macOS `proc_pidinfo` and `KERN_PROCARGS2`, Linux
//! `/proc`, Windows a process snapshot and each process's environment block (its command line,
//! current dir and environment). On Windows rustup's proxy waits for the toolchain's rustc as
//! its child, so a rustc whose child is a rustc is that proxy and not counted; and mmrc's rustc
//! link is mmrc, though it runs as `rustc.exe`.
//!
//! [`RAN_BY_MMRC`]: crate::rustc_entry::RAN_BY_MMRC

use super::dirlock::AtLock;
use crate::farm::Problem;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How often the daemon looks.
pub const EVERY: Duration = Duration::from_secs(2);
/// The span the problem counts over.
pub const SPAN: Duration = Duration::from_secs(600);
/// A change of the slots taken waits this long after the last one, unless it gives every slot
/// back (each change starts a new jobserver epoch).
pub const HOLD: Duration = Duration::from_secs(10);
/// The executables that compile.
const TOOLS: [&str; 2] = ["rustc", "clippy-driver"];
/// Ancestors looked at for a mmrc or a cargo, at most.
const DEPTH: usize = 32;

/// One compile outside mmrc.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compile {
    pub pid: i32,
    /// Its `--crate-name` (`-` if none).
    pub krate: String,
    /// Its `--target` (`None`: this machine's platform).
    pub target: Option<String>,
    pub dir: PathBuf,
    /// When it was first seen.
    pub since: Instant,
}

/// What a look found of one process: a compile outside mmrc, its start time (a pid reused is
/// another process), its CPU time (ns), and why it ran outside mmrc (`None`: bypassed on
/// purpose, load only).
#[derive(Clone, Debug)]
pub struct Found {
    pub pid: i32,
    pub start: u64,
    pub krate: String,
    /// Its `--target` (`None`: this machine's platform).
    pub target: Option<String>,
    pub dir: PathBuf,
    pub cpu_ns: u64,
    pub cause: Option<String>,
}

/// The mmrc instance that looks: its state dir and socket, and the tag of the grants it
/// issues ([`crate::daemon::handle::grant_id`]).
#[derive(Clone, Debug, Default)]
pub struct Instance {
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub grant_tag: u32,
}

/// How [`judge`] sees a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not a compile outside mmrc.
    Mmrc,
    /// A compile of another mmrc instance: not looked at.
    Elsewhere,
    /// Bypassed on purpose (`MMRC_DISABLE=1`), or under an earlier daemon's grant or the
    /// fallback cap: its load counts, it is no problem.
    Bypassed,
    /// A compile outside mmrc, and what in its environment made it one.
    Outside(String),
}

/// One process as [`outside`] judges it.
#[derive(Debug, Default)]
pub struct Look {
    /// The file name of the executable it runs.
    pub exe_name: String,
    /// Its arguments, `argv[0]` first.
    pub args: Vec<OsString>,
    /// Its environment, `K=V` each.
    pub env: Vec<OsString>,
    /// A mmrc process is among its ancestors below its cargo.
    pub under_mmrc: bool,
    /// The command line of its cargo, else of its parent (empty if not known).
    pub parent: Vec<OsString>,
}

/// Whether `l` is a compile that runs outside mmrc: rustc or clippy-driver, not run by mmrc's
/// wrapper, under no mmrc, and not an info query (`-vV`, `--print`).
pub fn outside(l: &Look) -> bool {
    let marker = format!("{}=1", crate::rustc_entry::RAN_BY_MMRC);
    TOOLS.contains(&l.exe_name.as_str())
        && !l.under_mmrc
        && !l
            .env
            .iter()
            .any(|e| e.as_encoded_bytes() == marker.as_bytes())
        && !crate::wrapper::info_only(l.args.get(1..).unwrap_or_default())
}

/// The variables a cause names, as they were set.
const CAUSE_VARS: [&str; 5] = [
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_HOME",
];

/// The longest parent command a cause quotes, in characters.
const PARENT_MAX: usize = 160;

/// The value of `k` in `env` (`K=V` each), if set.
fn var<'a>(env: &'a [OsString], k: &str) -> Option<&'a OsStr> {
    env.iter().find_map(|e| {
        let b = e.as_encoded_bytes();
        let rest = b.strip_prefix(k.as_bytes())?.strip_prefix(b"=")?;
        // SAFETY: `rest` is a suffix of `e`'s encoded bytes after an ASCII `=`.
        Some(unsafe { OsStr::from_encoded_bytes_unchecked(rest) })
    })
}

/// How `l` is seen by the instance `own`: a compile outside mmrc ([`outside`]) is mmrc's
/// after all when it runs under a grant `own` issued (its `MMRC_GRANT`: rustdoc's doctests,
/// a build script's or a test's own rustc, on the admitted work's tokens); it belongs to
/// another instance when its `MMRC_DIR` or `MMRC_SOCKET` names another state dir or socket
/// than `own`'s, or when it runs under mmrc's own test harness (`MMRC_TEST_PARENT`) without
/// naming `own`'s state dir; else its load alone counts when it was bypassed on purpose with
/// `MMRC_DISABLE=1`, or runs under a grant of a daemon before `own` (an upgrade while its
/// tests ran) or under the fallback cap ([`crate::wrapper::fallback::SLOT_ENV`]), whose tokens
/// `own` does not hold; else it is outside mmrc, for the cause [`cause`] gives.
pub fn judge(l: &Look, own: &Instance) -> Verdict {
    if !outside(l) {
        return Verdict::Mmrc;
    }
    let grant =
        var(&l.env, crate::daemon::handle::GRANT_ENV).and_then(|v| v.to_str()?.parse::<u64>().ok());
    if grant.is_some_and(|g| crate::daemon::handle::slot_of_grant(own.grant_tag, g).is_some()) {
        return Verdict::Mmrc;
    }
    let other = |k: &str, mine: &Path| {
        var(&l.env, k)
            .filter(|v| !v.is_empty())
            .is_some_and(|v| !same_path(Path::new(v), mine))
    };
    let mine = var(&l.env, "MMRC_DIR").is_some_and(|v| same_path(Path::new(v), &own.dir));
    let under_test = !mine && var(&l.env, "MMRC_TEST_PARENT").is_some_and(|v| !v.is_empty());
    if under_test || other("MMRC_DIR", &own.dir) || other("MMRC_SOCKET", &own.socket) {
        return Verdict::Elsewhere;
    }
    let capped = var(&l.env, crate::wrapper::fallback::SLOT_ENV).is_some_and(|v| !v.is_empty());
    if grant.is_some() || capped || var(&l.env, "MMRC_DISABLE").is_some_and(|v| v == "1") {
        return Verdict::Bypassed;
    }
    Verdict::Outside(cause(l))
}

/// Whether `a` and `b` name the same file (as given, else resolved).
fn same_path(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

/// What in `l`'s environment ran it outside mmrc: the variables of [`CAUSE_VARS`] it has, as
/// set (each value in plain double quotes, unescaped, so the farm's scrub finds the paths in
/// it); a clippy-driver given rustc as its first argument was run by `cargo clippy` with no
/// rustc wrapper; then the parent's command.
pub fn cause(l: &Look) -> String {
    let mut parts: Vec<String> = Vec::new();
    for k in CAUSE_VARS {
        if let Some(v) = var(&l.env, k) {
            parts.push(format!("{k}=\"{}\"", v.to_string_lossy()));
        }
    }
    let wrapper = var(&l.env, "RUSTC_WRAPPER");
    let as_workspace_wrapper = l.exe_name == "clippy-driver"
        && l.args
            .get(1)
            .and_then(|a| Path::new(a).file_stem())
            .is_some_and(|s| s == "rustc");
    let mut text = if parts.is_empty() {
        "no RUSTC_WRAPPER, RUSTC or CARGO_HOME set".to_string()
    } else {
        parts.join(" ")
    };
    if as_workspace_wrapper && wrapper.is_none_or(|w| w.is_empty()) {
        text.push_str(": cargo clippy runs clippy-driver itself when RUSTC_WRAPPER is empty");
    }
    if let Some(program) = l.parent.first() {
        // The program's name (without Windows's `.exe`) and its first argument that is no
        // flag, when that is a plain word (a subcommand): other arguments can hold secrets.
        let name = crate::sys::fs::program_name(program).map_or_else(
            || {
                Path::new(program)
                    .file_name()
                    .map_or_else(|| program.to_string_lossy(), |n| n.to_string_lossy())
                    .into_owned()
            },
            str::to_string,
        );
        let mut cmd = name;
        if let Some(sub) = (l.parent.iter().skip(1))
            .map(|a| a.to_string_lossy())
            .find(|a| !a.starts_with('-'))
            .filter(|a| {
                a.len() <= 32
                    && a.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            cmd.push(' ');
            cmd.push_str(&sub);
        }
        if cmd.chars().count() > PARENT_MAX {
            cmd = cmd.chars().take(PARENT_MAX).collect::<String>() + "…";
        }
        text.push_str(&format!("; run by `{cmd}`"));
    }
    text
}

/// The `--crate-name` of `args` (`-` if none).
fn crate_name(args: &[OsString]) -> String {
    let mut it = args.iter().map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        if a == "--crate-name" {
            return it.next().map_or("-".into(), |n| n.into_owned());
        }
        if let Some(n) = a.strip_prefix("--crate-name=") {
            return n.to_string();
        }
    }
    "-".into()
}

/// The platform rustc's arguments `args` name.
fn target_of(args: &[OsString]) -> Option<String> {
    let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    crate::args::targets_of(&args).pop()
}

/// Dirs remembered as logged at most; then each is logged again.
const LOGGED_MAX: usize = 1000;

#[derive(Default)]
struct Inner {
    /// The compiles of the last look, by (pid, start).
    now: HashMap<(i32, u64), (Compile, u64)>,
    /// When the last look was.
    at: Option<Instant>,
    /// Each compile seen over [`SPAN`], once: when first seen, and its dir.
    seen: VecDeque<(Instant, PathBuf)>,
    /// The cause of the last compile seen in each dir of `seen`.
    causes: HashMap<PathBuf, String>,
    /// Dirs logged already.
    logged: HashSet<PathBuf>,
    /// The cores they used over the last look.
    cores: u32,
    /// The slots taken for them, and when that last changed.
    taken: u32,
    changed: Option<Instant>,
    /// The cargos with a build dir's lock open at the last look.
    at_lock: Vec<AtLock>,
}

/// The daemon's record of compiles outside mmrc.
#[derive(Default)]
pub struct Unmanaged {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Unmanaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unmanaged")
    }
}

impl Unmanaged {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Look at this machine's processes now (only those whose dir is under `under`, if
    /// given) as instance `own` and record what is found.
    pub fn scan(&self, under: Option<&Path>, own: &Instance) {
        // Process dirs are read resolved (`/private/var` for `/var` on macOS).
        let under = under.map(|u| {
            u.canonicalize()
                .map_or_else(|_| u.to_path_buf(), |c| crate::sys::fs::simplified(&c))
        });
        let (found, at_lock) = sys_scan(under.as_deref(), own);
        self.record_locks(at_lock);
        self.record(Instant::now(), found);
    }

    /// Record the cargos with a build dir's lock open at this look, each since it was first
    /// seen so.
    fn record_locks(&self, mut now: Vec<AtLock>) {
        let mut g = self.lock();
        for c in &mut now {
            let same = |b: &&AtLock| (b.pid, b.start) == (c.pid, c.start);
            if let Some(since) = g.at_lock.iter().find(same).map(|b| b.since) {
                c.since = since;
            }
        }
        g.at_lock = now;
    }

    /// The cargos with a build dir's lock open at the last look.
    pub fn at_lock(&self) -> Vec<AtLock> {
        self.lock().at_lock.clone()
    }

    /// Record a look at `now` that found `found`.
    pub fn record(&self, now: Instant, found: Vec<Found>) {
        let mut g = self.lock();
        let wall = g.at.map(|a| now.saturating_duration_since(a));
        let wall_ns = wall.map_or(0, |w| u64::try_from(w.as_nanos()).unwrap_or(u64::MAX));
        let mut used_ns: u64 = 0;
        let mut next = HashMap::new();
        for f in found {
            let key = (f.pid, f.start);
            let c = match g.now.get(&key) {
                Some((c, before)) => {
                    used_ns = used_ns.saturating_add(f.cpu_ns.saturating_sub(*before));
                    c.clone()
                }
                None => {
                    // Started since the last look, as short compiles always are; one that ran
                    // unseen before counts a core at most.
                    used_ns = used_ns.saturating_add(f.cpu_ns.min(wall_ns));
                    if let Some(cause) = &f.cause {
                        g.seen.push_back((now, f.dir.clone()));
                        g.causes.insert(f.dir.clone(), cause.clone());
                        if g.logged.len() >= LOGGED_MAX {
                            g.logged.clear();
                        }
                        if g.logged.insert(f.dir.clone()) {
                            tracing::warn!(
                                "rustc outside mmrc in {} (crate {}, pid {}): {cause}",
                                f.dir.display(),
                                f.krate,
                                f.pid
                            );
                        }
                    }
                    Compile {
                        pid: f.pid,
                        krate: f.krate,
                        target: f.target,
                        dir: f.dir,
                        since: now,
                    }
                }
            };
            next.insert(key, (c, f.cpu_ns));
        }
        g.now = next;
        g.at = Some(now);
        while g
            .seen
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > SPAN)
        {
            g.seen.pop_front();
        }
        let Inner { seen, causes, .. } = &mut *g;
        causes.retain(|d, _| seen.iter().any(|(_, s)| s == d));
        g.cores = match wall {
            Some(w) if !w.is_zero() && !g.now.is_empty() => {
                u32::try_from(used_ns.saturating_add(wall_ns / 2) / wall_ns).unwrap_or(u32::MAX)
            }
            _ => 0,
        };
        let want = g.cores;
        let due = g
            .changed
            .is_none_or(|c| now.saturating_duration_since(c) >= HOLD);
        if want != g.taken && (want == 0 || due) {
            g.taken = want;
            g.changed = Some(now);
        }
    }

    /// The compile slots their load takes now.
    pub fn slots_taken(&self) -> u32 {
        self.lock().taken
    }

    /// The compiles outside mmrc running at the last look, oldest first (those bypassed on
    /// purpose too).
    pub fn running(&self) -> Vec<Compile> {
        let mut v: Vec<Compile> = self.lock().now.values().map(|(c, _)| c.clone()).collect();
        v.sort_by_key(|c| (c.since, c.pid));
        v
    }

    /// The farm problem, as of `now`: how many compiles ran outside mmrc over [`SPAN`], in
    /// the dir with the most of them (and how many elsewhere); `None` if none did.
    pub fn problem(&self, now: Instant) -> Option<Problem> {
        let g = self.lock();
        let mut per: HashMap<&Path, u32> = HashMap::new();
        for (t, d) in &g.seen {
            if now.saturating_duration_since(*t) <= SPAN {
                *per.entry(d.as_path()).or_default() += 1;
            }
        }
        let (dir, n) = per
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(d, n)| (*d, *n))?;
        let rest: u32 = per.values().sum::<u32>() - n;
        let cause = g.causes.get(dir).map_or("", String::as_str);
        let mut text = format!(
            "{n} rustc process{} ran outside mmrc in {} ({cause})",
            if n == 1 { "" } else { "es" },
            dir.display()
        );
        if rest > 0 {
            text.push_str(&format!(
                "; {rest} more in {} other dir{}",
                per.len() - 1,
                if per.len() == 2 { "" } else { "s" }
            ));
        }
        Some(Problem {
            code: "outside_mmrc".into(),
            text,
            fix: "never clear RUSTC_WRAPPER or set RUSTC for cargo (MMRC_DISABLE=1 is the one \
                  way to bypass mmrc); `mmrc setup` makes an empty RUSTC_WRAPPER still go \
                  through mmrc, except for cargo clippy's own crates"
                .into(),
        })
    }
}

/// Every compile outside mmrc on this machine now (of this user; with `under`, only those
/// whose dir is under it), and every cargo with a build dir lock open.
#[cfg(windows)]
fn sys_scan(under: Option<&Path>, own: &Instance) -> (Vec<Found>, Vec<AtLock>) {
    use crate::sys::winproc;
    let me = crate::sys::pid();
    let all = winproc::snapshot();
    let tool = |n: &std::ffi::OsStr| -> Option<String> {
        crate::sys::fs::program_name(n)
            .filter(|n| TOOLS.contains(n))
            .map(str::to_string)
    };
    let parents: HashMap<i32, (i32, OsString)> = all
        .iter()
        .map(|e| (e.pid, (e.parent, e.name.clone())))
        .collect();
    let ours = MmrcImages::now();
    let mut out = Vec::new();
    for e in &all {
        if e.pid <= 0 || e.pid == me {
            continue;
        }
        let Some(exe_name) = tool(&e.name) else {
            continue;
        };
        // rustup's proxy, which waits for the toolchain's rustc (its child).
        if all
            .iter()
            .any(|c| c.parent == e.pid && c.pid != e.pid && tool(&c.name).is_some())
        {
            continue;
        }
        if !crate::sys::same_user(e.pid) {
            continue;
        }
        if winproc::image_path(e.pid).is_some_and(|p| ours.is(&p)) {
            continue;
        }
        let Some(block) = winproc::block(e.pid, true) else {
            continue;
        };
        let (under_mmrc, cargo) = ancestry(e.pid, me, &|p| {
            let parent = parents.get(&p)?.0;
            let name = parents.get(&parent).map(|(_, n)| n.clone());
            Some((parent, name.unwrap_or_default()))
        });
        let mut look = Look {
            exe_name,
            args: block.args,
            env: block.env,
            under_mmrc,
            parent: Vec::new(),
        };
        if !outside(&look) {
            continue;
        }
        let parent = cargo.or_else(|| parents.get(&e.pid).map(|(p, _)| *p));
        look.parent = parent
            .and_then(|p| winproc::block(p, false))
            .map(|b| b.args)
            .unwrap_or_default();
        let cause = match judge(&look, own) {
            Verdict::Mmrc | Verdict::Elsewhere => continue,
            Verdict::Bypassed => None,
            Verdict::Outside(c) => Some(c),
        };
        let cargo_cwd = cargo
            .and_then(|c| winproc::block(c, false))
            .and_then(|b| b.cwd);
        let Some(dir) = cargo_cwd.or(block.cwd) else {
            continue;
        };
        if under.is_some_and(|u| !crate::sys::fs::simplified(&dir).starts_with(u)) {
            continue;
        }
        let Some((_, start)) = super::procwatch::parent_and_start(e.pid) else {
            continue;
        };
        let Some(cpu_ns) = super::procwatch::sample_cpu(e.pid) else {
            continue;
        };
        out.push(Found {
            pid: e.pid,
            start,
            krate: crate_name(look.args.get(1..).unwrap_or_default()),
            target: target_of(&look.args),
            dir,
            cpu_ns,
            cause,
        });
    }
    // A cargo that waits for a build dir is not looked for on Windows.
    (out, Vec::new())
}

/// What tells a process that runs mmrc under another name (Windows: the rustc link, a hard
/// link to mmrc named `rustc.exe`): the link's path, and the files of the link and of the
/// mmrc binaries a link may be made to.
#[cfg(windows)]
struct MmrcImages {
    link: Option<PathBuf>,
    ids: Vec<(u64, u64)>,
}

#[cfg(windows)]
impl MmrcImages {
    fn now() -> MmrcImages {
        let link = crate::rustc_entry::link_path();
        let mut ids: Vec<(u64, u64)> = [Some(link.clone()), crate::service::program().ok()]
            .into_iter()
            .flatten()
            .filter_map(|p| crate::sys::fs::file_id(&p).ok())
            .collect();
        ids.dedup();
        MmrcImages {
            link: std::fs::canonicalize(&link).ok(),
            ids,
        }
    }

    /// Whether executable `p` is mmrc.
    fn is(&self, p: &Path) -> bool {
        crate::sys::fs::program_name(p.as_os_str()).is_some_and(|n| n == "mmrc")
            || std::fs::canonicalize(p).is_ok_and(|c| Some(&c) == self.link.as_ref())
            || crate::sys::fs::file_id(p).is_ok_and(|id| self.ids.contains(&id))
    }
}

/// Every compile outside mmrc on this machine now (of this user; with `under`, only those
/// whose dir is under it), and every cargo with a build dir lock open.
#[cfg(unix)]
fn sys_scan(under: Option<&Path>, own: &Instance) -> (Vec<Found>, Vec<AtLock>) {
    // SAFETY: getuid and getpid cannot fail.
    let (uid, me) = unsafe { (libc::getuid(), libc::getpid()) };
    let mut out = Vec::new();
    let mut at_lock = Vec::new();
    for pid in sys::all_pids() {
        if pid <= 0 || pid == me || !sys::may_be_tool(pid, uid) {
            continue;
        }
        let Some(exe) = sys::exe(pid) else {
            continue;
        };
        let exe_name = exe
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if exe_name == "cargo"
            && sys::uid(pid) == Some(uid)
            && let Some(target) = super::dirlock::at_lock(pid)
            && let Some(dir) = sys::cwd(pid)
            && under.is_none_or(|u| dir.starts_with(u))
            && let Some((_, start)) = super::procwatch::parent_and_start(pid)
        {
            let args = sys::args_env(pid).map_or_else(Vec::new, |(a, _)| a);
            at_lock.push(AtLock {
                pid: pid as u32,
                start,
                dir,
                target,
                args: (args.iter())
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect(),
                since: Instant::now(),
            });
        }
        if !TOOLS.contains(&exe_name.as_str()) || sys::uid(pid) != Some(uid) {
            continue;
        }
        let Some((args, env)) = sys::args_env(pid) else {
            continue;
        };
        let (under_mmrc, cargo) = ancestry(pid, me, &|p| {
            let (parent, _) = super::procwatch::parent_and_start(p)?;
            let name = sys::exe(parent).and_then(|e| e.file_name().map(|n| n.to_owned()));
            Some((parent, name.unwrap_or_default()))
        });
        let mut look = Look {
            exe_name,
            args,
            env,
            under_mmrc,
            parent: Vec::new(),
        };
        if !outside(&look) {
            continue;
        }
        let parent = cargo.or_else(|| super::procwatch::parent_and_start(pid).map(|(p, _)| p));
        look.parent = parent
            .and_then(sys::args_env)
            .map(|(a, _)| a)
            .unwrap_or_default();
        let cause = match judge(&look, own) {
            Verdict::Mmrc | Verdict::Elsewhere => continue,
            Verdict::Bypassed => None,
            Verdict::Outside(c) => Some(c),
        };
        let Some(dir) = cargo.and_then(sys::cwd).or_else(|| sys::cwd(pid)) else {
            continue;
        };
        if under.is_some_and(|u| !dir.starts_with(u)) {
            continue;
        }
        let Some((_, start)) = super::procwatch::parent_and_start(pid) else {
            continue;
        };
        let Some(cpu_ns) = sys::cpu_ns(pid) else {
            continue;
        };
        out.push(Found {
            pid,
            start,
            krate: crate_name(look.args.get(1..).unwrap_or_default()),
            target: target_of(&look.args),
            dir,
            cpu_ns,
            cause,
        });
    }
    (out, at_lock)
}

/// Whether `pid` runs under a mmrc process (this daemon, or a binary named `mmrc`, or on
/// Windows `mmrc-daemon` or `mmrc-old-…`, the daemon's copies) below its nearest ancestor named `cargo`, and
/// that cargo. A mmrc above the cargo (`mmrc cargo`) does not make the compile mmrc's.
/// `parent_of` gives a process's parent and the file name of the parent's executable.
fn ancestry(
    pid: crate::sys::Pid,
    me: crate::sys::Pid,
    parent_of: &dyn Fn(crate::sys::Pid) -> Option<(crate::sys::Pid, OsString)>,
) -> (bool, Option<crate::sys::Pid>) {
    let mut p = pid;
    for _ in 0..DEPTH {
        let Some((parent, name)) = parent_of(p) else {
            break;
        };
        if parent <= 1 || parent == p {
            break;
        }
        if parent == me {
            return (true, None);
        }
        match crate::sys::fs::program_name(&name) {
            Some(n) if n == "mmrc" || (cfg!(windows) && n.starts_with("mmrc-")) => {
                return (true, None);
            }
            Some("cargo") => return (false, Some(parent)),
            _ => {}
        }
        p = parent;
    }
    (false, None)
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    pub(super) use crate::daemon::procwatch::all_pids;

    /// Whether `pid` is `uid`'s and was started as cargo or a compiler: most processes are
    /// neither, and asking for an executable's path costs five times as much.
    pub(super) fn may_be_tool(pid: libc::pid_t, uid: libc::uid_t) -> bool {
        bsdinfo(pid).is_some_and(|b| {
            let name: Vec<u8> = (b.pbi_comm.iter())
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            b.pbi_uid == uid
                && (name == b"cargo" || super::TOOLS.iter().any(|t| t.as_bytes() == name))
        })
    }

    pub(super) fn exe(pid: libc::pid_t) -> Option<PathBuf> {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: writes at most the buffer's size; returns the length written.
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        let n = usize::try_from(n).ok().filter(|&n| n > 0)?;
        buf.truncate(n);
        Some(PathBuf::from(OsString::from_vec(buf)))
    }

    fn bsdinfo(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
        // SAFETY: proc_pidinfo writes at most `size` bytes into the zeroed struct.
        unsafe {
            let mut bi: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut bi as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            (n == size).then_some(bi)
        }
    }

    pub(super) fn uid(pid: libc::pid_t) -> Option<libc::uid_t> {
        bsdinfo(pid).map(|b| b.pbi_uid)
    }

    pub(super) fn cpu_ns(pid: libc::pid_t) -> Option<u64> {
        crate::daemon::procwatch::sample_cpu(pid)
    }

    pub(super) fn cwd(pid: libc::pid_t) -> Option<PathBuf> {
        // SAFETY: as in `bsdinfo`.
        let vi = unsafe {
            let mut vi: libc::proc_vnodepathinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            let n = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut vi as *mut libc::proc_vnodepathinfo).cast(),
                size,
            );
            if n != size {
                return None;
            }
            vi
        };
        let bytes: Vec<u8> = vi
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes)))
    }

    /// `KERN_PROCARGS2`: argc, the exec path, then argc arguments and the environment, each
    /// NUL-terminated.
    pub(super) fn args_env(pid: libc::pid_t) -> Option<(Vec<OsString>, Vec<OsString>)> {
        let mut max: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        // SAFETY: reads one int into `max`.
        let ok = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut max as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        let max = usize::try_from(max).ok().filter(|_| ok)?;
        let mut buf = vec![0u8; max];
        let mut len = max;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: writes at most `len` bytes into `buf` and the length written into `len`.
        let ok = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if !ok {
            return None;
        }
        buf.truncate(len);
        super::parse_procargs2(&buf)
    }
}

/// `KERN_PROCARGS2`'s layout (a native-endian int argc, the exec path, NUL padding, then argc
/// arguments and the environment strings, each NUL-terminated): (arguments, environment).
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2(buf: &[u8]) -> Option<(Vec<OsString>, Vec<OsString>)> {
    use std::os::unix::ffi::OsStringExt;
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &buf[4..];
    let path_end = rest.iter().position(|&b| b == 0)?;
    let mut i = path_end;
    while rest.get(i) == Some(&0) {
        i += 1;
    }
    let mut strings = rest[i..]
        .split(|&b| b == 0)
        .map(|s| OsString::from_vec(s.to_vec()));
    let args: Vec<OsString> = strings.by_ref().take(argc).collect();
    let env: Vec<OsString> = strings.take_while(|s| !s.is_empty()).collect();
    Some((args, env))
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    pub(super) fn all_pids() -> Vec<libc::pid_t> {
        let Ok(rd) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        rd.flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect()
    }

    /// Every process may be one: its executable's path is a link to read.
    pub(super) fn may_be_tool(_pid: libc::pid_t, _uid: libc::uid_t) -> bool {
        true
    }

    pub(super) fn exe(pid: libc::pid_t) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    pub(super) fn uid(pid: libc::pid_t) -> Option<libc::uid_t> {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(format!("/proc/{pid}"))
            .ok()
            .map(|m| m.uid())
    }

    pub(super) fn cpu_ns(pid: libc::pid_t) -> Option<u64> {
        crate::daemon::procwatch::sample_cpu(pid)
    }

    pub(super) fn cwd(pid: libc::pid_t) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    pub(super) fn args_env(pid: libc::pid_t) -> Option<(Vec<OsString>, Vec<OsString>)> {
        let split = |b: Vec<u8>| -> Vec<OsString> {
            b.split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| OsString::from_vec(s.to_vec()))
                .collect()
        };
        let args = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        Some((split(args), split(env)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    fn look(exe: &str, args: &[&str], env: &[&str], under_mmrc: bool) -> Look {
        Look {
            exe_name: exe.into(),
            args: os(args),
            env: os(env),
            under_mmrc,
            parent: Vec::new(),
        }
    }

    /// Another instance's compiles are not looked at; one bypassed on purpose is load only;
    /// the rest name what in their environment ran them outside mmrc, and their parent.
    #[test]
    fn judged_by_instance_bypass_and_cause() {
        let d = tempfile::tempdir().unwrap();
        let own = Instance {
            dir: d.path().join("state"),
            socket: d.path().join("state/daemon.sock"),
            grant_tag: 7,
        };
        std::fs::create_dir_all(&own.dir).unwrap();
        let compile = ["rustc", "--crate-name", "foo", "src/lib.rs"];
        let mine = format!("MMRC_DIR={}", own.dir.display());
        let other_dir = format!("MMRC_DIR={}", d.path().join("other").display());
        let other_sock = format!("MMRC_SOCKET={}", d.path().join("o.sock").display());
        let j = |env: &[&str]| judge(&look("rustc", &compile, env, false), &own);
        assert_eq!(j(&[&other_dir, "RUSTC_WRAPPER="]), Verdict::Elsewhere);
        assert_eq!(j(&[&other_sock]), Verdict::Elsewhere);
        assert_eq!(
            j(&["MMRC_TEST_PARENT=42", "RUSTC_WRAPPER="]),
            Verdict::Elsewhere
        );
        assert_eq!(
            j(&["MMRC_TEST_PARENT=42", &mine, "RUSTC_WRAPPER="]),
            Verdict::Outside("RUSTC_WRAPPER=\"\"".into())
        );
        assert_eq!(
            j(&["MMRC_TEST_PARENT=", "RUSTC_WRAPPER="]),
            Verdict::Outside("RUSTC_WRAPPER=\"\"".into())
        );
        assert_eq!(j(&["MMRC_DISABLE=1"]), Verdict::Bypassed);
        assert_eq!(j(&["MMRC_WRAPPED=1", &other_dir]), Verdict::Mmrc);
        // Under a grant of this instance (rustdoc's doctests, admitted work's own rustc):
        // mmrc's. Under one of the daemon before it: load only. Garbage says nothing.
        let mine_grant = format!(
            "MMRC_GRANT={}",
            crate::daemon::handle::grant_id(own.grant_tag, 3)
        );
        let earlier_grant = format!("MMRC_GRANT={}", crate::daemon::handle::grant_id(8, 3));
        assert_eq!(j(&[&mine_grant, "RUSTC_WRAPPER="]), Verdict::Mmrc);
        assert_eq!(j(&[&earlier_grant, "RUSTC_WRAPPER="]), Verdict::Bypassed);
        assert_eq!(j(&[&earlier_grant, &other_dir]), Verdict::Elsewhere);
        // Admitted work that ran under the fallback cap.
        let capped = ["MMRC_FALLBACK_SLOT=2:7", "RUSTC_WRAPPER="];
        assert_eq!(j(&capped), Verdict::Bypassed);
        assert_eq!(
            j(&["MMRC_GRANT=x", "RUSTC_WRAPPER="]),
            Verdict::Outside("RUSTC_WRAPPER=\"\"".into())
        );
        assert_eq!(
            j(&[&mine, "RUSTC_WRAPPER=", "CARGO_HOME=/h/.cargo", "PATH=/bin"]),
            Verdict::Outside("RUSTC_WRAPPER=\"\" CARGO_HOME=\"/h/.cargo\"".into())
        );
        assert_eq!(
            j(&["MMRC_DISABLE=0", "RUSTC=/r/rustc"]),
            Verdict::Outside("RUSTC=\"/r/rustc\"".into())
        );
        // Values as set: a Windows path's backslashes are not escaped.
        assert_eq!(
            j(&[r"CARGO_HOME=C:\Users\dave\.cargo"]),
            Verdict::Outside(r#"CARGO_HOME="C:\Users\dave\.cargo""#.into())
        );
        assert_eq!(
            j(&[]),
            Verdict::Outside("no RUSTC_WRAPPER, RUSTC or CARGO_HOME set".into())
        );
        let mut clippy = look(
            "clippy-driver",
            &["clippy-driver", "/m/libexec/rustc", "--crate-name", "foo"],
            &["RUSTC_WRAPPER=", "RUSTC_WORKSPACE_WRAPPER=/t/clippy-driver"],
            false,
        );
        clippy.parent = os(&["/bin/cargo", "--locked", "clippy", "--token=s3cret"]);
        assert_eq!(
            judge(&clippy, &own),
            Verdict::Outside(
                "RUSTC_WRAPPER=\"\" RUSTC_WORKSPACE_WRAPPER=\"/t/clippy-driver\": cargo clippy \
                 runs clippy-driver itself when RUSTC_WRAPPER is empty; run by `cargo clippy`"
                    .into()
            )
        );
        clippy.parent = vec![OsString::from("x".repeat(300))];
        let Verdict::Outside(c) = judge(&clippy, &own) else {
            panic!()
        };
        assert!(
            c.ends_with(&format!("`{}…`", "x".repeat(PARENT_MAX))),
            "{c}"
        );
    }

    #[test]
    fn judged_outside_only_when_neither_run_by_nor_under_mmrc() {
        let compile = ["rustc", "--crate-name", "foo", "src/lib.rs"];
        assert!(outside(&look(
            "rustc",
            &compile,
            &["RUSTC_WRAPPER="],
            false
        )));
        assert!(outside(&look("clippy-driver", &compile, &[], false)));
        assert!(!outside(&look(
            "rustc",
            &compile,
            &["MMRC_WRAPPED=1"],
            false
        )));
        assert!(!outside(&look("rustc", &compile, &[], true)));
        assert!(!outside(&look("rustc", &["rustc", "-vV"], &[], false)));
        assert!(!outside(&look(
            "rustc",
            &["rustc", "-", "--print=cfg", "--crate-name", "___"],
            &[],
            false
        )));
        assert!(!outside(&look("cargo", &compile, &[], false)));
        assert!(!outside(&look("mmrc", &compile, &[], false)));
    }

    /// The nearest cargo above a compile is its cargo; a mmrc (or the daemon) between them
    /// makes it mmrc's, one above the cargo does not.
    #[test]
    fn ancestry_finds_the_cargo_and_a_mmrc_below_it() {
        let exe = |n: &str| OsString::from(crate::sys::fs::exe_name(n));
        let tree = |links: Vec<(i32, i32, OsString)>| {
            move |p: i32| {
                links
                    .iter()
                    .find(|(c, _, _)| *c == p)
                    .map(|(_, parent, name)| (*parent, name.clone()))
            }
        };
        // 10 rustc <- 9 cargo <- 8 mmrc (`mmrc cargo`).
        let t = tree(vec![
            (10, 9, exe("cargo")),
            (9, 8, exe("mmrc")),
            (8, 2, exe("zsh")),
        ]);
        assert_eq!(ancestry(10, 99, &t), (false, Some(9)));
        // 10 rustc <- 9 mmrc (the wrapper) <- 8 cargo.
        let t = tree(vec![(10, 9, exe("mmrc")), (9, 8, exe("cargo"))]);
        assert_eq!(ancestry(10, 99, &t), (true, None));
        // A job of this daemon.
        let t = tree(vec![(10, 99, exe("whatever"))]);
        assert_eq!(ancestry(10, 99, &t), (true, None));
        // No cargo at all.
        let t = tree(vec![(10, 5, exe("sh")), (5, 1, exe("init"))]);
        assert_eq!(ancestry(10, 99, &t), (false, None));
    }

    #[cfg(unix)]
    #[test]
    fn procargs2_parsed() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend_from_slice(b"/x/rustc\0\0\0\0rustc\0--crate-name\0A=1\0B=\0\0\0junk");
        let (args, env) = parse_procargs2(&b).unwrap();
        assert_eq!(args, os(&["rustc", "--crate-name"]));
        assert_eq!(env, os(&["A=1", "B="]));
        assert_eq!(crate_name(&os(&["--crate-name", "foo"])), "foo");
        assert_eq!(crate_name(&os(&["--crate-name=bar"])), "bar");
    }

    fn found(pid: i32, dir: &str, cpu_s: u64) -> Found {
        Found {
            pid,
            start: 7,
            krate: format!("c{pid}"),
            target: None,
            dir: PathBuf::from(dir),
            cpu_ns: cpu_s * 1_000_000_000,
            cause: Some(format!("RUSTC_WRAPPER=\"\"; run by `cargo build` in {dir}")),
        }
    }

    /// Each process counts once over the span, in its dir; the dir with the most is named.
    #[test]
    fn problem_counts_each_process_once_per_span() {
        let u = Unmanaged::default();
        let t0 = Instant::now();
        assert_eq!(u.problem(t0), None);
        u.record(t0, vec![found(1, "/w/a", 0), found(2, "/w/a", 0)]);
        u.record(t0 + EVERY, vec![found(1, "/w/a", 1), found(3, "/w/b", 0)]);
        let p = u.problem(t0 + EVERY).unwrap();
        assert_eq!(p.code, "outside_mmrc");
        assert_eq!(
            p.text,
            "2 rustc processes ran outside mmrc in /w/a (RUSTC_WRAPPER=\"\"; run by `cargo \
             build` in /w/a); 1 more in 1 other dir"
        );
        assert!(p.fix.contains("MMRC_DISABLE=1"), "{}", p.fix);
        let rows = u.running();
        assert_eq!(rows.iter().map(|c| c.pid).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(rows[0].krate, "c1");
        // Bypassed on purpose: a row, never counted.
        let mut off = found(4, "/w/c", 0);
        off.cause = None;
        u.record(t0 + 2 * EVERY, vec![off]);
        assert_eq!(u.running().len(), 1);
        assert!(!u.problem(t0 + 2 * EVERY).unwrap().text.contains("/w/c"));
        u.record(t0 + 2 * EVERY, Vec::new());
        assert!(u.running().is_empty());
        assert!(
            u.problem(t0 + 2 * EVERY).is_some(),
            "said for the whole span"
        );
        assert_eq!(u.problem(t0 + SPAN + 3 * EVERY), None);
    }

    /// Their CPU over a look is the slots taken; a change waits [`HOLD`] unless all are back.
    #[test]
    fn load_takes_slots_and_gives_them_back() {
        let u = Unmanaged::default();
        let t0 = Instant::now();
        u.record(t0, vec![found(1, "/w", 0), found(2, "/w", 0)]);
        assert_eq!(u.slots_taken(), 0, "no CPU measured yet");
        // 2 s of wall, each used 2 s of CPU: 2 cores.
        u.record(t0 + EVERY, vec![found(1, "/w", 2), found(2, "/w", 2)]);
        assert_eq!(u.slots_taken(), 2);
        // 3 cores now, but within HOLD of the last change.
        u.record(t0 + 2 * EVERY, vec![found(1, "/w", 5), found(2, "/w", 5)]);
        assert_eq!(u.slots_taken(), 2);
        u.record(
            t0 + 2 * EVERY + HOLD,
            vec![found(1, "/w", 25), found(2, "/w", 25)],
        );
        assert_eq!(u.slots_taken(), 4);
        u.record(t0 + 3 * EVERY + HOLD, Vec::new());
        assert_eq!(u.slots_taken(), 0, "all back at once");
    }

    /// A build of compiles that each start and end between two looks loads the machine too.
    #[test]
    fn short_compiles_take_slots() {
        let u = Unmanaged::default();
        let t0 = Instant::now();
        // The first look can't tell when they used it.
        u.record(t0, vec![found(1, "/w", 1), found(2, "/w", 1)]);
        assert_eq!(u.slots_taken(), 0);
        u.record(
            t0 + EVERY,
            vec![found(3, "/w", 1), found(4, "/w", 1), found(5, "/w", 600)],
        );
        assert_eq!(u.slots_taken(), 2, "half a core each, and one at most");
    }
}
