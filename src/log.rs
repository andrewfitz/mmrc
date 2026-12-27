//! Logging: the daemon logs with `tracing` to daily files; the CLI to stderr.
//!
//! User-facing CLI output and the wrapper's messages stay plain stderr writes. The daemon's
//! stderr (the service's `StandardErrorPath`, `<dir>/daemon.log` when autostarted) is left for
//! panics.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{Builder, RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

/// Daily log files kept.
const KEEP: usize = 7;

/// The most a daily log file grows to: past it, one [`CAPPED_NOTE`] line, then nothing
/// more that day. Under `test-hooks`, `MMRC_TEST_LOG_MAX_BYTES` overrides it.
pub const LOG_MAX_BYTES: u64 = 50 * 1024 * 1024;

/// `<dir>/daemon.log` (the service's stdout and stderr) larger than this at start is rotated
/// to `daemon.log.1`.
pub const SERVICE_LOG_MAX: u64 = 10 * 1024 * 1024;

/// One kind of repeated warning is logged at most this often.
const LIMIT_EVERY: Duration = Duration::from_secs(60);

/// The line a daily file ends with once it reached its cap.
const CAPPED_NOTE: &str =
    "mmrc: this log reached its daily cap. Nothing more is logged until the next UTC day\n";

/// A key of a rate-limited kind: when it last logged, and the calls suppressed since.
#[derive(Default)]
struct Key {
    last: Option<Instant>,
    pending: u64,
}

/// A rate-limited kind: its keys ([`limited_for`]; `""` for [`limited`]) and the calls it
/// suppressed in all.
#[derive(Default)]
struct Kind {
    keys: HashMap<String, Key>,
    total: u64,
    /// Keys held past which those gone quiet are forgotten ([`Kind::forget_quiet`]).
    prune_at: usize,
}

/// Keys a kind holds before those gone quiet are forgotten: the janitor keys
/// by directory, thousands over a long-lived daemon's life.
const KEYS_PER_KIND: usize = 256;

impl Kind {
    /// Forget the keys that last logged at least [`LIMIT_EVERY`] ago (their next call logs
    /// anyway): first those with nothing pending; then, still over [`KEYS_PER_KIND`], the rest
    /// (their pending calls stay in `total`; only the next line's "more like it" loses them).
    /// Runs again only once the map has doubled, so a call costs O(1) amortised.
    fn forget_quiet(&mut self, now: Instant) {
        let quiet = |k: &Key| k.last.is_none_or(|t| now.duration_since(t) >= LIMIT_EVERY);
        self.keys.retain(|_, k| !(quiet(k) && k.pending == 0));
        if self.keys.len() > KEYS_PER_KIND {
            self.keys.retain(|_, k| !quiet(k));
        }
        self.prune_at = (2 * self.keys.len()).max(KEYS_PER_KIND);
    }
}

/// Each kind.
type Kinds = BTreeMap<&'static str, Kind>;

static KINDS: Mutex<Kinds> = Mutex::new(BTreeMap::new());

fn kinds() -> std::sync::MutexGuard<'static, Kinds> {
    KINDS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Run `f` (which logs one warning of `kind`) at most once per minute per kind. Calls in
/// between are counted instead; `f` is passed how many were suppressed since it last ran.
/// Every per-request or per-connection warning goes through here, so hundreds of agents
/// hitting the same problem write one line a minute, not one each.
pub fn limited(kind: &'static str, f: impl FnOnce(u64)) {
    limited_for(kind, "", f);
}

/// [`limited`] per `key` of `kind` (a peer's host, say: one unreachable peer must not
/// silence another's warnings). The suppressed calls count under `kind`. Keys gone quiet are
/// forgotten once a kind holds many ([`KEYS_PER_KIND`]).
pub fn limited_for(kind: &'static str, key: &str, f: impl FnOnce(u64)) {
    let now = Instant::now();
    let run = {
        let mut m = kinds();
        let kd = m.entry(kind).or_default();
        if !kd.keys.contains_key(key) {
            if kd.keys.len() >= kd.prune_at.max(KEYS_PER_KIND) {
                kd.forget_quiet(now);
            }
            kd.keys.insert(key.to_string(), Key::default());
        }
        let k = kd.keys.get_mut(key).expect("inserted above");
        if k.last.is_some_and(|t| now.duration_since(t) < LIMIT_EVERY) {
            k.pending += 1;
            kd.total += 1;
            None
        } else {
            k.last = Some(now);
            Some(std::mem::take(&mut k.pending))
        }
    };
    if let Some(n) = run {
        f(n);
    }
}

/// `" (N more like it since the last one logged)"`, or nothing for 0: the suffix a
/// [`limited`] warning ends with.
pub fn more(n: u64) -> String {
    if n == 0 {
        String::new()
    } else {
        format!(" ({n} more like it since the last one logged)")
    }
}

/// How many warnings of `kind` [`limited`] suppressed since this process started.
pub fn suppressed(kind: &str) -> u64 {
    kinds().get(kind).map_or(0, |k| k.total)
}

/// [`suppressed`] for every kind that suppressed any (for `stats` and doctor). The limiter is
/// per process, as the log it guards is: unit tests running in parallel share it, so a test
/// only ever reads the kinds it owns, never the whole map.
pub fn suppressed_all() -> BTreeMap<String, u64> {
    kinds()
        .iter()
        .filter(|(_, k)| k.total > 0)
        .map(|(name, k)| (name.to_string(), k.total))
        .collect()
}

/// Tests: make `kind` look as if it last logged `by` earlier.
#[cfg(test)]
fn backdate(kind: &'static str, by: Duration) {
    let mut m = kinds();
    let k = m
        .entry(kind)
        .or_default()
        .keys
        .entry(String::new())
        .or_default();
    k.last = k.last.and_then(|t| t.checked_sub(by));
}

/// Tests: make every key of `kind` look as if it last logged `by` earlier.
#[cfg(test)]
fn backdate_all(kind: &'static str, by: Duration) {
    if let Some(kd) = kinds().get_mut(kind) {
        for k in kd.keys.values_mut() {
            k.last = k.last.and_then(|t| t.checked_sub(by));
        }
    }
}

/// Tests: how many keys of `kind` the limiter holds.
#[cfg(test)]
fn keys_of(kind: &'static str) -> usize {
    kinds().get(kind).map_or(0, |k| k.keys.len())
}

/// The day's cap: [`LOG_MAX_BYTES`], or `MMRC_TEST_LOG_MAX_BYTES` under `test-hooks`.
fn max_bytes(getenv: &dyn Fn(&str) -> Option<String>) -> u64 {
    #[cfg(feature = "test-hooks")]
    if let Some(v) = getenv("MMRC_TEST_LOG_MAX_BYTES").and_then(|v| v.trim().parse().ok()) {
        return v;
    }
    let _ = getenv;
    LOG_MAX_BYTES
}

/// The UTC day of `t`, as days since the epoch.
fn day_of(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400)
}

/// A writer that passes at most `max` bytes a UTC day to `inner`. The write that would
/// cross the cap is replaced by one [`CAPPED_NOTE`]; later ones that day are dropped.
struct Capped<W> {
    inner: W,
    max: u64,
    /// Bytes written on `day`.
    written: u64,
    day: u64,
    capped: bool,
    /// Tests: the day it is now, instead of the clock's.
    #[cfg(test)]
    day_now: Option<u64>,
}

impl<W: Write> Capped<W> {
    /// `inner`, whose file for `day` already holds `written` bytes.
    fn new(inner: W, max: u64, written: u64, day: u64) -> Capped<W> {
        Capped {
            inner,
            max,
            written,
            day,
            capped: false,
            #[cfg(test)]
            day_now: None,
        }
    }

    fn today(&self) -> u64 {
        #[cfg(test)]
        if let Some(d) = self.day_now {
            return d;
        }
        day_of(SystemTime::now())
    }
}

impl<W: Write> Write for Capped<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let today = self.today();
        if today != self.day {
            self.day = today;
            self.written = 0;
            self.capped = false;
        }
        if self.capped {
            return Ok(buf.len());
        }
        if self.written + buf.len() as u64 > self.max {
            self.capped = true;
            self.inner.write_all(CAPPED_NOTE.as_bytes())?;
            self.written += CAPPED_NOTE.len() as u64;
            return Ok(buf.len());
        }
        self.inner.write_all(buf)?;
        self.written += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Daily files `<dir>/logs/daemon.log.<date>` (7 kept), each capped at `max` bytes.
fn daily_writer(dir: &Path, max: u64) -> io::Result<Capped<RollingFileAppender>> {
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs)?;
    let appender = Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("daemon.log")
        .max_log_files(KEEP)
        .build(&logs)
        .map_err(io::Error::other)?;
    let now = SystemTime::now();
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let today = logs.join(format!("daemon.log.{}", crate::wrapper::events::day(secs)));
    let written = std::fs::metadata(today).map_or(0, |m| m.len());
    Ok(Capped::new(appender, max, written, day_of(now)))
}

/// At start: if `path` (the service's `daemon.log`) is larger than `max`, rename it to
/// `<path>.1`, replacing an older one, and point this process's stdout and stderr, if they
/// write to it, at a fresh `path`. `Ok(true)` if it was rotated.
pub fn rotate_service_log(path: &Path, max: u64) -> io::Result<bool> {
    let len = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if len <= max {
        return Ok(false);
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    let old = std::path::PathBuf::from(old);
    std::fs::rename(path, &old)?;
    #[cfg(unix)]
    reopen_fds(&old, path, &[1, 2])?;
    Ok(true)
}

/// Point each of `fds` (stdout and stderr) at `fresh` (created, appended to) if it writes to
/// the file `old` is now.
#[cfg(unix)]
fn reopen_fds(old: &Path, fresh: &Path, fds: &[std::os::fd::RawFd]) -> io::Result<()> {
    use crate::sys::fs::{MetadataExt, OpenOptionsExt};
    use std::os::fd::AsRawFd;
    let m = std::fs::metadata(old)?;
    let mut file = None;
    for &fd in fds {
        // SAFETY: fstat on a descriptor number into a zeroed stat buffer.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            continue;
        }
        if st.st_dev as u64 != m.dev() || st.st_ino as u64 != m.ino() {
            continue;
        }
        if file.is_none() {
            file = Some(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o644)
                    .open(fresh)?,
            );
        }
        let f = file.as_ref().expect("opened above");
        // SAFETY: dup2 of a descriptor we own onto a standard stream.
        if unsafe { libc::dup2(f.as_raw_fd(), fd) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The filter: `MMRC_LOG` if set and valid, else `level` (config `log`) if valid, else
/// `info`.
fn filter(level: Option<&str>) -> EnvFilter {
    let env = std::env::var("MMRC_LOG").ok();
    [env.as_deref(), level]
        .into_iter()
        .flatten()
        .find_map(|l| EnvFilter::try_new(l).ok())
        .unwrap_or_else(|| EnvFilter::new("info"))
}

/// Daily files <dir>/logs/daemon.log.<date>, keeping 7, each capped at [`LOG_MAX_BYTES`].
/// Level: MMRC_LOG, else config `log`,
/// else "info". Returns the appender guard, which `run` keeps alive.
pub fn init_daemon(dir: &Path, level: Option<&str>) -> WorkerGuard {
    let max = max_bytes(&|k| std::env::var(k).ok());
    let (writer, guard) = match daily_writer(dir, max) {
        Ok(a) => tracing_appender::non_blocking(a),
        Err(e) => {
            // Still log somewhere: the daemon's stderr, capped as well.
            eprintln!(
                "mmrc daemon: logging to stderr ({}: {e})",
                dir.join("logs").display()
            );
            let stderr = Capped::new(std::io::stderr(), max, 0, day_of(SystemTime::now()));
            tracing_appender::non_blocking(stderr)
        }
    };
    // Already set (a second in-process daemon, tests): that subscriber keeps logging.
    let builder = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_env_filter(filter(level))
        .with_filter_reloading();
    let handle = builder.reload_handle();
    if builder.try_init().is_ok() {
        let set: Box<dyn Fn(EnvFilter) + Send + Sync> = Box::new(move |f| {
            let _ = handle.reload(f);
        });
        let _ = SET_FILTER.set(set);
    }
    guard
}

/// Puts a new filter in force in the daemon's subscriber ([`init_daemon`]'s, when it was the
/// one installed).
static SET_FILTER: std::sync::OnceLock<Box<dyn Fn(EnvFilter) + Send + Sync>> =
    std::sync::OnceLock::new();

/// The config's `log` changed (a reload): the daemon logs at `level` from now on
/// (`MMRC_LOG` still wins, as at start).
pub fn set_daemon_level(level: Option<&str>) {
    if let Some(set) = SET_FILTER.get() {
        set(filter(level));
    }
}

/// stderr, level warn, used by `mmrc cargo`, `setup`, `doctor`.
pub fn init_cli() {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::new("warn"))
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVEL_CHILD: &str = "MMRC_LOG_LEVEL_TEST_DIR";

    /// The daemon's log level follows the config on reload. Run in a child process,
    /// whose global subscriber is the daemon's.
    #[test]
    fn daemon_level_follows_reload() {
        let td = tempfile::tempdir().unwrap();
        let st = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "log::tests::daemon_level_child",
                "--ignored",
                "--nocapture",
            ])
            .env(LEVEL_CHILD, td.path())
            .env_remove("MMRC_LOG")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(st.success());
        assert!(td.path().join("ok").exists(), "the child did not run");
    }

    /// Not a test: run by [`daemon_level_follows_reload`] as a child process, whose global
    /// subscriber [`init_daemon`] installs (never this test process's).
    #[test]
    #[ignore = "run by daemon_level_follows_reload"]
    fn daemon_level_child() {
        let Some(dir) = std::env::var_os(LEVEL_CHILD).map(std::path::PathBuf::from) else {
            return;
        };
        let guard = init_daemon(&dir, Some("warn"));
        assert!(!tracing::enabled!(tracing::Level::INFO));
        set_daemon_level(Some("debug"));
        assert!(tracing::enabled!(tracing::Level::DEBUG));
        set_daemon_level(None);
        assert!(tracing::enabled!(tracing::Level::INFO));
        assert!(!tracing::enabled!(tracing::Level::DEBUG));
        // The daemon logs to today's file under `<dir>/logs`.
        tracing::info!("mmrc log test line");
        drop(guard);
        assert_eq!(todays_lines(&dir), ["mmrc log test line"]);
        std::fs::write(dir.join("ok"), b"").unwrap();
    }

    /// The lines' messages in `<dir>/logs`, which holds exactly today's file
    /// (`daemon.log.<date>`).
    fn todays_lines(dir: &Path) -> Vec<String> {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let today = format!("daemon.log.{}", crate::wrapper::events::day(secs));
        let names: Vec<String> = std::fs::read_dir(dir.join("logs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, std::slice::from_ref(&today));
        std::fs::read_to_string(dir.join("logs").join(today))
            .unwrap()
            .lines()
            .map(|l| l.rsplit(": ").next().unwrap_or(l).to_string())
            .collect()
    }

    /// The daemon's writer: daily files `<dir>/logs/daemon.log.<date>`, today's holding what
    /// was logged. A subscriber of this test's own, so nothing global is set.
    #[test]
    fn log_files_rotate_under_logs_dir() {
        let td = tempfile::tempdir().unwrap();
        let (writer, guard) =
            tracing_appender::non_blocking(daily_writer(td.path(), LOG_MAX_BYTES).unwrap());
        let sub = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_ansi(false)
            .with_env_filter(EnvFilter::new("info"))
            .finish();
        tracing::subscriber::with_default(sub, || {
            tracing::debug!("not at info");
            tracing::info!("mmrc log test line");
        });
        drop(guard);
        assert_eq!(todays_lines(td.path()), ["mmrc log test line"]);
    }

    /// A kind logs at most once per minute; the calls in between are counted, and the
    /// next one that logs is told how many.
    #[test]
    fn limited_runs_once_per_minute_and_counts() {
        let kind = "test-limited-once";
        let mut ran = Vec::new();
        for _ in 0..5 {
            limited(kind, |n| ran.push(n));
        }
        assert_eq!(ran, [0]);
        assert_eq!(suppressed(kind), 4);
        assert_eq!(suppressed_all().get(kind), Some(&4));
        assert_eq!(suppressed("test-never-used"), 0);
        // A minute later the next one logs, with the count since the last.
        backdate(kind, LIMIT_EVERY);
        limited(kind, |n| ran.push(n));
        assert_eq!(ran, [0, 4]);
        assert_eq!(suppressed(kind), 4, "a total since start");
    }

    /// A keyed kind (a peer's host) is limited per key, and counted under its kind.
    #[test]
    fn limited_for_limits_per_key() {
        let kind = "test-limited-keyed";
        let mut ran = Vec::new();
        for key in ["a", "b", "a", "b", "a"] {
            limited_for(kind, key, |n| ran.push((key, n)));
        }
        assert_eq!(ran, [("a", 0), ("b", 0)]);
        assert_eq!(suppressed(kind), 3);
        assert_eq!(suppressed_all().get(kind), Some(&3));
    }

    /// A keyed kind forgets keys that went quiet (the janitor keys by
    /// directory: thousands over a daemon's life), keeping their counts under the kind.
    #[test]
    fn limited_keys_that_went_quiet_are_forgotten() {
        let kind = "test-limited-many-keys";
        for i in 0..2_000 {
            // Once logged, once suppressed.
            limited_for(kind, &format!("/dir/{i}"), |_| {});
            limited_for(kind, &format!("/dir/{i}"), |_| {});
        }
        assert_eq!(suppressed(kind), 2_000);
        backdate_all(kind, LIMIT_EVERY);
        for i in 2_000..2_100 {
            limited_for(kind, &format!("/dir/{i}"), |_| {});
        }
        assert!(
            keys_of(kind) <= 2 * KEYS_PER_KIND,
            "{} keys kept",
            keys_of(kind)
        );
        assert_eq!(suppressed(kind), 2_000, "counts kept");
        assert_eq!(suppressed_all().get(kind), Some(&2_000));
        // A key still within its minute stays limited.
        let mut ran = 0;
        limited_for(kind, "/dir/2099", |_| ran += 1);
        assert_eq!(ran, 0);
    }

    /// M6 (`log_file_capped`): with `MMRC_TEST_LOG_MAX_BYTES=65536`, 10,000 warnings of
    /// distinct kinds (none rate-limited) leave the day's file at most 65,536 + 4,096 bytes.
    #[test]
    fn log_file_capped() {
        let td = tempfile::tempdir().unwrap();
        let max = max_bytes(&|k| (k == "MMRC_TEST_LOG_MAX_BYTES").then(|| "65536".into()));
        assert_eq!(
            max,
            if cfg!(feature = "test-hooks") {
                65536
            } else {
                LOG_MAX_BYTES
            }
        );
        let max = 65536;
        let writer = daily_writer(td.path(), max).unwrap();
        let sub = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(writer))
            .with_env_filter(EnvFilter::new("info"))
            .finish();
        tracing::subscriber::with_default(sub, || {
            for i in 0..10_000 {
                let kind: &'static str = Box::leak(format!("test-cap-{i}").into_boxed_str());
                limited(kind, |_| tracing::warn!("warning {i} of a kind of its own"));
            }
        });
        let files: Vec<_> = std::fs::read_dir(td.path().join("logs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let len = std::fs::metadata(&files[0]).unwrap().len();
        assert!(len > max / 2, "{len}: lines were written");
        assert!(len <= max + 4096, "{len}");
    }

    /// The cap counts what today's file already holds (a daemon restarted the same day),
    /// and a new day starts from nothing.
    #[test]
    fn cap_counts_todays_file_and_resets_daily() {
        use std::io::Write;
        let mut out = Vec::new();
        let mut w = Capped::new(&mut out, 100, 90, 7);
        w.day_now = Some(7);
        w.write_all(&[b'x'; 5]).unwrap();
        assert!(!w.capped);
        w.write_all(&[b'y'; 10]).unwrap();
        w.write_all(&[b'z'; 10]).unwrap();
        assert!(w.capped);
        // The next day starts over.
        w.day_now = Some(8);
        w.write_all(&[b'a'; 10]).unwrap();
        assert!(!w.capped);
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("xxxxx"), "{text}");
        assert!(!text.contains("yy") && !text.contains("zz"), "{text}");
        assert_eq!(text.matches(CAPPED_NOTE).count(), 1, "{text}");
        assert!(text.ends_with(&"a".repeat(10)), "{text}");
    }

    /// A `daemon.log` over the limit becomes `daemon.log.1` (one kept); a smaller one, or
    /// none, stays.
    #[test]
    fn service_log_rotates_over_limit() {
        let td = tempfile::tempdir().unwrap();
        let log = td.path().join("daemon.log");
        assert!(!rotate_service_log(&log, 10).unwrap());
        std::fs::write(&log, [b'a'; 10]).unwrap();
        assert!(!rotate_service_log(&log, 10).unwrap());
        std::fs::write(td.path().join("daemon.log.1"), b"older").unwrap();
        std::fs::write(&log, [b'b'; 11]).unwrap();
        assert!(rotate_service_log(&log, 10).unwrap());
        assert_eq!(
            std::fs::read(td.path().join("daemon.log.1")).unwrap(),
            [b'b'; 11]
        );
        assert!(!log.exists() || std::fs::metadata(&log).unwrap().len() == 0);
    }

    /// After a rotation, a descriptor that wrote to the old log writes to the
    /// fresh one (what the service's stdout and stderr go through); one that wrote elsewhere
    /// is left alone.
    #[cfg(unix)]
    #[test]
    fn rotated_descriptors_write_to_the_fresh_log() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let td = tempfile::tempdir().unwrap();
        let (log, old) = (td.path().join("daemon.log"), td.path().join("daemon.log.1"));
        let other = td.path().join("other");
        let append = |p: &Path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .unwrap()
        };
        let (mut service, mut elsewhere) = (append(&log), append(&other));
        service.write_all(b"before\n").unwrap();
        std::fs::rename(&log, &old).unwrap();
        reopen_fds(&old, &log, &[service.as_raw_fd(), elsewhere.as_raw_fd()]).unwrap();
        service.write_all(b"after\n").unwrap();
        elsewhere.write_all(b"other\n").unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "before\n");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "after\n");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "other\n");
    }
}
