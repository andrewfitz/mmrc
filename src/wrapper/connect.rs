//! Reaching the daemon: connecting and retrying while a daemon is expected, the liveness
//! probe, and asking the service manager for a daemon when none runs. The wrapper never
//! starts a daemon itself.

use crate::config::{self, Paths};
use crate::protocol::{
    Channel, ClientMsg, Control, ControlReply, Hello, HelloReply, ServerMsg, client_hello,
    read_frame, read_hello_reply, write_frame, write_hello,
};
use crate::service;
use crate::sys::net::UnixStream;
use std::fs::File;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long to wait for the daemon socket to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
/// While waiting for a decision or relaying a hit/follow, this long without any frame
/// (heartbeats included; the daemon sends one every 4 s) means the connection is silent.
const DAEMON_TIMEOUT: Duration = Duration::from_secs(30);
/// The shortest reconnect budget.
const RECONNECT_MIN: Duration = Duration::from_secs(60);
/// Added to an announced drain end for the restarted daemon to come up.
const RESTART_MARGIN: Duration = Duration::from_secs(10);
/// First pause between reconnect attempts; doubles per attempt up to [`BACKOFF_MAX`], each
/// pause ±50%.
const BACKOFF_FIRST: Duration = Duration::from_millis(10);
const BACKOFF_MAX: Duration = Duration::from_secs(1);
/// After this long retrying, the wrapper says the daemon is restarting.
pub(crate) const RESTART_NOTICE_AFTER: Duration = Duration::from_secs(5);
/// How long a daemon of an older protocol is waited for: as long as it waits for the new one
/// it hands over to, and a stale old daemon costs a compile no more.
const OLDER_WAIT: Duration = crate::daemon::handoff::READY_WAIT;

/// [`DAEMON_TIMEOUT`]; under `test-hooks` only, `MMRC_DAEMON_TIMEOUT_MS` overrides it.
pub(super) fn daemon_timeout() -> Duration {
    daemon_timeout_with(&|k| std::env::var(k).ok())
}

fn daemon_timeout_with(getenv: &dyn Fn(&str) -> Option<String>) -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = test_ms(getenv, "MMRC_DAEMON_TIMEOUT_MS") {
        return d;
    }
    let _ = getenv;
    DAEMON_TIMEOUT
}

/// A positive `MMRC_*_MS` test override (call sites are `test-hooks` only, so release
/// builds hold none of the names).
#[cfg(feature = "test-hooks")]
fn test_ms(getenv: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<Duration> {
    getenv(name)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
}

/// [`OLDER_WAIT`]; `MMRC_TEST_OLDER_WAIT_MS` under `test-hooks` (the test of the wait
/// need not sit out the whole of it).
fn older_wait() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = test_ms(&|k| std::env::var(k).ok(), "MMRC_TEST_OLDER_WAIT_MS") {
        return d;
    }
    OLDER_WAIT
}

/// [`crate::daemon::server::PROBE_TIMEOUT`]; `MMRC_TEST_PROBE_MS` under `test-hooks`.
pub(super) fn probe_timeout() -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = test_ms(&|k| std::env::var(k).ok(), "MMRC_TEST_PROBE_MS") {
        return d;
    }
    crate::daemon::server::PROBE_TIMEOUT
}

/// Connect to the daemon socket within `timeout`. Another user's listener there is an error
/// ([`crate::protocol::own_listener`]).
pub(crate) fn connect(paths: &Paths, timeout: Duration) -> io::Result<UnixStream> {
    connect_as(paths, timeout, crate::sys::euid())
}

/// [`connect`] for user `me`.
fn connect_as(paths: &Paths, timeout: Duration, me: crate::sys::Uid) -> io::Result<UnixStream> {
    let s = crate::sys::net::connect(&paths.socket, timeout)?;
    crate::protocol::own_listener(&s, &paths.socket, me)?;
    Ok(s)
}

/// Nothing listens on the socket: missing, a stale file, or (macOS) a full backlog.
fn absent(e: &io::Error) -> bool {
    crate::sys::net::nobody_listens(e)
}

/// A daemon listens on the socket but did not accept us in time: a full backlog (Linux says
/// `EAGAIN`), or a connect that timed out.
fn busy(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// No daemon of ours can ever listen at this socket path, so none is worth waiting for or
/// asking for: too long for a socket address (`InvalidInput`; the daemon can't
/// bind it either).
fn unusable(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidInput
}

/// A daemon is alive or restarting: `<dir>/daemon.lock` is held (a shared non-blocking
/// `flock` fails), or a launchd or systemd service is installed for this socket (its manager
/// restarts it; a service of another socket brings up no daemon on this one). Task Scheduler
/// restarts nothing: on Windows the service's task is asked for ([`start_on_demand`]). A lock in
/// a state dir that is refused ([`config::create_state_dir`]) may be anyone's.
pub fn daemon_expected(paths: &Paths) -> bool {
    (!cfg!(windows) && service::serves(&paths.socket))
        || (lock_held(&paths.dir.join(crate::daemon::server::DAEMON_LOCK))
            && config::create_state_dir(&paths.dir).is_ok())
}

/// True if someone holds an exclusive `flock` on `path`. Our shared lock, if we got it, is
/// dropped at once (a starting daemon retries past such probes:
/// [`crate::daemon::server::lock_exclusive`]).
fn lock_held(path: &Path) -> bool {
    let Ok(f) = File::open(path) else {
        return false;
    };
    loop {
        // Closing it releases the lock.
        let Err(e) = crate::sys::flock(&f, crate::sys::LOCK_SH | crate::sys::LOCK_NB) else {
            return false;
        };
        if e.kind() != io::ErrorKind::Interrupted {
            return e.kind() == io::ErrorKind::WouldBlock;
        }
    }
}

/// How long to keep reconnecting: max(60 s, the announced drain end
/// (`<dir>/drain.until`) − now + 10 s). No drain is longer than
/// [`crate::daemon::server::DRAIN_MAX`]: an end beyond that was announced before the clock was
/// set back. `MMRC_TEST_RECONNECT_BUDGET_MS` under `test-hooks`.
pub fn reconnect_budget(paths: &Paths) -> Duration {
    #[cfg(feature = "test-hooks")]
    if let Some(d) = test_ms(&|k| std::env::var(k).ok(), "MMRC_TEST_RECONNECT_BUDGET_MS") {
        return d;
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let until = std::fs::read_to_string(paths.dir.join(crate::daemon::server::DRAIN_UNTIL_FILE))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok());
    match until {
        Some(u) if u > now_ms => {
            let left = Duration::from_millis(u - now_ms).min(crate::daemon::server::DRAIN_MAX);
            RECONNECT_MIN.max(left + RESTART_MARGIN)
        }
        _ => RECONNECT_MIN,
    }
}

/// The outcome of [`reach`].
#[derive(Debug)]
pub enum Reach {
    /// Connected, hello accepted.
    Connected(UnixStream),
    /// A daemon of another protocol answered (and none older was worth waiting for).
    Mismatch(Hello),
    /// No daemon, and none expected (or the one asked for is known to have failed).
    Down,
    /// An expected daemon did not answer (or only an older one did) for the whole budget.
    Spent,
}

/// Pauses between reconnect attempts: 10 ms doubling to 1 s, each ±50%.
pub(super) struct Backoff(Duration);

impl Backoff {
    pub(super) fn new() -> Self {
        Backoff(BACKOFF_FIRST)
    }

    pub(super) fn next(&mut self) -> Duration {
        let base = self.0;
        self.0 = (self.0 * 2).min(BACKOFF_MAX);
        let permille = 500 + super::fallback::random(1001);
        base * permille as u32 / 1000
    }
}

/// Connect and say hello. While [`daemon_expected`], a refused connect, EOF or no hello
/// reply, and (for at most [`OLDER_WAIT`]) a daemon of an older protocol (an upgrade draining
/// the old daemon) are retried with jittered backoff until `budget` is spent; `notice(waited)` is
/// called once after 5 s.
pub fn reach(paths: &Paths, budget: Duration, notice: &dyn Fn(Duration)) -> Reach {
    reach_with(paths, budget, notice, &|| daemon_expected(paths)).0
}

/// `<state dir>/<UNREACHABLE_FILE>`: that wrappers waited in vain for an expected daemon
/// ([`Unreachable`]).
pub const UNREACHABLE_FILE: &str = "daemon.unreachable";

/// How long after an expected daemon was found unreachable the compiles after it only try
/// once; the first one after that waits a whole budget again. Doubled each time that was in
/// vain too, up to [`WINDOW_MAX`]: a daemon that stays down is waited for ever less often.
const UNREACHABLE_WINDOW: Duration = RECONNECT_MIN;
const WINDOW_MAX: Duration = Duration::from_secs(3600);

/// How long a compile that only tries once waits for the hello's answer (and the least any
/// compile does). The service manager may listen for a daemon that is not there, or the daemon
/// be stuck: connecting then tells nothing.
const HELLO_MIN: Duration = Duration::from_secs(2);
/// While only trying once, after a hello went unanswered: how long no compile tries at all.
const SILENT_PAUSE: Duration = Duration::from_secs(10);
/// Longest wait for one `launchctl` or `systemd-run`: one that hangs is killed, and the start
/// counts as failed.
const SERVICE_MANAGER_MAX: Duration = Duration::from_secs(20);

/// `window` after `times` waits in vain.
fn grown(window: Duration, times: u32) -> Duration {
    let doubled = window.saturating_mul(1 << times.saturating_sub(1).min(16));
    doubled.min(WINDOW_MAX.max(window))
}

/// What [`UNREACHABLE_FILE`] holds: `<at> <times> <silent>`, in ms since the epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unreachable {
    /// When a whole budget was last spent (or began to be, by a wrapper that tries again).
    at: u64,
    /// How often, since a daemon last answered.
    times: u32,
    /// When a hello last went unanswered in the window after.
    silent: u64,
}

impl Unreachable {
    /// As recorded; one dated after now (the clock was set back since) counts for nothing.
    fn read(paths: &Paths) -> Option<Unreachable> {
        let text = std::fs::read_to_string(paths.dir.join(UNREACHABLE_FILE)).ok()?;
        let mut f = text.split_whitespace();
        let u = Unreachable {
            at: f.next()?.parse().ok()?,
            times: f.next().and_then(|v| v.parse().ok()).unwrap_or(1),
            silent: f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
        };
        (u.at.max(u.silent) <= now_ms()).then_some(u)
    }

    /// Written aside and renamed, in a state dir that is this user's. Best effort.
    fn write(self, paths: &Paths) {
        if config::create_state_dir(&paths.dir).is_err() {
            return;
        }
        let tmp = paths
            .dir
            .join(format!(".{UNREACHABLE_FILE}.{}", std::process::id()));
        let text = format!("{} {} {}\n", self.at, self.times, self.silent);
        if std::fs::write(&tmp, text).is_ok()
            && std::fs::rename(&tmp, paths.dir.join(UNREACHABLE_FILE)).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Waited for in vain once more, after `known`.
    fn again(known: Option<Unreachable>) -> Unreachable {
        Unreachable {
            at: now_ms(),
            times: known.map_or(0, |u| u.times).saturating_add(1),
            silent: 0,
        }
    }

    /// Whether compiles only try once now.
    fn fresh(&self) -> bool {
        let window = grown(UNREACHABLE_WINDOW, self.times);
        now_ms().saturating_sub(self.at) < window.as_millis() as u64
    }
}

/// Whether wrappers just found the expected daemon unreachable: nothing else is worth asking it.
pub(super) fn known_unreachable(paths: &Paths) -> bool {
    Unreachable::read(paths).is_some_and(|u| u.fresh())
}

/// [`reach_with`] for the daemon [`daemon_expected`] presumes alive or restarting, remembered
/// across wrappers: a wrapper that spent its whole budget on one that never answered
/// (a service that does not come back: its start limit hit, a full disk, a definition left
/// unloaded; a stuck daemon), or gave up on one of an older protocol, records it in
/// [`UNREACHABLE_FILE`]; for a window after ([`UNREACHABLE_WINDOW`]), wrappers try once and run
/// capped at once, and the first after it waits a whole budget again. A wrapper that reaches
/// the daemon clears the record.
pub(crate) fn reach_expected(
    paths: &Paths,
    budget: Duration,
    notice: &dyn Fn(Duration),
) -> (Reach, Option<Duration>) {
    let known = Unreachable::read(paths);
    let budget = match known {
        Some(u) if u.fresh() => {
            if now_ms().saturating_sub(u.silent) < SILENT_PAUSE.as_millis() as u64 {
                return (Reach::Spent, None);
            }
            Duration::ZERO
        }
        // Stale: this wrapper probes, and the others keep trying once meanwhile.
        Some(u) => {
            let at = now_ms();
            Unreachable { at, ..u }.write(paths);
            budget
        }
        None => budget,
    };
    let started = Instant::now();
    let r = reach_with(paths, budget, notice, &|| daemon_expected(paths));
    let older = |h: &Hello| Hello::ours(Channel::Local).newer_than(h);
    match (&r.0, known) {
        (Reach::Connected(_), Some(_)) => {
            let _ = std::fs::remove_file(paths.dir.join(UNREACHABLE_FILE));
        }
        // Something accepted us and said nothing, be a daemon expected or not.
        (Reach::Spent | Reach::Down, Some(u))
            if budget.is_zero() && started.elapsed() >= HELLO_MIN =>
        {
            let silent = now_ms();
            Unreachable { silent, ..u }.write(paths);
            return (Reach::Spent, None);
        }
        (Reach::Connected(_) | Reach::Down, _) => {}
        (Reach::Mismatch(h), _) if !older(h) => {}
        (Reach::Spent | Reach::Mismatch(_), _) if budget.is_zero() => {}
        (Reach::Spent | Reach::Mismatch(_), _) => Unreachable::again(known).write(paths),
    }
    r
}

/// [`reach`], retrying while `expected()` (a daemon is, or one was asked for). Also how long
/// the retries took, if there were any.
pub(crate) fn reach_with(
    paths: &Paths,
    budget: Duration,
    notice: &dyn Fn(Duration),
    expected: &dyn Fn() -> bool,
) -> (Reach, Option<Duration>) {
    let started = Instant::now();
    let mut backoff = Backoff::new();
    let mut noticed = false;
    let mut retried = false;
    let mut older_since: Option<Instant> = None;
    let older_wait = older_wait();
    loop {
        let left = budget.saturating_sub(started.elapsed()).max(HELLO_MIN);
        let failed = match connect(paths, CONNECT_TIMEOUT) {
            // Never reachable: no budget is spent on it.
            Err(e) if unusable(&e) => return (Reach::Down, None),
            Ok(mut s) => match hello(&mut s, left.min(daemon_timeout())) {
                Ok(HelloReply::Accept) => {
                    return (Reach::Connected(s), retried.then(|| started.elapsed()));
                }
                // Older: an upgrade may be draining it, worth [`OLDER_WAIT`]. Newer: never ours
                // to wait for.
                Ok(HelloReply::Mismatch(h))
                    if Hello::ours(crate::protocol::Channel::Local).newer_than(&h) =>
                {
                    if older_since.get_or_insert_with(Instant::now).elapsed() >= older_wait {
                        return (Reach::Mismatch(h), None);
                    }
                    Reach::Mismatch(h)
                }
                Ok(HelloReply::Mismatch(h)) => return (Reach::Mismatch(h), None),
                Err(_) => Reach::Down,
            },
            Err(_) => Reach::Down,
        };
        // Nothing expected: no budget is spent on it. Expected but the budget is spent,
        // also on an older daemon within [`OLDER_WAIT`]: say so.
        if !expected() {
            return (failed, None);
        }
        let waited = started.elapsed();
        if waited >= budget {
            // Tried once only: an older daemon that answered is what is there.
            let older = budget.is_zero() && matches!(failed, Reach::Mismatch(_));
            return (if older { failed } else { Reach::Spent }, None);
        }
        if !noticed && waited >= RESTART_NOTICE_AFTER {
            noticed = true;
            notice(waited);
        }
        retried = true;
        std::thread::sleep(backoff.next().min(budget - waited));
    }
}

/// Bound `s`'s reads and writes. macOS refuses socket options (EINVAL) once the peer has
/// closed, as a daemon with no thread for us does at once after answering: then `s` is made
/// non-blocking instead (nothing can block on a closed peer) and its answer is still read.
pub(super) fn timeouts(s: &UnixStream, read: Duration, write: Duration) -> io::Result<()> {
    match s
        .set_read_timeout(Some(read))
        .and_then(|()| s.set_write_timeout(Some(write)))
    {
        Ok(()) => Ok(()),
        // Only the peer-closed case; anything else is a lost connection.
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => s.set_nonblocking(true),
        Err(e) => Err(e),
    }
}

/// The local hello on `s`, its reply awaited up to `wait`.
fn hello(s: &mut UnixStream, wait: Duration) -> io::Result<HelloReply> {
    timeouts(s, wait, wait)?;
    // A daemon with no thread for us answers and closes at once (`GiveUp(Overloaded)`), maybe
    // before our hello is written: its reply is still there to read.
    let _ = write_hello(s, &Hello::ours(Channel::Local));
    read_hello_reply(s, Channel::Local)
}

/// The liveness probe: a fresh connection, the hello, then `Control::Ping` answered `Pong`,
/// all within `timeout`. True: the daemon is alive.
pub fn probe(paths: &Paths, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let left = || {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    };
    let Ok(mut s) = connect(paths, CONNECT_TIMEOUT.min(timeout)) else {
        return false;
    };
    let step = |s: &mut UnixStream| -> io::Result<bool> {
        s.set_read_timeout(Some(left()))?;
        s.set_write_timeout(Some(left()))?;
        if client_hello(s, Channel::Local)? != HelloReply::Accept {
            return Ok(false);
        }
        write_frame(s, &ClientMsg::Control(Control::Ping))?;
        s.set_read_timeout(Some(left()))?;
        Ok(matches!(
            read_frame::<_, ServerMsg>(s)?,
            ServerMsg::Control(ControlReply::Pong)
        ))
    };
    step(&mut s).unwrap_or(false) && Instant::now() <= deadline
}

/// Why [`start_on_demand`] could not even ask: no usable service definition.
#[derive(Debug)]
pub(crate) struct NoDefinition(pub io::Error);

impl std::fmt::Display for NoDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no usable on-demand service definition: {}", self.0)
    }
}

impl std::error::Error for NoDefinition {}

/// True if `e` is [`NoDefinition`].
pub(crate) fn no_definition(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<NoDefinition>())
}

/// Ask the service manager for an on-demand daemon (the daemon is never a wrapper's child, so
/// it never inherits an agent's sandbox, rlimits or QoS). Never `posix_spawn`.
///
/// One attempt per machine per window (a reconnect budget), recorded in `<dir>/start.attempt`:
/// within it, wrappers wait for the daemon asked for (until the window ends) rather than ask
/// again, and once the attempt failed they give up at once. The asker holds `<dir>/start.lock`
/// only while it checks and asks; a wrapper that can't have it within `budget` gives up. A
/// starter that finds a daemon listening, or expected, asks for nothing. A socket no daemon of
/// ours could be reached on (a path too long for a socket address, a socket file this user may
/// not connect to, such as one a `sudo` run left, or a path through a file) is
/// [`NoDefinition`] at once: nothing is asked for, nor waited for.
pub(crate) fn start_on_demand(paths: &Paths, budget: Duration) -> io::Result<Attempt> {
    config::create_state_dir(&paths.dir).map_err(|e| io::Error::other(NoDefinition(e)))?;
    let start = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.dir.join(START_LOCK))?;
    let window = reconnect_budget(paths);
    let deadline = Instant::now() + budget;
    let mut backoff = Backoff::new();
    loop {
        if let Some(a) = recent_attempt(paths, window) {
            return a;
        }
        if try_flock(&start, crate::sys::LOCK_EX)? {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "another wrapper is asking for a daemon",
            ));
        }
        std::thread::sleep(backoff.next().min(deadline - now));
    }
    if let Some(a) = recent_attempt(paths, window) {
        return a;
    }
    let found = Attempt {
        at_ms: None,
        until: Instant::now() + window,
    };
    match connect(paths, CONNECT_TIMEOUT) {
        Err(e) if absent(&e) => {}
        // Something listens (or is busy): it was started meanwhile.
        Ok(_) => return Ok(found),
        Err(e) if busy(&e) => return Ok(found),
        Err(e) => {
            let why = format!("{}: {e}", paths.socket.display());
            return Err(io::Error::other(NoDefinition(io::Error::new(
                e.kind(),
                why,
            ))));
        }
    }
    if daemon_expected(paths) {
        return Ok(found);
    }
    let at = now_ms();
    // Attempts waited for in vain since a daemon last came up (which removes the record).
    let vain = match read_attempt(paths) {
        Some(Record::Asked(_, n) | Record::Failed(_, n)) => n,
        None => 0,
    };
    write_attempt(paths, Record::Asked(at, vain));
    let asked = clear_socket(paths).and_then(|ask| {
        if ask {
            ask_service_manager(paths)
        } else {
            Ok(())
        }
    });
    if asked.is_err() {
        // Known at once, and asking again costs little: no longer window for it.
        write_attempt(paths, Record::Failed(now_ms(), 0));
    }
    drop(start);
    asked.map(|()| Attempt {
        at_ms: Some(at),
        until: Instant::now() + window,
    })
}

/// A daemon asked for on demand ([`start_on_demand`]), to be waited for.
pub(crate) struct Attempt {
    /// When it was asked for (ms since the epoch), as recorded; `None`: one was there already.
    at_ms: Option<u64>,
    /// The end of its window.
    until: Instant,
}

impl Attempt {
    /// Whether a daemon was asked for (by this wrapper or another); false: one was found
    /// listening (or expected) already, and nothing was asked for.
    pub(crate) fn asked(&self) -> bool {
        self.at_ms.is_some()
    }

    /// How long the daemon may still take to come up.
    pub(crate) fn left(&self) -> Duration {
        self.until.saturating_duration_since(Instant::now())
    }

    /// Still worth waiting for: no wrapper recorded the attempt failed.
    pub(crate) fn pending(&self, paths: &Paths) -> bool {
        !matches!(read_attempt(paths), Some(Record::Failed(..)))
    }

    /// Waited for in vain: once its window is over, record the attempt failed (unless a daemon
    /// or a newer attempt replaced it), so the compiles behind this one don't wait for it too.
    /// One that was there already but never answered is recorded as [`reach_expected`] does.
    pub(crate) fn give_up(&self, paths: &Paths) {
        if Instant::now() < self.until {
            return;
        }
        match (self.at_ms, read_attempt(paths)) {
            (None, _) => Unreachable::again(Unreachable::read(paths)).write(paths),
            (Some(at), Some(Record::Asked(t, vain))) if t == at => {
                write_attempt(paths, Record::Failed(now_ms(), vain.saturating_add(1)));
            }
            _ => {}
        }
    }
}

/// `<dir>/start.attempt`: one start attempt and its state, with when it entered it, and how
/// many attempts before it (for `Failed`, with it) were waited for in vain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    Asked(u64, u32),
    Failed(u64, u32),
}

fn attempt_file(paths: &Paths) -> std::path::PathBuf {
    paths.dir.join(crate::daemon::server::START_ATTEMPT_FILE)
}

fn read_attempt(paths: &Paths) -> Option<Record> {
    let text = std::fs::read_to_string(attempt_file(paths)).ok()?;
    let mut f = text.split_whitespace();
    let (state, ms) = (f.next()?, f.next()?.parse().ok()?);
    let vain = f.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    match state {
        "asked" => Some(Record::Asked(ms, vain)),
        "failed" => Some(Record::Failed(ms, vain)),
        _ => None,
    }
}

/// Written aside and renamed: a wrapper never reads half of it. Best effort.
fn write_attempt(paths: &Paths, r: Record) {
    let text = match r {
        Record::Asked(ms, vain) => format!("asked {ms} {vain}\n"),
        Record::Failed(ms, vain) => format!("failed {ms} {vain}\n"),
    };
    let tmp = paths
        .dir
        .join(format!(".start.attempt.{}", std::process::id()));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, attempt_file(paths)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The attempt of the last `window`, if any: wait for it, until `window` after it was asked
/// for; or, failed, give up at once, for a window that has [`grown`] with the attempts waited
/// for in vain.
fn recent_attempt(paths: &Paths, window: Duration) -> Option<io::Result<Attempt>> {
    let now = now_ms();
    let left = |t: u64, w: Duration| {
        Duration::from_millis(t.saturating_add(w.as_millis() as u64).saturating_sub(now))
    };
    let record = read_attempt(paths)?;
    // Dated after now: the clock was set back since. Its age is unknown, so it is no attempt
    // (a failure from the future would turn every wrapper away until the clock caught up).
    if matches!(record, Record::Asked(t, _) | Record::Failed(t, _) if t > now) {
        return None;
    }
    match record {
        Record::Asked(t, _) if !left(t, window).is_zero() => Some(Ok(Attempt {
            at_ms: Some(t),
            until: Instant::now() + left(t, window).min(window),
        })),
        Record::Failed(t, vain) if !left(t, grown(window, vain)).is_zero() => Some(Err(
            io::Error::other("the daemon asked for on demand did not come up"),
        )),
        _ => None,
    }
}

/// `flock(op | LOCK_NB)` on `f`: false if someone else holds it.
fn try_flock(f: &File, op: i32) -> io::Result<bool> {
    loop {
        // Closing it releases the lock.
        let Err(e) = crate::sys::flock(f, op | crate::sys::LOCK_NB) else {
            return Ok(true);
        };
        match e.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(e),
        }
    }
}

/// Make way for the daemon about to be asked for: remove a stale socket file. Never
/// the loaded on-demand launchd job's (refused, its backlog is full while its daemon starts;
/// launchd would not create the path again), nor one a daemon may be listening on. True: ask
/// the service manager; false: a daemon is on its way already.
fn clear_socket(paths: &Paths) -> io::Result<bool> {
    if std::fs::symlink_metadata(&paths.socket).is_err() {
        return Ok(true);
    }
    if cfg!(target_os = "macos") && ondemand_loaded(paths)? {
        return Ok(false);
    }
    remove_stale_socket(paths)
}

/// Remove the socket file while holding `daemon.lock` shared: every daemon holds it exclusively
/// (and binds its own socket only under it), so none runs, and none can take it until we let go
/// (a starting daemon waits out a shared holder: [`crate::daemon::server::lock_exclusive`]).
/// False, leaving the file, if a daemon holds it. A file that is not a socket is never removed:
/// an error.
fn remove_stale_socket(paths: &Paths) -> io::Result<bool> {
    // Only ever a socket: anything else there is the user's (a mistyped
    // `MMRC_SOCKET`).
    if std::fs::metadata(&paths.socket).is_ok() && !crate::sys::fs::is_socket(&paths.socket) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} exists and is not a socket: not removing it (check MMRC_SOCKET)",
                paths.socket.display()
            ),
        ));
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.dir.join(crate::daemon::server::DAEMON_LOCK))?;
    if !try_flock(&lock, crate::sys::LOCK_SH)? {
        return Ok(false);
    }
    match std::fs::remove_file(&paths.socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(true),
    }
}

/// `<state dir>/<START_LOCK>`: one wrapper at a time asks for a daemon.
pub const START_LOCK: &str = "start.lock";

/// `launchctl print`'s exit code for a service that is not loaded (measured: 113 "Could not
/// find service"; 112 is a missing domain, 0 loaded).
const LAUNCHCTL_NOT_LOADED: i32 = 113;
/// `launchctl bootstrap`'s exit code for a job already loaded.
const LAUNCHCTL_ALREADY_LOADED: i32 = 37;

/// The launchd domain on-demand jobs are loaded into: `gui/<uid>`, or `user/<uid>` without a
/// GUI login session ([`service::launchd_domain_with`]).
fn launchd_domain() -> io::Result<String> {
    Ok(service::launchd_domain_with(&service_manager("launchctl")?))
}

/// `<domain>/<label>`: the on-demand job of `paths`' socket ([`service::ondemand_label`]).
fn ondemand_service(paths: &Paths) -> io::Result<String> {
    Ok(format!(
        "{}/{}",
        launchd_domain()?,
        service::ondemand_label(&paths.socket)
    ))
}

/// Whether the on-demand launchd job of `paths`' socket is loaded (`launchctl print
/// <domain>/<label>` exits 0): launchd owns its socket path. Only 113 means not loaded; any
/// other failure (112, no such domain) is an error: unknown, so the caller leaves the socket
/// file alone and the attempt is recorded failed.
fn ondemand_loaded(paths: &Paths) -> io::Result<bool> {
    let service = ondemand_service(paths)?;
    let spec = crate::spawn::Spec {
        program: service_manager("launchctl")?,
        args: vec!["print".into(), service.clone().into()],
        env: std::env::vars_os().collect(),
        cwd: None,
    };
    let st = crate::spawn::output_within(&spec, SERVICE_MANAGER_MAX)?.status;
    match st.code() {
        Some(0) => Ok(true),
        Some(LAUNCHCTL_NOT_LOADED) => Ok(false),
        _ => Err(io::Error::other(format!(
            "launchctl print {service}: {st}: whether the on-demand job is loaded is unknown"
        ))),
    }
}

/// The program run as `launchctl` (macOS) or `systemd-run` (Linux). Under `test-hooks` it is
/// always `MMRC_TEST_LAUNCHCTL` (tests never load a real launchd job); unset, there is
/// none.
fn service_manager(real: &str) -> io::Result<std::path::PathBuf> {
    #[cfg(feature = "test-hooks")]
    {
        let _ = real;
        std::env::var_os("MMRC_TEST_LAUNCHCTL")
            .filter(|v| !v.is_empty())
            .map(Into::into)
            .ok_or_else(|| io::Error::other("test build without MMRC_TEST_LAUNCHCTL"))
    }
    #[cfg(not(feature = "test-hooks"))]
    Ok(real.into())
}

/// `launchctl bootstrap <domain> <dir>/launchd/mmrc.ondemand.plist` (its exit code 37,
/// already loaded, counts as success), or `systemd-run --user` on Linux. The job and unit are
/// this socket's own: another state dir's on-demand daemon is never touched.
fn ask_service_manager(paths: &Paths) -> io::Result<()> {
    let no_def = |e: io::Error| io::Error::other(NoDefinition(e));
    let exe = service::program().map_err(no_def)?;
    let env =
        service::daemon_env(&|k| std::env::var_os(k)).map_err(|e| no_def(io::Error::other(e)))?;
    if cfg!(windows) {
        return service::windows::ask(paths, &exe, &env);
    }
    let (program, args, ok_codes): (_, Vec<std::ffi::OsString>, &[i32]) =
        if cfg!(target_os = "macos") {
            let plist = paths
                .dir
                .join(service::ONDEMAND_DIR)
                .join(service::ONDEMAND_PLIST);
            let socket = std::path::absolute(&paths.socket).map_err(no_def)?;
            let text =
                service::ondemand_plist(&exe, &paths.dir.join(service::DAEMON_LOG), &socket, &env);
            std::fs::create_dir_all(paths.dir.join(service::ONDEMAND_DIR))
                .and_then(|()| std::fs::write(&plist, text))
                .map_err(no_def)?;
            let domain = launchd_domain()?;
            (
                service_manager("launchctl")?,
                vec!["bootstrap".into(), domain.into(), plist.into()],
                &[0, LAUNCHCTL_ALREADY_LOADED],
            )
        } else {
            let socket = std::path::absolute(&paths.socket).map_err(no_def)?;
            let args = service::ondemand_run_args(&socket, &exe, &env);
            (service_manager("systemd-run")?, args, &[0])
        };
    let run = |args: Vec<std::ffi::OsString>| -> io::Result<Option<i32>> {
        let spec = crate::spawn::Spec {
            program: program.clone(),
            args,
            env: std::env::vars_os().collect(),
            cwd: None,
        };
        let out = crate::spawn::output_within(&spec, SERVICE_MANAGER_MAX)?;
        match out.status.code() {
            Some(c) if ok_codes.contains(&c) => Ok(Some(c)),
            _ => Err(io::Error::other(format!(
                "{} {}: {}",
                spec.program.display(),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))),
        }
    };
    let code = run(args.clone())?;
    // Loaded already, but its socket path is gone (removed behind launchd's
    // back): launchd never creates it again, so no wrapper could ever reach that job. Boot it
    // out and load it afresh, which binds the path anew.
    if cfg!(target_os = "macos")
        && code == Some(LAUNCHCTL_ALREADY_LOADED)
        && std::fs::symlink_metadata(&paths.socket).is_err()
    {
        let bootout = vec!["bootout".into(), ondemand_service(paths)?.into()];
        run(bootout)?;
        if run(args)? != Some(0) {
            return Err(io::Error::other(
                "the on-demand job stayed loaded without its socket after a bootout",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::paths_in;

    /// The timeout override is a test hook, absent from release builds (which
    /// `scripts/check-release-hooks.sh` also checks).
    #[test]
    fn daemon_timeout_env_requires_feature() {
        let env = |k: &str| (k == "MMRC_DAEMON_TIMEOUT_MS").then(|| "300".to_string());
        let want = if cfg!(feature = "test-hooks") {
            Duration::from_millis(300)
        } else {
            DAEMON_TIMEOUT
        };
        assert_eq!(daemon_timeout_with(&env), want);
        assert_eq!(daemon_timeout_with(&|_| None), DAEMON_TIMEOUT);
    }

    /// A socket another user listens on (as in a state dir under a dir anyone can write) is not
    /// used, neither by a compile nor by a command: it would be sent this user's environment.
    #[test]
    fn another_users_listener_is_not_used() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let _listener = crate::sys::net::UnixListener::bind(&p.socket).unwrap();
        let wait = Duration::from_secs(5);
        let me = crate::sys::euid();
        connect_as(&p, wait, me).unwrap();
        let s = connect(&p, wait).unwrap();
        crate::protocol::own_listener(&s, &p.socket, me).unwrap();
        if me != 0 {
            // As another user sees this one's listener.
            for e in [
                connect_as(&p, wait, me + 1).unwrap_err(),
                crate::protocol::own_listener(&s, &p.socket, me + 1).unwrap_err(),
            ] {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
                assert!(!absent(&e) && !busy(&e), "{e}");
            }
        }
    }

    /// The budget is at least 60 s, and covers an announced drain plus 10 s.
    #[test]
    fn reconnect_budget_covers_announced_drain() {
        if std::env::var_os("MMRC_TEST_RECONNECT_BUDGET_MS").is_some() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        assert_eq!(reconnect_budget(&p), RECONNECT_MIN);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::write(d.path().join("drain.until"), format!("{}", now + 120_000)).unwrap();
        let b = reconnect_budget(&p);
        assert!(
            b > Duration::from_secs(125) && b <= Duration::from_secs(130),
            "{b:?}"
        );
        std::fs::write(d.path().join("drain.until"), format!("{}", now - 1000)).unwrap();
        assert_eq!(reconnect_budget(&p), RECONNECT_MIN, "a past drain");
        // Announced before the clock was set back.
        std::fs::write(
            d.path().join("drain.until"),
            format!("{}", now + 86_400_000),
        )
        .unwrap();
        assert!(reconnect_budget(&p) <= Duration::from_secs(130));
    }

    /// The backoff starts at 10 ms ±50%, doubles and stays within 1 s ±50%.
    #[test]
    fn backoff_doubles_with_jitter() {
        let mut b = Backoff(BACKOFF_FIRST);
        let first = b.next();
        assert!(first >= Duration::from_millis(5) && first <= Duration::from_millis(15));
        let second = b.next();
        assert!(second >= Duration::from_millis(10) && second <= Duration::from_millis(30));
        for _ in 0..20 {
            let d = b.next();
            assert!(d <= Duration::from_millis(1500), "{d:?}");
        }
        assert!(b.next() >= Duration::from_millis(500));
    }

    /// A held `daemon.lock` means a daemon is expected; a free one, or none, does not.
    #[test]
    fn daemon_expected_while_lock_held() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        assert!(!lock_held(&d.path().join("daemon.lock")));
        let f = File::create(d.path().join("daemon.lock")).unwrap();
        assert!(!lock_held(&d.path().join("daemon.lock")));
        assert_eq!(
            crate::sys::flock_rc(&f, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            0
        );
        assert!(lock_held(&d.path().join("daemon.lock")));
        assert!(daemon_expected(&p));
        drop(f);
        // A concurrent test's child forked meanwhile holds the descriptor until it execs.
        let released = (0..100).any(|_| {
            let held = lock_held(&d.path().join("daemon.lock"));
            if held {
                std::thread::sleep(Duration::from_millis(100));
            }
            !held
        });
        assert!(released);
    }

    /// A socket file is removed only while no daemon holds `daemon.lock`.
    #[test]
    fn stale_socket_removed_only_without_daemon_lock() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        drop(crate::sys::net::UnixListener::bind(&p.socket).unwrap());
        let daemon = File::create(d.path().join("daemon.lock")).unwrap();
        assert!(try_flock(&daemon, crate::sys::LOCK_EX).unwrap());
        assert!(!remove_stale_socket(&p).unwrap());
        assert!(p.socket.exists(), "removed under a daemon's lock");
        drop(daemon);
        // A concurrent test's child forked meanwhile holds the descriptor until it execs.
        let removed = (0..100).any(|_| {
            let r = remove_stale_socket(&p).unwrap();
            if !r {
                std::thread::sleep(Duration::from_millis(100));
            }
            r
        });
        assert!(removed && !p.socket.exists());
        assert!(remove_stale_socket(&p).unwrap(), "already gone");
    }

    /// A file at the socket path that is not a socket (a mistyped
    /// `MMRC_SOCKET`) is never removed.
    #[test]
    fn stale_socket_removal_leaves_other_files() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "notes.txt");
        std::fs::write(&p.socket, "mine").unwrap();
        assert!(remove_stale_socket(&p).is_err());
        assert_eq!(std::fs::read_to_string(&p.socket).unwrap(), "mine");
    }

    /// The attempt of the last window is waited for, or (failed) given up on at
    /// once; an older one is no attempt.
    #[test]
    fn start_attempt_lasts_one_window() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let window = Duration::from_secs(60);
        assert!(recent_attempt(&p, window).is_none());
        let now = now_ms();
        write_attempt(&p, Record::Asked(now - 1000, 0));
        let a = recent_attempt(&p, window).unwrap().unwrap();
        assert!(a.left() > Duration::from_secs(57) && a.left() <= Duration::from_secs(59));
        assert!(a.pending(&p));
        a.give_up(&p);
        assert_eq!(
            read_attempt(&p),
            Some(Record::Asked(now - 1000, 0)),
            "window not over"
        );
        let late = Attempt {
            at_ms: Some(now - 1000),
            until: Instant::now(),
        };
        late.give_up(&p);
        assert!(matches!(read_attempt(&p), Some(Record::Failed(_, 1))));
        assert!(!a.pending(&p));
        assert!(recent_attempt(&p, window).unwrap().is_err());
        write_attempt(&p, Record::Failed(now - 61_000, 1));
        assert!(recent_attempt(&p, window).is_none(), "an older failure");
        write_attempt(&p, Record::Asked(now - 61_000, 0));
        assert!(recent_attempt(&p, window).is_none(), "an older attempt");
    }

    /// A wrapper that spends its whole budget on an expected daemon (here: one holding
    /// `daemon.lock` that never listens) says so; the wrappers after it try once, until the
    /// window is over, when one waits a whole budget again. Reaching it clears the record.
    #[test]
    fn unreachable_daemon_costs_one_budget_per_window() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let lock = File::create(d.path().join("daemon.lock")).unwrap();
        // SAFETY: flock on a descriptor we own.
        assert_eq!(
            crate::sys::flock_rc(&lock, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            0
        );
        let budget = Duration::from_millis(400);
        let timed = || {
            let started = Instant::now();
            let (r, _) = reach_expected(&p, budget, &|_| {});
            assert!(matches!(r, Reach::Spent), "{r:?}");
            started.elapsed()
        };
        assert!(timed() >= budget);
        let file = d.path().join(UNREACHABLE_FILE);
        assert!(file.exists());
        assert!(timed() < budget / 2, "a second whole budget");
        // The window is over: one wrapper waits again, and records it anew.
        let old = now_ms() - UNREACHABLE_WINDOW.as_millis() as u64 - 1000;
        std::fs::write(&file, format!("{old}\n")).unwrap();
        assert!(timed() >= budget);
        let at = Unreachable::read(&p).unwrap().at;
        assert!(at > old + 1000, "{at} {old}");
        assert!(timed() < budget / 2);
        // The window after a second wait in vain is twice as long, and so on up to an hour.
        assert_eq!(Unreachable::read(&p).unwrap().times, 2);
        std::fs::write(&file, format!("{old} 2 0\n")).unwrap();
        assert!(timed() < budget / 2, "still in the longer window");
        assert_eq!(grown(UNREACHABLE_WINDOW, 3), UNREACHABLE_WINDOW * 4);
        assert_eq!(grown(UNREACHABLE_WINDOW, u32::MAX), WINDOW_MAX);
        // A daemon answers: the record goes.
        drop(lock);
        let listener = crate::sys::net::UnixListener::bind(&p.socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            crate::protocol::server_hello(&mut s).unwrap();
        });
        let (r, _) = reach_expected(&p, budget, &|_| {});
        assert!(matches!(r, Reach::Connected(_)), "{r:?}");
        server.join().unwrap();
        assert!(!file.exists());
    }

    /// A socket that accepts and says nothing (the service manager's, for a daemon that does
    /// not come up; a stuck daemon's) costs one budget, not a hello timeout per compile: the
    /// next waits [`HELLO_MIN`], and those right after it nothing, expected or not.
    #[test]
    fn silent_socket_costs_one_budget() {
        if std::env::var_os("MMRC_DAEMON_TIMEOUT_MS").is_some() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let _listener = crate::sys::net::UnixListener::bind(&p.socket).unwrap();
        let lock = File::create(d.path().join("daemon.lock")).unwrap();
        assert!(try_flock(&lock, crate::sys::LOCK_EX).unwrap());
        let timed = |budget_ms: u64| {
            let started = Instant::now();
            let (r, _) = reach_expected(&p, Duration::from_millis(budget_ms), &|_| {});
            assert!(matches!(r, Reach::Spent), "{r:?}");
            started.elapsed()
        };
        let slack = Duration::from_secs(5);
        assert!(timed(100) < HELLO_MIN + slack);
        let second = timed(20_000);
        assert!(
            second >= HELLO_MIN && second < HELLO_MIN + slack,
            "{second:?}"
        );
        assert!(timed(20_000) < HELLO_MIN);
        // The same for a socket no daemon is expected on (an on-demand job's).
        drop(lock);
        assert!(timed(20_000) < HELLO_MIN);
        let u = Unreachable::read(&p).unwrap();
        Unreachable { silent: 0, ..u }.write(&p);
        assert!(timed(20_000) < HELLO_MIN + slack);
        assert!(known_unreachable(&p));
    }

    /// An older daemon is waited for once; the compiles after that take its answer at once.
    #[test]
    fn older_daemon_waited_for_once() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        older_daemon(&p);
        let lock = File::create(d.path().join("daemon.lock")).unwrap();
        assert!(try_flock(&lock, crate::sys::LOCK_EX).unwrap());
        Unreachable::again(None).write(&p);
        let started = Instant::now();
        let (r, _) = reach_expected(&p, Duration::from_secs(60), &|_| {});
        assert!(matches!(r, Reach::Mismatch(_)), "{r:?}");
        assert!(started.elapsed() < OLDER_WAIT / 2);
        assert!(known_unreachable(&p));
    }

    /// Attempts waited for in vain lengthen the window in which none is made; one the service
    /// manager refused does not.
    #[test]
    fn vain_start_attempts_grow_rarer() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let window = Duration::from_secs(60);
        let ago = now_ms() - 100_000;
        write_attempt(&p, Record::Failed(ago, 2));
        assert!(recent_attempt(&p, window).unwrap().is_err());
        for vain in [0, 1] {
            write_attempt(&p, Record::Failed(ago, vain));
            assert!(recent_attempt(&p, window).is_none());
        }
        // As written before the count.
        std::fs::write(attempt_file(&p), format!("failed {ago}\n")).unwrap();
        assert_eq!(read_attempt(&p), Some(Record::Failed(ago, 0)));
    }

    /// A `failed` record dated in the future (the clock was set back after
    /// it was written) is no attempt: it must not make every wrapper give up at once until the
    /// clock catches up.
    #[test]
    fn future_dated_attempt_is_stale() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        let window = Duration::from_secs(60);
        let later = now_ms() + 3_600_000;
        write_attempt(&p, Record::Failed(later, 1));
        assert!(
            recent_attempt(&p, window).is_none(),
            "a failure from the future"
        );
        write_attempt(&p, Record::Asked(later, 0));
        assert!(
            recent_attempt(&p, window).is_none(),
            "an attempt from the future"
        );
    }

    /// A daemon standing in for an older one on `p`'s socket: every connection gets a
    /// mismatch reply naming protocol `PROTOCOL_VERSION - 1`, until the test process ends.
    fn older_daemon(p: &Paths) {
        let listener = crate::sys::net::UnixListener::bind(&p.socket).unwrap();
        std::thread::spawn(move || {
            for s in listener.incoming() {
                let Ok(mut s) = s else { return };
                let _ = crate::protocol::read_hello(&mut s);
                let theirs = Hello {
                    channel: Channel::Local,
                    protocol: crate::protocol::PROTOCOL_VERSION - 1,
                    build: "older".into(),
                    wire: 0,
                    time: 0,
                };
                let _ = crate::protocol::write_hello_reply(&mut s, false, &theirs);
            }
        });
    }

    /// An older daemon is waited for as long as its handover may take, which the shortest
    /// budget leaves room for (tests may shorten it under `test-hooks` only).
    #[test]
    fn older_wait_covers_a_handover() {
        assert!(OLDER_WAIT >= crate::daemon::handoff::READY_WAIT);
        assert!(OLDER_WAIT < RECONNECT_MIN);
        if std::env::var_os("MMRC_TEST_OLDER_WAIT_MS").is_none() {
            assert_eq!(older_wait(), OLDER_WAIT);
        }
    }

    /// A budget spent waiting (here on an older daemon, for less than [`OLDER_WAIT`]) is a
    /// spent budget, not a version mismatch; and minor 2: `reach_with` says which, so a
    /// compile is never capped as `ReconnectBudget` without spending one.
    #[test]
    fn spent_budget_is_told_from_nothing_expected() {
        let d = tempfile::tempdir().unwrap();
        let p = paths_in(d.path(), "d.sock");
        older_daemon(&p);
        let budget = Duration::from_millis(300);
        let (r, _) = reach_with(&p, budget, &|_| {}, &|| true);
        assert!(matches!(r, Reach::Spent), "{r:?}");
        // Nothing expected: no budget spent, whatever answered.
        let started = Instant::now();
        let (r, _) = reach_with(&p, Duration::from_secs(30), &|_| {}, &|| false);
        assert!(!matches!(r, Reach::Spent), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Nothing expected and nothing listening: `reach` gives up at once.
    #[test]
    fn reach_down_at_once_when_nothing_expected() {
        if service::installed() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let r = reach(
            &paths_in(d.path(), "d.sock"),
            Duration::from_secs(60),
            &|_| {},
        );
        assert!(matches!(r, Reach::Down), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    const CHILD_ENV: &str = "MMRC_CONNECT_TEST_PLIST_OUT";

    /// The on-demand daemon's environment (its plist's
    /// `EnvironmentVariables`) is exactly [`service::daemon_env`], never the starter's
    /// secrets. Run in a child test process whose real environment holds `FOO_SECRET` and a
    /// hook variable.
    #[cfg(unix)]
    #[test]
    fn ondemand_plist_env_scrubbed() {
        let td = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "wrapper::connect::tests::ondemand_plist_env_scrubbed_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_ENV, td.path())
            .env("FOO_SECRET", "x")
            .env("MMRC_TEST_JOB_OUTPUT_MARKER", "y")
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        assert!(
            out.status.success() && text(&out.stdout).contains("1 passed"),
            "{}\n{}",
            text(&out.stdout),
            text(&out.stderr)
        );
    }

    /// The child of [`ondemand_plist_env_scrubbed`]; does nothing run any other way.
    #[cfg(unix)]
    #[test]
    #[ignore = "run by ondemand_plist_env_scrubbed"]
    fn ondemand_plist_env_scrubbed_child() {
        use std::collections::BTreeMap;
        let Some(dir) = std::env::var_os(CHILD_ENV).map(std::path::PathBuf::from) else {
            return;
        };
        assert_eq!(std::env::var("FOO_SECRET").as_deref(), Ok("x"));
        let env = service::daemon_env(&|k| std::env::var_os(k)).unwrap();
        let text = service::ondemand_plist(
            Path::new("/opt/mmrc"),
            &dir.join("daemon.log"),
            &dir.join("d.sock"),
            &env,
        );
        let plist = service::parse_plist(&text);
        assert_eq!(plist.program, ["/opt/mmrc", "daemon"]);
        let got: BTreeMap<String, String> = plist.env.into_iter().collect();
        let want: BTreeMap<String, String> = env.into_iter().collect();
        assert_eq!(got, want, "exactly the allowlist");
        assert!(!got.contains_key("FOO_SECRET"));
        assert!(!got.contains_key(CHILD_ENV));
        assert_eq!(got["PATH"], service::DAEMON_PATH);
        assert_eq!(
            got.get("MMRC_TEST_JOB_OUTPUT_MARKER").map(String::as_str),
            cfg!(feature = "test-hooks").then_some("y")
        );
    }
}
