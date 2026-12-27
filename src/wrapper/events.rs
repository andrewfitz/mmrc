//! Wrapper-side events: every compile the wrapper runs outside the
//! daemon's admission, every reconnect and every wait for a fallback slot is one line appended
//! to `<dir>/wrapper-events/<YYYY-MM-DD>` (UTC) with a single `O_APPEND` write, so the daemon
//! can count what it never saw. Also the unmanaged-mode notice, printed once per cargo.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `<dir>/wrapper-events`: one file per UTC day.
pub const EVENTS_DIR: &str = "wrapper-events";
/// `<dir>/notices`: one marker per cargo invocation and notice.
pub const NOTICES_DIR: &str = "notices";
/// How long event files and notice markers are kept.
pub const KEPT: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 3600);
/// `<dir>/wrapper-events/<PRUNED_STAMP>`: its mtime is when a wrapper last pruned.
const PRUNED_STAMP: &str = ".pruned";
/// Wrappers prune at most this often.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Why a compile ran outside the daemon's admission (through the fallback cap). A fixed set, so
/// `stats.json` has bounded keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WrapperFallback {
    /// No daemon, none expected, and starting one was not possible (no usable service
    /// definition, or `MMRC_AUTOSTART=0`).
    NoDaemon,
    /// Asking the service manager for a daemon failed.
    StartFailed,
    /// A daemon of a newer (or, with none expected, other) protocol.
    VersionMismatch,
    /// The connection went silent while the daemon answered a probe.
    SilentConnection,
    /// The daemon gave up on this request: its handler made no progress.
    HandlerStalled,
    /// The daemon could not start a thread for the connection.
    Overloaded,
    /// The daemon stayed unreachable for the whole reconnect budget.
    ReconnectBudget,
    /// The jobserver the daemon named is gone (it restarted and its grace has passed).
    JobserverGone,
    /// The invocation can't be sent (argv, cwd or environment not UTF-8; source from stdin; a
    /// compile that also prints, `--print=native-static-libs`).
    NoRequest,
    /// Queued past the daemon's safety net (10 min).
    QueueTimeout,
}

impl WrapperFallback {
    /// Every reason, in index order.
    pub const ALL: [WrapperFallback; 10] = [
        WrapperFallback::NoDaemon,
        WrapperFallback::StartFailed,
        WrapperFallback::VersionMismatch,
        WrapperFallback::SilentConnection,
        WrapperFallback::HandlerStalled,
        WrapperFallback::Overloaded,
        WrapperFallback::ReconnectBudget,
        WrapperFallback::JobserverGone,
        WrapperFallback::NoRequest,
        WrapperFallback::QueueTimeout,
    ];

    /// The reason in a notice's words (`unmanaged mode (<reason>)`).
    pub fn describe(self) -> &'static str {
        match self {
            WrapperFallback::NoDaemon => "no daemon is running",
            WrapperFallback::StartFailed => "the daemon could not be started",
            WrapperFallback::VersionMismatch => "the daemon is another mmrc version",
            WrapperFallback::SilentConnection => "the daemon went silent on this compile",
            WrapperFallback::HandlerStalled => "the daemon gave up on this compile",
            WrapperFallback::Overloaded => "the daemon is overloaded",
            WrapperFallback::ReconnectBudget => "the daemon stayed unreachable",
            WrapperFallback::JobserverGone => "the daemon restarted",
            WrapperFallback::NoRequest => "this compile cannot be sent to the daemon",
            WrapperFallback::QueueTimeout => "queued over 10 min",
        }
    }

    /// The reason's key in `stats.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            WrapperFallback::NoDaemon => "no_daemon",
            WrapperFallback::StartFailed => "start_failed",
            WrapperFallback::VersionMismatch => "version_mismatch",
            WrapperFallback::SilentConnection => "silent_connection",
            WrapperFallback::HandlerStalled => "handler_stalled",
            WrapperFallback::Overloaded => "overloaded",
            WrapperFallback::ReconnectBudget => "reconnect_budget",
            WrapperFallback::JobserverGone => "jobserver_gone",
            WrapperFallback::NoRequest => "no_request",
            WrapperFallback::QueueTimeout => "queue_timeout",
        }
    }
}

/// One wrapper event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WrapperEvent {
    /// A compile ran through the fallback cap.
    Fallback(WrapperFallback),
    /// A request reached a daemon after the one it was sent to went away (or after refused
    /// connects), `waited_ms` later.
    Reconnected { waited_ms: u64 },
    /// Every fallback slot was busy; one came free after `waited_ms`.
    CapWait { waited_ms: u64 },
    /// `mmrc run` ran a binary that is not a test or bench (`cargo run`) without
    /// admission.
    UnadmittedRun,
    /// The cargo shim ran plain `cargo` through the target-dir pool.
    PoolRun,
}

/// One line of an events file.
#[derive(Serialize, Deserialize)]
struct Line {
    /// Unix milliseconds.
    t: u64,
    /// The cargo (the wrapper's parent) that ran the compile.
    pid: u32,
    #[serde(rename = "crate")]
    krate: String,
    ev: WrapperEvent,
    /// The wrapper's cwd: the compile's checkout (`status --here`). Absent if it
    /// could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<PathBuf>,
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// `YYYY-MM-DD` (UTC) of unix second `secs`.
pub(crate) fn day(secs: u64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Append `ev` for the compile of `krate` under cargo `cargo_pid`: one `O_APPEND` line to
/// `<dir>/wrapper-events/<YYYY-MM-DD>`. Best effort: a wrapper never fails for this. Nothing in
/// a `dir` that is refused ([`crate::config::create_state_dir`]): what another user put there
/// may lead to this user's files, which [`prune`] would delete.
pub fn record(dir: &Path, ev: &WrapperEvent, cargo_pid: u32, krate: &str) {
    if crate::config::create_state_dir(dir).is_err() {
        return;
    }
    let now = SystemTime::now();
    let line = Line {
        t: unix_ms(now),
        pid: cargo_pid,
        krate: krate.to_string(),
        ev: ev.clone(),
        cwd: std::env::current_dir().ok(),
    };
    let Ok(mut text) = serde_json::to_vec(&line) else {
        return;
    };
    text.push(b'\n');
    let events = dir.join(EVENTS_DIR);
    let file = events.join(day(unix_ms(now) / 1000));
    let open = || {
        std::fs::File::options()
            .create(true)
            .append(true)
            .open(&file)
    };
    let f = open().or_else(|_| {
        std::fs::create_dir_all(&events)?;
        open()
    });
    if let Ok(mut f) = f {
        // One write: O_APPEND puts the whole line at the end.
        let _ = f.write_all(&text);
    }
    prune_daily(dir);
}

/// [`prune`] to [`KEPT`] if no wrapper did in the last [`PRUNE_EVERY`]: what adds files
/// (events, notice markers) also bounds them, with or without a daemon. A stamp dated in the
/// future (the clock was set back) is due. Best effort.
fn prune_daily(dir: &Path) {
    let events = dir.join(EVENTS_DIR);
    let stamp = events.join(PRUNED_STAMP);
    let fresh = std::fs::metadata(&stamp)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < PRUNE_EVERY));
    if fresh {
        return;
    }
    // Claimed first, so the wrappers running meanwhile don't all walk the dirs too.
    let touched = std::fs::create_dir_all(&events)
        .and_then(|()| std::fs::File::create(&stamp))
        .and_then(|f| f.set_modified(SystemTime::now()));
    if touched.is_ok() {
        prune(dir, KEPT);
    }
}

/// The wrapper events summed: the counters `stats` reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WrapperTally {
    /// Compiles run without the daemon for a reason of the daemon's (every reason but
    /// [`WrapperFallback::NoRequest`]: invocations no daemon takes, such as the rustc probes
    /// build scripts run on stdin, which count under `reasons` only).
    pub fallbacks: u64,
    /// By [`WrapperFallback::as_str`]; only reasons that occurred.
    pub reasons: BTreeMap<String, u64>,
    pub reconnects: u64,
    pub cap_waits: u64,
    pub unadmitted_runs: u64,
    pub pool_runs: u64,
}

impl WrapperTally {
    fn add(&mut self, ev: &WrapperEvent) {
        match ev {
            WrapperEvent::Fallback(r) => {
                if *r != WrapperFallback::NoRequest {
                    self.fallbacks += 1;
                }
                *self.reasons.entry(r.as_str().to_string()).or_default() += 1;
            }
            WrapperEvent::Reconnected { .. } => self.reconnects += 1,
            WrapperEvent::CapWait { .. } => self.cap_waits += 1,
            WrapperEvent::UnadmittedRun => self.unadmitted_runs += 1,
            WrapperEvent::PoolRun => self.pool_runs += 1,
        }
    }
}

/// The events of `<dir>/wrapper-events` from `since` on, summed.
pub fn tally(dir: &Path, since: SystemTime) -> WrapperTally {
    let mut t = Tally::new(since);
    t.update(dir);
    t.sum
}

/// [`tally`] of the compiles run in a checkout `here` is inside (`status --here`).
pub fn tally_under(dir: &Path, since: SystemTime, here: &Path) -> WrapperTally {
    let mut t = Tally::new(since);
    t.under = Some(here.to_path_buf());
    t.update(dir);
    t.sum
}

/// [`tally`], kept up to date incrementally: each [`Tally::update`] reads only what was
/// appended since the last one (the daemon's counters).
#[derive(Debug)]
pub struct Tally {
    since_ms: u64,
    /// The first day file that can hold events from `since` on.
    first_day: String,
    /// Bytes of each day file already counted (whole lines only).
    read: BTreeMap<String, u64>,
    sum: WrapperTally,
    /// Only compiles whose cwd holds this path.
    under: Option<PathBuf>,
}

impl Tally {
    pub fn new(since: SystemTime) -> Tally {
        let since_ms = unix_ms(since);
        Tally {
            since_ms,
            first_day: day(since_ms / 1000),
            read: BTreeMap::new(),
            sum: WrapperTally::default(),
            under: None,
        }
    }

    /// The total counted so far (without reading anything new).
    pub fn sum(&self) -> &WrapperTally {
        &self.sum
    }

    /// Count what was appended since the last call; the total so far.
    pub fn update(&mut self, dir: &Path) -> &WrapperTally {
        let events = dir.join(EVENTS_DIR);
        let Ok(rd) = std::fs::read_dir(&events) else {
            return &self.sum;
        };
        let mut days: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.len() == 10 && n.as_str() >= self.first_day.as_str())
            .collect();
        days.sort();
        for name in days {
            let from = self.read.get(&name).copied().unwrap_or(0);
            let Some((bytes, upto)) = read_whole_lines(&events.join(&name), from) else {
                continue;
            };
            self.read.insert(name, upto);
            for line in bytes.split(|&c| c == b'\n').filter(|l| !l.is_empty()) {
                if let Ok(l) = serde_json::from_slice::<Line>(line)
                    && l.t >= self.since_ms
                    && self
                        .under
                        .as_deref()
                        .is_none_or(|here| l.cwd.as_deref().is_some_and(|c| here.starts_with(c)))
                {
                    self.sum.add(&l.ev);
                }
            }
        }
        &self.sum
    }
}

/// The complete lines of `path` from byte `from` on, and the offset after the last of them.
fn read_whole_lines(path: &PathBuf, from: u64) -> Option<(Vec<u8>, u64)> {
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(std::io::SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    let whole = bytes.iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
    bytes.truncate(whole);
    Some((bytes, from + whole as u64))
}

/// Print `text` to stderr unless it was already printed for this cargo invocation: an
/// `O_EXCL` marker `<dir>/notices/<pid>-<start time>-<text hash>`. True if printed. Without a
/// usable state dir (one that is refused: [`crate::config::create_state_dir`]) it is printed
/// every time.
pub fn notice_once(dir: &Path, cargo_pid: u32, text: &str) -> bool {
    notice_once_keyed(dir, cargo_pid, text, text)
}

/// [`notice_once`], once per `key` rather than per text (a notice whose text carries a figure
/// that changes, such as seconds waited).
pub fn notice_once_keyed(dir: &Path, cargo_pid: u32, key: &str, text: &str) -> bool {
    // With the start time, a marker is not mistaken for that of a later process of this pid.
    let start = crate::daemon::procwatch::start_time(cargo_pid as crate::sys::Pid).unwrap_or(0);
    let hash = blake3::hash(key.as_bytes());
    let name = format!(
        "{cargo_pid}-{start}-{}",
        &crate::hashcache::hex(hash.as_bytes())[..12]
    );
    let notices = dir.join(NOTICES_DIR);
    let create = || {
        std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(notices.join(&name))
    };
    let own = crate::config::create_state_dir(dir).is_ok();
    let first = match own.then(create) {
        None | Some(Ok(_)) => true,
        Some(Err(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Some(Err(_)) => match std::fs::create_dir_all(&notices).and_then(|()| create()) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::AlreadyExists,
        },
    };
    if first {
        let mut err = std::io::stderr().lock();
        let _ = writeln!(err, "{text}");
        let _ = err.flush();
        if own {
            super::replay::note();
            prune_daily(dir);
        }
    }
    first
}

/// Remove notice markers and event files older than `max_age` (the daemon at start, and
/// wrappers once a day: [`prune_daily`]). Best effort.
pub fn prune(dir: &Path, max_age: std::time::Duration) {
    for sub in [NOTICES_DIR, EVENTS_DIR] {
        let Ok(rd) = std::fs::read_dir(dir.join(sub)) else {
            continue;
        };
        for e in rd.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|a| a > max_age));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn day_names_are_utc_dates() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(951_782_400), "2000-02-29");
        assert_eq!(day(1_797_379_199), "2026-12-15");
        assert_eq!(day(1_797_379_200), "2026-12-16");
    }

    /// Each event is one line; the tally counts those from `since` on, by reason, and an
    /// incremental tally reads only what was appended.
    #[test]
    fn events_recorded_and_tallied() {
        let d = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(1);
        record(
            d.path(),
            &WrapperEvent::Fallback(WrapperFallback::NoRequest),
            7,
            "a",
        );
        record(
            d.path(),
            &WrapperEvent::Fallback(WrapperFallback::NoRequest),
            7,
            "b",
        );
        record(
            d.path(),
            &WrapperEvent::Reconnected { waited_ms: 12 },
            7,
            "c",
        );
        let mut inc = Tally::new(before);
        let t = inc.update(d.path()).clone();
        assert_eq!(t.fallbacks, 0, "no_request is no daemon fallback");
        assert_eq!(t.reasons["no_request"], 2);
        assert_eq!(t.reconnects, 1);
        assert_eq!(t.cap_waits, 0);
        record(d.path(), &WrapperEvent::CapWait { waited_ms: 5000 }, 8, "d");
        record(
            d.path(),
            &WrapperEvent::Fallback(WrapperFallback::JobserverGone),
            8,
            "e",
        );
        let t = inc.update(d.path()).clone();
        assert_eq!((t.fallbacks, t.cap_waits), (1, 1));
        assert_eq!(t.reasons["jobserver_gone"], 1);
        assert_eq!(tally(d.path(), before), t);
        // Nothing from before `since`.
        let later = SystemTime::now() + Duration::from_secs(5);
        assert_eq!(tally(d.path(), later), WrapperTally::default());
        let names: Vec<_> = WrapperFallback::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(names.len(), 10);
    }

    /// Each event carries the wrapper's cwd (the compile's checkout); a tally for one
    /// checkout counts only its compiles, also when asked from a directory inside it.
    #[test]
    fn tally_for_one_checkout() {
        let d = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(1);
        let here = std::env::current_dir().unwrap();
        let ev = WrapperEvent::Fallback(WrapperFallback::NoDaemon);
        record(d.path(), &ev, 7, "a");
        record(d.path(), &WrapperEvent::CapWait { waited_ms: 1 }, 7, "b");
        let t = tally_under(d.path(), before, &here.join("src"));
        assert_eq!((t.fallbacks, t.cap_waits), (1, 1));
        assert_eq!(t.reasons["no_daemon"], 1);
        assert_eq!(
            tally_under(d.path(), before, d.path()),
            WrapperTally::default()
        );
        // A line without a checkout is counted only overall.
        let old = format!(
            "{{\"t\":{},\"pid\":7,\"crate\":\"c\",\"ev\":{{\"Fallback\":\"NoDaemon\"}}}}\n",
            unix_ms(SystemTime::now())
        );
        let file = d
            .path()
            .join(EVENTS_DIR)
            .join(day(unix_ms(SystemTime::now()) / 1000));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(old.as_bytes())
            .unwrap();
        assert_eq!(tally(d.path(), before).fallbacks, 2);
        assert_eq!(tally_under(d.path(), before, &here).fallbacks, 1);
    }

    /// Wrappers prune event files and notice markers older than [`KEPT`] themselves, at most
    /// once a day, so they don't pile up under a daemon that runs for months, or with no
    /// daemon at all.
    #[test]
    fn wrappers_prune_at_most_daily() {
        let d = tempfile::tempdir().unwrap();
        let old = SystemTime::now() - KEPT - Duration::from_secs(3600);
        let aged = |sub: &str, name: &str| {
            let dir = d.path().join(sub);
            std::fs::create_dir_all(&dir).unwrap();
            let f = std::fs::File::create(dir.join(name)).unwrap();
            f.set_modified(old).unwrap();
            dir.join(name)
        };
        let (event, marker) = (
            aged(EVENTS_DIR, "2000-01-01"),
            aged(NOTICES_DIR, "1-0.0-abc"),
        );
        record(d.path(), &WrapperEvent::UnadmittedRun, 7, "a");
        assert!(!event.exists() && !marker.exists(), "old files pruned");
        assert_eq!(tally(d.path(), old).unadmitted_runs, 1, "today's kept");
        // Pruned today: not again until tomorrow, from either side.
        let (event, marker) = (
            aged(EVENTS_DIR, "2000-01-02"),
            aged(NOTICES_DIR, "1-0.0-abd"),
        );
        record(d.path(), &WrapperEvent::UnadmittedRun, 7, "a");
        assert!(notice_once(d.path(), std::process::id(), "mmrc: n"));
        assert!(event.exists() && marker.exists(), "pruned twice in a day");
        // A day later, a notice prunes too.
        let stamp = d.path().join(EVENTS_DIR).join(PRUNED_STAMP);
        let f = std::fs::File::options().write(true).open(&stamp).unwrap();
        f.set_modified(SystemTime::now() - PRUNE_EVERY - Duration::from_secs(60))
            .unwrap();
        assert!(notice_once(d.path(), std::process::id(), "mmrc: m"));
        assert!(
            !event.exists() && !marker.exists(),
            "pruned again after a day"
        );
    }

    /// In a state dir others can write, a link another user planted leads nowhere: no old file
    /// of this user's is pruned through it, and none is written to.
    #[cfg(unix)]
    #[test]
    fn nothing_is_written_or_pruned_in_a_refused_dir() {
        use crate::sys::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (open, mine) = (d.path().join("open"), d.path().join("mine"));
        std::fs::create_dir_all(open.join("fallback")).unwrap();
        std::fs::create_dir(&mine).unwrap();
        let old = mine.join("thesis.txt");
        std::fs::write(&old, "text").unwrap();
        let long_ago = SystemTime::now() - 2 * KEPT;
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        for sub in [EVENTS_DIR, NOTICES_DIR] {
            crate::sys::fs::symlink(&mine, open.join(sub)).unwrap();
        }
        let me = std::process::id();
        let each = |open: &Path| {
            record(open, &WrapperEvent::UnadmittedRun, me, "x");
            assert!(notice_once(open, me, "mmrc: test notice"));
            crate::wrapper::fallback::take(open, &|_, _| {})
        };
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(each(&open).is_err());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "text");
        assert_eq!(std::fs::read_dir(&mine).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(open.join("fallback")).unwrap().count(), 0);
        // This user's own dir: links there are his.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(each(&open).unwrap().is_some());
        assert!(!old.exists());
    }

    /// The notice is printed once per (cargo pid, start time, text).
    #[test]
    fn notice_printed_once_per_cargo() {
        let d = tempfile::tempdir().unwrap();
        let me = std::process::id();
        assert!(notice_once(d.path(), me, "mmrc: test notice"));
        assert!(!notice_once(d.path(), me, "mmrc: test notice"));
        assert!(notice_once(d.path(), me, "mmrc: another notice"));
        // Another process (our parent): its own marker.
        let parent = crate::sys::parent_pid() as u32;
        assert!(notice_once(d.path(), parent, "mmrc: test notice"));
        // Keyed: once per key, whatever the text.
        assert!(notice_once_keyed(d.path(), me, "k", "mmrc: waited 5 s"));
        assert!(!notice_once_keyed(d.path(), me, "k", "mmrc: waited 35 s"));
    }
}
