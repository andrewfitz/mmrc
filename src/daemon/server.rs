//! Daemon process: single-instance startup, the listening socket, the accept loop, signals.

use crate::config::{Config, Paths};
use crate::daemon::control::handle_connection;
use crate::daemon::hooks::Hooks;
use crate::daemon::janitor::Look;
use crate::daemon::state::{End, State};
use crate::protocol::{Channel, GiveUpReason, Hello, ServerMsg, StartedBy};
use crate::sys::net::{UnixListener, UnixStream};
use anyhow::Context;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A flight leader whose rustc (with its descendants) used no CPU for this long is demoted:
/// its followers elect a new leader. `Options::leader_stall`.
pub const LEADER_STALL: Duration = Duration::from_secs(120);
/// How often leader liveness samples every flight leader's rustc. `Options::liveness_every`.
pub const LIVENESS_EVERY: Duration = Duration::from_secs(5);
/// A flight leader whose rustc has been stopped this long is demoted. `Options::stopped_for`.
pub const STOPPED_FOR: Duration = Duration::from_secs(10);

/// How often a waiting wrapper hears from us (at least every 5 s; the wrapper gives up
/// after 30 s of silence). Below 5 s so scheduling jitter cannot stretch a gap past it.
pub const HEARTBEAT: Duration = Duration::from_secs(4);
/// A leader's handler that makes no progress for this long once its rustc has exited is stuck.
pub const STALL: Duration = Duration::from_secs(60);
/// A handler that makes no progress for this long (outside legitimate waits for a slot or a
/// leader) is given up by the watchdog: its wrapper gets `GiveUp(Stalled)` and runs the
/// compile through the fallback cap. Long, as that is worse than waiting where it is a drive that
/// is slow: one that got hot and throttles writes a few megabytes a second, a step takes minutes
/// there, and rustc beside it, uncached and out of the queue, writes to the same drive. One that
/// does not answer at all is told sooner ([`crate::daemon::drive::HUNG_AFTER`]).
pub const STUCK: Duration = Duration::from_secs(300);
/// How often every open store is evicted regardless of writes (writes past the cap, and a
/// volume below the free-space floor, start a pass at once; so does opening a store).
pub const EVICT_EVERY: Duration = Duration::from_secs(600);
/// The same on a nearly full drive ([`crate::daemon::stores::Stores::drive_is_low`]).
const EVICT_LOW: Duration = Duration::from_secs(60);
/// A cached build no checkout is at any more is deleted this long after its checkout has a newer
/// one ([`crate::store::Store::drop_superseded`]).
const SUPERSEDED_AFTER: Duration = Duration::from_secs(1);

/// How often the storage folder's drive is looked at between budget passes
/// ([`crate::daemon::stores::Stores::make_room`]): builds can fill one in minutes.
const ROOM_EVERY: Duration = Duration::from_secs(30);
/// How often a daemon without its jobserver, fallback cap or pid file (none could be made at
/// the start: a full disk, say) tries to make them again ([`State::retry_jobserver`],
/// [`StartFiles::retry`]).
pub const JOBSERVER_RETRY: Duration = Duration::from_secs(10);
/// How often the counters are saved to `<dir>/stats.json` (also saved on exit).
pub const STATS_EVERY: Duration = Duration::from_secs(10);
/// How often freed memory goes back to the system ([`crate::sys::trim_memory`]).
const TRIM_EVERY: Duration = Duration::from_secs(60);
/// A remote compile whose peer has been silent this long falls back to a local one.
pub const REMOTE_SILENCE: Duration = Duration::from_secs(30);
/// Bound on reaching a peer: ssh connect, authentication and the socket forward, then the
/// peer's `Welcome`. Generous, because a first connection may wait on a slow login.
pub const PEER_CONNECT: Duration = Duration::from_secs(20);
/// ssh's own `ConnectTimeout`: a host that does not answer TCP within this is down, and the
/// rest of [`PEER_CONNECT`] is left for authentication and the forward.
pub const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// ssh `ServerAliveInterval`: how often ssh probes a quiet connection.
pub const PEER_ALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// ssh `ServerAliveCountMax`: unanswered probes before ssh drops the connection (15 s).
pub const PEER_ALIVE_COUNT: u32 = 3;
/// First wait before reconnecting to a peer that failed; doubles per failure.
pub const PEER_BACKOFF: Duration = Duration::from_secs(1);
/// Longest wait between reconnects to a peer that keeps failing.
pub const PEER_BACKOFF_MAX: Duration = Duration::from_secs(300);
/// A consented peer upgrade runs at most once per peer this often.
pub const PEER_UPGRADE_EVERY: Duration = Duration::from_secs(3600);
/// How often a peer pushes its `Load` on a control session: often enough that a client's
/// placement sees slots free up within a compile's startup time.
pub const LOAD_EVERY: Duration = Duration::from_millis(500);
/// How often a peer's other paths are probed while jobs ran lately (twice that otherwise).
pub const PATH_PROBE_EVERY: Duration = Duration::from_secs(30);
/// How often a peer's job session heartbeats while rustc runs: well inside
/// [`REMOTE_SILENCE`], so a live job never looks silent.
pub const PEER_HEARTBEAT: Duration = Duration::from_secs(2);
/// No `Load` for this long means a hung peer (many [`LOAD_EVERY`] periods missed). It also
/// ends the control session, failing its pending requests. The floor: each
/// session's effective value is 6 × the p99 of its `Load` jitter if that is more, so a
/// peer on a jittery network doesn't flap.
pub const PEER_STALE: Duration = Duration::from_secs(10);
/// The effective `peer_stale`'s ceiling: however jittery a peer was, one that
/// hangs is noticed within this.
pub const PEER_STALE_CEILING: Duration = Duration::from_secs(30);
/// A peer whose control session went down stays in the pre-key ownership set this long:
/// a forward that drops for a moment moves no keys. Requests to it meanwhile fail at once.
pub const MEMBER_GRACE: Duration = Duration::from_secs(30);
/// A draining daemon (SIGTERM, SIGINT, a replaced binary) waits at most this long for the
/// requests it admitted before it exits. Service stop timeouts are 10 s longer.
pub const DRAIN_MAX: Duration = Duration::from_secs(120);
/// How long a daemon that handed over stays, past its drain, for the compiles and commands it
/// still runs, this machine's own and other machines': all of them end with it.
pub(crate) const HANDED_MAX: Duration = Duration::from_secs(4 * 3600);
/// A drain a signal began ends the process this long after `drain_max` at the latest, whatever
/// still runs (inside the service managers' 10 s).
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// The saves at an exit get this long; then the process exits without them.
const EXIT_SAVE_MAX: Duration = Duration::from_secs(3);
/// How often a daemon looks whether its state dir and socket path are still the ones it
/// started with.
const GONE_EVERY: Duration = Duration::from_secs(1);
/// How long a wrapper whose connection went silent waits for a fresh connection's `Pong`
/// before it takes the daemon for gone (wrapper side).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// `<dir>/drain.until`: the unix time (ms) a draining daemon may run until, written as the
/// drain starts. Wrappers wait that long, plus 10 s, for the next daemon.
pub const DRAIN_UNTIL_FILE: &str = "drain.until";
/// `<dir>/start.attempt`: a wrapper's request to the service manager for a daemon on demand,
/// pending (`asked <ms>`) or failed (`failed <ms>`): one attempt per window machine-wide. A
/// daemon removes it once it accepts: the attempt is answered.
pub const START_ATTEMPT_FILE: &str = "start.attempt";
/// The janitor reclaims target dirs on a volume with less free space than this, or 5% of the
/// volume if that is more.
pub const JANITOR_FREE: u64 = 20 << 30;
/// A target dir unused this long is idle: the janitor may reclaim it under pressure.
pub const TARGET_IDLE: Duration = Duration::from_secs(3 * 86_400);
/// Below this much free space a store's volume is in emergency: no store writes, no plain-copy
/// restores, the janitor runs at once. It ends at twice as much.
pub const EMERGENCY_FREE: u64 = 2 << 30;
/// A put refused for free space reads it again at most this often.
pub const FLOOR_RECHECK: Duration = Duration::from_secs(10);
/// The watchdog queues a tidy pass this often, at background priority; one also runs
/// once the daemon's first build has finished.
pub const TIDY_EVERY: Duration = Duration::from_secs(86_400);
/// A target dir whose worktree is gone is reclaimed after this long idle, whatever the free
/// space (config `gone_idle_days`).
pub const GONE_IDLE: Duration = Duration::from_secs(86_400);
/// Any target dir is reclaimed after this long idle, whatever the free space (config
/// `stale_idle_days`).
pub const STALE_IDLE: Duration = Duration::from_secs(30 * 86_400);
/// A superseded unit unused this long goes with the tidy pass (config `tidy_unit_days`): one of
/// another command, or of other features, than what was built since. For the others see
/// [`OLDER_KEEP`].
pub const UNIT_KEEP: Duration = Duration::from_secs(86_400);
/// The watchdog queues a budget pass over the storage folder this often (see
/// [`crate::daemon::budget`]).
pub const BUDGET_EVERY: Duration = Duration::from_secs(1800);
/// While the storage folder's drive is nearly full, a budget pass is queued this many times as
/// often.
const LOW_BUDGET_DIVISOR: u32 = 6;
/// A unit in any target dir the daemon served goes this long after a newer build took its place
/// ([`crate::daemon::tidy::replaced_units`]): as soon as that build has ended, unless
/// `tidy_unit_days` says otherwise.
pub const OLDER_KEEP: Duration = Duration::ZERO;
/// In those dirs a unit goes once no build has used it for this long, superseded or
/// not, whatever the budget. Those of each profile dir's newest build, and what they were built
/// from, stay.
pub const UNUSED_KEEP: Duration = Duration::from_secs(86_400);
/// In the storage folder, how long a workspace must be idle to be reclaimed whatever the budget:
/// its checkout gone (as for a target dir elsewhere), not built for long.
pub const WORKSPACE_IDLE: crate::daemon::budget::Idle = crate::daemon::budget::Idle {
    gone: Duration::from_secs(3600),
    stale: Duration::from_secs(7 * 86_400),
    last: Duration::MAX,
};
/// Over budget, a superseded unit unused this long may be pruned.
pub const PRESSURE_KEEP: Duration = Duration::from_secs(2 * 3600);
/// Over budget, how long a workspace must be idle to be reclaimed: its checkout gone, not
/// built for long, and idle a shorter while.
pub const BUDGET_IDLE: crate::daemon::budget::Idle = crate::daemon::budget::Idle {
    gone: Duration::from_secs(600),
    stale: Duration::from_secs(86_400),
    last: Duration::from_secs(3600),
};
/// A toolchain mmrc installed and no request used for this long is uninstalled.
pub const TOOLCHAIN_KEEP: Duration = Duration::from_secs(30 * 86_400);
/// The scrubber reads at most this many bytes per second.
pub const SCRUB_RATE: u64 = 50_000_000;
/// The scrubber spreads a full pass over a store across this long (when that is slower).
pub const SCRUB_PERIOD: Duration = Duration::from_secs(7 * 86_400);
/// The scrubber works in steps this far apart, each with this long's share of its rate.
pub const SCRUB_EVERY: Duration = Duration::from_secs(1);
/// Bytes (of plaintext) each store moves per [`SCRUB_EVERY`] into the tree the encryption
/// switch says ([`crate::store::Store::convert_tick`]).
pub const CONVERT_PER_TICK: u64 = 128 << 20;
/// `listen(2)` backlog: a cold `cargo build -j64` across several checkouts connects in bursts.
pub(crate) const BACKLOG: libc::c_int = 1024;
/// `<dir>/daemon.pid`: the pid of the daemon that holds `daemon.lock` (or the service's), for
/// `mmrc stop` against a daemon that refuses our hello.
pub const PID_FILE: &str = "daemon.pid";

/// `<state dir>/<DAEMON_LOCK>`: held by the daemon from start until after its drain.
pub const DAEMON_LOCK: &str = "daemon.lock";
/// The inherited listening socket of an autostarted daemon (the starter bound it).
pub const LISTEN_FD_ENV: &str = "MMRC_LISTEN_FD";
/// The inherited, locked `daemon.lock` of an autostarted daemon.
pub const LOCK_FD_ENV: &str = "MMRC_LOCK_FD";
/// Stack of a connection's handler thread.
pub const HANDLER_STACK: usize = 256 * 1024;

/// Tunables that tests (and later the CLI) override.
#[derive(Debug, Clone)]
pub struct Options {
    /// Interval between heartbeats to a waiting wrapper.
    pub heartbeat: Duration,
    /// A leader whose rustc exited and whose handler made no progress for this long is stuck:
    /// its followers move on. See [`STALL`].
    pub stall: Duration,
    /// The watchdog gives up on a request's handler after this long without progress. See
    /// [`STUCK`].
    pub watchdog: Duration,
    /// The default store (target dirs on its device, or without a store of their own).
    pub store_root: PathBuf,
    /// Where peers' jobs make their scratch dirs (on the store's volume: `Config::scratch_root`).
    pub scratch_root: PathBuf,
    /// The configured storage folder (`Config::storage`): while it is missing, nothing under
    /// it is opened or created.
    pub storage: Option<PathBuf>,
    /// See [`crate::daemon::drive::HUNG_AFTER`].
    pub drive_hung_after: Duration,
    /// (mount point, store root) overrides for other devices.
    pub store_overrides: Vec<(PathBuf, PathBuf)>,
    /// `Control("shutdown")` exits the process at once, or only stops accepting (tests, and
    /// [`run`], which saves the counters before exiting).
    pub exit_on_shutdown: bool,
    /// Test hooks (no-ops without the `test-hooks` feature).
    pub hooks: Hooks,
    /// A remote compile whose peer is silent this long falls back to a local one.
    pub remote_silence: Duration,
    /// See [`crate::remote::detach::DETACH_GRACE`].
    pub detach_grace: Duration,
    /// The `metered` setting in force (the config's: [`crate::remote::metered`]).
    pub metered: crate::remote::metered::Setting,
    /// See [`PEER_CONNECT`].
    pub peer_connect: Duration,
    /// See [`SSH_CONNECT_TIMEOUT`].
    pub ssh_connect_timeout: Duration,
    /// See [`PEER_ALIVE_INTERVAL`].
    pub peer_alive_interval: Duration,
    /// See [`PEER_ALIVE_COUNT`].
    pub peer_alive_count: u32,
    /// See [`PEER_BACKOFF`].
    pub peer_backoff: Duration,
    /// See [`PEER_BACKOFF_MAX`].
    pub peer_backoff_max: Duration,
    /// See [`PEER_UPGRADE_EVERY`].
    pub peer_upgrade_every: Duration,
    /// The farm's TCP port to listen on (`Some(0)`: any free port); `None`: no listener
    /// (tests of a lone daemon).
    pub farm_port: Option<u16>,
    /// See [`LOAD_EVERY`].
    pub load_every: Duration,
    /// See [`PATH_PROBE_EVERY`].
    pub path_probe_every: Duration,
    /// See [`PEER_HEARTBEAT`].
    pub peer_heartbeat: Duration,
    /// See [`PEER_STALE`] (the floor).
    pub peer_stale: Duration,
    /// See [`PEER_STALE_CEILING`] (an `Options` field like every timeout).
    pub peer_stale_max: Duration,
    /// See [`MEMBER_GRACE`].
    pub member_grace: Duration,
    /// See [`DRAIN_MAX`]; also how long earlier daemons' jobserver FIFOs are kept.
    pub drain_max: Duration,
    /// See [`JANITOR_FREE`].
    pub janitor_free: u64,
    /// See [`TARGET_IDLE`].
    pub target_idle: Duration,
    /// See [`EMERGENCY_FREE`].
    pub emergency_free: u64,
    /// See [`FLOOR_RECHECK`].
    pub floor_recheck: Duration,
    /// See [`SCRUB_RATE`].
    pub scrub_rate: u64,
    /// See [`SCRUB_PERIOD`].
    pub scrub_period: Duration,
    /// See [`crate::daemon::slots::MEM_RESAMPLE`].
    pub mem_resample: Duration,
    /// See [`crate::daemon::slots::KILL_GRACE`].
    pub kill_grace: Duration,
    /// This machine's memory, fixed, instead of sampling it (tests: `MMRC_TEST_MEM`).
    pub test_mem: Option<crate::daemon::memory::MemSample>,
    /// The next this many handler threads fail to spawn (tests: `MMRC_TEST_FAIL_SPAWN=<n>`).
    pub fail_spawns: Arc<std::sync::atomic::AtomicU32>,
    /// The next this many connections can't have a second handle made (tests).
    pub fail_clones: Arc<std::sync::atomic::AtomicU32>,
    /// The process watcher's thread fails to start (tests: `MMRC_TEST_FAIL_PROCWATCH=1`).
    pub fail_procwatch: bool,
    /// See [`LEADER_STALL`].
    pub leader_stall: Duration,
    /// See [`LIVENESS_EVERY`].
    pub liveness_every: Duration,
    /// See [`STOPPED_FOR`].
    pub stopped_for: Duration,
    /// See [`crate::daemon::slots::QUEUE_SAFETY`].
    pub queue_timeout: Duration,
    /// A blocked request's first notice comes once it has waited this long (see
    /// [`crate::notice::FIRST`]), then at most one per `notice_every` ([`crate::notice::EVERY`]).
    pub notice_first: Duration,
    pub notice_every: Duration,
    /// See [`TIDY_EVERY`].
    pub tidy_every: Duration,
    /// See [`GONE_IDLE`].
    pub gone_idle: Duration,
    /// See [`STALE_IDLE`].
    pub stale_idle: Duration,
    /// See [`UNIT_KEEP`].
    pub unit_keep: Duration,
    /// See [`TOOLCHAIN_KEEP`].
    pub toolchain_keep: Duration,
    /// The storage folder's budget in bytes (`None`: sized from its drive, see
    /// [`crate::daemon::budget::auto_budget`]).
    pub storage_budget: Option<u64>,
    /// See [`BUDGET_EVERY`].
    pub budget_every: Duration,
    /// See [`OLDER_KEEP`].
    pub older_keep: Duration,
    /// See [`UNUSED_KEEP`].
    pub unused_keep: Duration,
    /// See [`WORKSPACE_IDLE`].
    pub workspace_idle: crate::daemon::budget::Idle,
    /// See [`PRESSURE_KEEP`].
    pub pressure_keep: Duration,
    /// See [`BUDGET_IDLE`].
    pub budget_idle: crate::daemon::budget::Idle,
}

impl Options {
    pub fn for_paths(paths: &Paths) -> Options {
        Options {
            heartbeat: HEARTBEAT,
            stall: STALL,
            watchdog: STUCK,
            store_root: paths.dir.join("store"),
            scratch_root: paths.dir.join("scratch"),
            storage: None,
            drive_hung_after: crate::daemon::drive::HUNG_AFTER,
            store_overrides: Vec::new(),
            exit_on_shutdown: false,
            hooks: Hooks::default(),
            remote_silence: REMOTE_SILENCE,
            detach_grace: crate::remote::detach::DETACH_GRACE,
            metered: Default::default(),
            peer_connect: PEER_CONNECT,
            ssh_connect_timeout: SSH_CONNECT_TIMEOUT,
            peer_alive_interval: PEER_ALIVE_INTERVAL,
            peer_alive_count: PEER_ALIVE_COUNT,
            peer_backoff: PEER_BACKOFF,
            peer_backoff_max: PEER_BACKOFF_MAX,
            peer_upgrade_every: PEER_UPGRADE_EVERY,
            farm_port: None,
            load_every: LOAD_EVERY,
            path_probe_every: PATH_PROBE_EVERY,
            peer_heartbeat: PEER_HEARTBEAT,
            peer_stale: PEER_STALE,
            peer_stale_max: PEER_STALE_CEILING,
            member_grace: MEMBER_GRACE,
            drain_max: DRAIN_MAX,
            janitor_free: JANITOR_FREE,
            target_idle: TARGET_IDLE,
            emergency_free: EMERGENCY_FREE,
            floor_recheck: FLOOR_RECHECK,
            scrub_rate: SCRUB_RATE,
            scrub_period: SCRUB_PERIOD,
            mem_resample: crate::daemon::slots::MEM_RESAMPLE,
            kill_grace: crate::daemon::slots::KILL_GRACE,
            test_mem: None,
            fail_spawns: Arc::default(),
            fail_clones: Arc::default(),
            fail_procwatch: false,
            leader_stall: LEADER_STALL,
            liveness_every: LIVENESS_EVERY,
            stopped_for: STOPPED_FOR,
            queue_timeout: crate::daemon::slots::QUEUE_SAFETY,
            notice_first: crate::notice::FIRST,
            notice_every: crate::notice::EVERY,
            tidy_every: TIDY_EVERY,
            gone_idle: GONE_IDLE,
            stale_idle: STALE_IDLE,
            unit_keep: UNIT_KEEP,
            toolchain_keep: TOOLCHAIN_KEEP,
            storage_budget: None,
            budget_every: BUDGET_EVERY,
            older_keep: OLDER_KEEP,
            unused_keep: UNUSED_KEEP,
            workspace_idle: WORKSPACE_IDLE,
            pressure_keep: PRESSURE_KEEP,
            budget_idle: BUDGET_IDLE,
        }
    }

    /// [`Options::for_paths`] plus every field the config sets.
    pub fn from_config(paths: &Paths, cfg: &Config) -> Options {
        Options {
            store_overrides: cfg.store_overrides(),
            store_root: cfg.store_root(),
            scratch_root: cfg.scratch_root(),
            storage: cfg.storage_dir(),
            farm_port: Some(cfg.farm_port()),
            ..Options::for_paths(paths)
        }
    }
}

#[cfg(feature = "test-hooks")]
impl Options {
    /// Set test overrides from doc-hidden environment variables (`getenv` reads one), for tests
    /// that run the daemon as a separate process. Values that don't parse are ignored.
    pub(crate) fn apply_test_env(&mut self, getenv: &dyn Fn(&str) -> Option<String>) {
        let ms = |name: &str| {
            getenv(name)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_millis)
        };
        for (name, field) in [
            ("MMRC_TEST_HEARTBEAT_MS", &mut self.heartbeat),
            ("MMRC_TEST_REMOTE_SILENCE_MS", &mut self.remote_silence),
            ("MMRC_TEST_PEER_CONNECT_MS", &mut self.peer_connect),
            ("MMRC_TEST_PEER_BACKOFF_MS", &mut self.peer_backoff),
            ("MMRC_TEST_PEER_STALE_MS", &mut self.peer_stale),
            ("MMRC_TEST_PEER_STALE_MAX_MS", &mut self.peer_stale_max),
            ("MMRC_TEST_MEMBER_GRACE_MS", &mut self.member_grace),
            ("MMRC_TEST_STALL_MS", &mut self.stall),
            ("MMRC_TEST_STALL_MS", &mut self.watchdog),
            ("MMRC_TEST_DRAIN_MAX_MS", &mut self.drain_max),
            ("MMRC_TEST_LEADER_STALL_MS", &mut self.leader_stall),
            ("MMRC_TEST_LIVENESS_MS", &mut self.liveness_every),
            ("MMRC_TEST_STOPPED_FOR_MS", &mut self.stopped_for),
            ("MMRC_TEST_QUEUE_TIMEOUT_MS", &mut self.queue_timeout),
            ("MMRC_TEST_TARGET_IDLE_MS", &mut self.target_idle),
            ("MMRC_TEST_SCRUB_PERIOD_MS", &mut self.scrub_period),
            ("MMRC_TEST_FLOOR_RECHECK_MS", &mut self.floor_recheck),
            ("MMRC_TEST_NOTICE_FIRST_MS", &mut self.notice_first),
            ("MMRC_TEST_NOTICE_EVERY_MS", &mut self.notice_every),
            ("MMRC_TEST_TIDY_EVERY_MS", &mut self.tidy_every),
            ("MMRC_TEST_GONE_IDLE_MS", &mut self.gone_idle),
            ("MMRC_TEST_STALE_IDLE_MS", &mut self.stale_idle),
            ("MMRC_TEST_UNIT_KEEP_MS", &mut self.unit_keep),
            ("MMRC_TEST_TOOLCHAIN_KEEP_MS", &mut self.toolchain_keep),
            ("MMRC_TEST_BUDGET_EVERY_MS", &mut self.budget_every),
            ("MMRC_TEST_OLDER_KEEP_MS", &mut self.older_keep),
            ("MMRC_TEST_UNUSED_KEEP_MS", &mut self.unused_keep),
            ("MMRC_TEST_PRESSURE_KEEP_MS", &mut self.pressure_keep),
            ("MMRC_TEST_BUDGET_GONE_IDLE_MS", &mut self.budget_idle.gone),
            (
                "MMRC_TEST_BUDGET_STALE_IDLE_MS",
                &mut self.budget_idle.stale,
            ),
            ("MMRC_TEST_BUDGET_LAST_IDLE_MS", &mut self.budget_idle.last),
        ] {
            if let Some(d) = ms(name) {
                *field = d;
            }
        }
        if let Some(n) =
            getenv("MMRC_TEST_STORAGE_BUDGET_BYTES").and_then(|v| v.trim().parse().ok())
        {
            self.storage_budget = Some(n);
        }
        // Every store's cap, instead of the config's.
        if let Some(n) = getenv("MMRC_TEST_CAP_BYTES").and_then(|v| v.trim().parse().ok()) {
            self.hooks.set_cap_bytes(n);
        }
        // Free space on every volume: a number of bytes, or a file holding one, read at
        // each look (the real figure while the file holds none).
        if let Some(v) = getenv("MMRC_TEST_FREE_BYTES") {
            let free: crate::daemon::hooks::FreeBytesFn = match v.trim().parse::<u64>() {
                Ok(n) => Arc::new(move |_| Some(n)),
                Err(_) => {
                    let file = PathBuf::from(v);
                    Arc::new(move |p| {
                        std::fs::read_to_string(&file)
                            .ok()
                            .and_then(|t| t.trim().parse().ok())
                            .or_else(|| crate::store::free_bytes(p))
                    })
                }
            };
            self.hooks.set_free_bytes(free);
        }
        if let Some(m) = getenv("MMRC_TEST_MEM") {
            self.test_mem = crate::daemon::memory::parse_test_mem(&m);
        }
        if let Some(l) = getenv("MMRC_TEST_WIRE_LEVEL").and_then(|v| v.trim().parse().ok()) {
            self.hooks.set_wire_level(l);
        }
        if let Some(n) = getenv("MMRC_TEST_FAIL_SPAWN").and_then(|v| v.trim().parse().ok()) {
            self.fail_spawns = Arc::new(std::sync::atomic::AtomicU32::new(n));
        }
        if getenv("MMRC_TEST_FAIL_PROCWATCH").is_some_and(|v| v == "1") {
            self.fail_procwatch = true;
        }
    }
}

/// A daemon instance: shared state plus the accept loop.
#[derive(Debug, Clone)]
pub struct Daemon {
    state: Arc<State>,
}

impl Daemon {
    pub fn new(paths: &Paths, cfg: Config, opts: Options) -> Daemon {
        let state = Arc::new(State::new(paths, cfg, opts));
        crate::daemon::handoff::starting("the storage drive");
        // Before anything asks for a store.
        state.stores.drive().start();
        crate::daemon::handoff::starting("the network");
        if let Some(port) = state.opts.farm_port
            && let Err(e) = crate::daemon::listen::start(&state, port)
        {
            tracing::error!(
                "the farm listener cannot start: {e}; no other machine can reach this one"
            );
            *state
                .farm_listen_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(e.to_string());
        }
        let port = state.farm_port.load(std::sync::atomic::Ordering::Relaxed);
        if port != 0 {
            crate::farm::vpn::start(&state);
        }
        state.peers.start(Arc::downgrade(&state));
        let test_dir = state.opts.hooks.bonjour();
        if port != 0 && (test_dir.is_some() || bonjour_wanted(&|k| std::env::var(k).ok())) {
            crate::farm::nearby::start(&state, port, test_dir);
        }
        crate::farm::ephemeral::start(&state);
        // Leader liveness reports to the state it lives in (weakly: no cycle).
        let weak = Arc::downgrade(&state);
        state
            .liveness
            .on_change(Box::new(move |pid, flight, key, cause| {
                if let Some(st) = weak.upgrade() {
                    st.leader_liveness(pid, flight, key, cause);
                }
            }));
        // Reclaimed target dirs and emergencies, for `mmrc status`.
        let weak = Arc::downgrade(&state);
        state.stores.set_maintenance(Arc::new(move |what| {
            if let Some(st) = weak.upgrade() {
                st.maintenance_event(what);
            }
        }));
        // A tidy pass that leaves a volume short runs the stores' eviction (which hands
        // over to the janitor), and the toolchain step asks what the peers report.
        let weak = Arc::downgrade(&state);
        state.janitor.set_pressure(Arc::new(move || {
            if let Some(st) = weak.upgrade() {
                st.stores.evict();
            }
        }));
        // A budget pass measures the storage folder's stores and holds them to the budget.
        let (usage, limit) = (Arc::downgrade(&state), Arc::downgrade(&state));
        let (stored, indexed) = (Arc::downgrade(&state), Arc::downgrade(&state));
        state
            .janitor
            .set_store_budget(crate::daemon::janitor::StoreBudget {
                indexed: Box::new(move || {
                    (indexed.upgrade()).is_none_or(|st| st.stores.folder_indexed())
                }),
                stored: Box::new(move || {
                    (stored.upgrade()).map_or(0, |st| st.stores.folder_store_bytes())
                }),
                usage: Box::new(move || {
                    usage
                        .upgrade()
                        .map_or_else(Default::default, |st| st.stores.folder_usage())
                }),
                limit: Box::new(move |cap| {
                    if let Some(st) = limit.upgrade() {
                        st.stores.set_budget_cap(cap);
                    }
                }),
            });
        let weak = Arc::downgrade(&state);
        state.janitor.set_peer_toolchains(Arc::new(move || {
            let st = weak.upgrade()?;
            let mut all = Vec::new();
            for p in st.peers.status() {
                // Not reported yet: what it would keep is unknown.
                p.node.as_ref()?;
                all.extend(p.toolchains);
            }
            Some(all)
        }));
        Daemon { state }
    }

    pub fn state(&self) -> &Arc<State> {
        &self.state
    }

    /// Accept connections, one thread each, until `Control::Shutdown` or a drain. Out of
    /// descriptors (or memory), accepting backs off and retries: it never spins and never ends
    /// the daemon. The default store is opened (and so evicted) in the background meanwhile.
    pub fn serve(&self, listener: UnixListener) -> io::Result<()> {
        self.serve_watching(listener, None).map(drop)
    }

    /// [`Daemon::serve`], also handing over once `exe` shows the binary was replaced
    /// ([`Daemon::hand_off`]): accepting goes on until the successor accepts, then it stops
    /// and [`Daemon::drain_handed_off`] runs ([`Daemon::drain`] if no successor came up).
    /// Accepting runs on its own thread, at the highest QoS on macOS, and only accepts and
    /// spawns; this thread waits for the reason to end.
    fn serve_watching(&self, listener: UnixListener, exe: Option<ExeWatch>) -> io::Result<End> {
        let state = self.state.clone();
        let _ = std::thread::Builder::new()
            .name("mmrc-open-store".into())
            .spawn(move || {
                if let Err(e) = state.stores.store_at(&state.opts.store_root) {
                    tracing::error!("opening the default store: {e}");
                }
                // Peers' jobs an earlier daemon left, off every job's path. Here, as accepting
                // must not wait for a slow drive.
                if state.stores.storage_missing().is_none() {
                    crate::remote::job_server::sweep_scratch_in_background(
                        state.opts.scratch_root.clone(),
                    );
                }
            });
        let (tx, rx) = std::sync::mpsc::channel();
        *lock(&self.state.ends) = Some(tx.clone());
        let wake = WakePipe::new()?;
        #[cfg(unix)]
        let listen_fd = {
            use std::os::fd::AsRawFd;
            listener.as_raw_fd()
        };
        let exe_path = exe.as_ref().map(|e| e.path().to_path_buf());
        let accepting = {
            let state = self.state.clone();
            let woken = wake.read_fd();
            std::thread::Builder::new()
                .name("mmrc-accept".into())
                .spawn(move || accept_loop(&state, listener, woken, exe.as_ref(), &tx))?
        };
        // Our own sender is in `state.ends`: this waits for a reason, never for a hang-up.
        let mut why = rx.recv().unwrap_or(End::Shutdown);
        if why == End::Handoff {
            // The accept thread still accepts (it owns the listener, so `listen_fd` is open).
            let handed = match exe_path.as_deref() {
                Some(exe) => self.hand_off(
                    exe,
                    #[cfg(unix)]
                    listen_fd,
                ),
                None => Err(anyhow::anyhow!("the binary's path is not known")),
            };
            if let Err(e) = handed {
                // Told to shut down meanwhile: that, else a drain.
                why = if rx.try_iter().any(|w| w == End::Shutdown) {
                    End::Shutdown
                } else {
                    End::Drain
                };
                tracing::warn!("handing over to a new daemon: {e:#}; {why:?} instead");
            }
        }
        *lock(&self.state.ends) = None;
        wake.wake();
        let listener = accepting
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("the accept thread panicked")))?;
        match why {
            End::Drain => self.drain(listener),
            End::Handoff => self.drain_handed_off(listener),
            End::Shutdown => drop(listener),
        }
        Ok(why)
    }

    /// Hand over to a successor running `exe` (the binary now installed): close the farm
    /// listeners so it can take the farm port, save what this daemon keeps in the state dir
    /// and write none of it from then on, publish what this daemon holds, start the successor
    /// with the listening socket `listener` and `daemon.lock` (Unix), and wait for it to
    /// accept. On an error this daemon drains as it would have without a successor.
    fn hand_off(
        &self,
        exe: &Path,
        #[cfg(unix)] listener: std::os::fd::RawFd,
    ) -> anyhow::Result<()> {
        use crate::daemon::handoff;
        let st = &self.state;
        let began = std::time::Instant::now();
        settled(exe, SETTLE_MAX);
        tracing::info!("handing over to {}", exe.display());
        crate::daemon::listen::close(st);
        // The janitor's records are saved and handed over with it.
        st.stores.stop_janitor();
        persist_stats(st);
        if !st.handoff.begin(st) {
            anyhow::bail!("told to stop");
        }
        // The farm's files are the successor's from here on.
        st.membership.hand_over();
        st.stores.hold_eviction(true);
        // The new daemon starts from these.
        save_indexes(st, true);
        st.handoff.publish(st);
        let by = st
            .started_by
            .get()
            .copied()
            .unwrap_or(StartedBy::Foreground);
        #[cfg(windows)]
        let lock = st.handoff.release_lock();
        let spawned = handoff::spawn_successor(
            exe,
            by,
            &st.paths,
            #[cfg(unix)]
            listener,
            #[cfg(unix)]
            st.handoff.lock_fd(),
        );
        let mut started = None;
        let ready = match spawned {
            Ok(s) => {
                let pid = s.pid();
                started = Some(pid);
                let ok = s.wait_ready(handoff::READY_WAIT);
                if ok {
                    tracing::info!(
                        "the new daemon (pid {pid}) accepts, {} ms after the replace was seen",
                        began.elapsed().as_millis()
                    );
                    st.handoff.set_successor(pid as crate::sys::Pid);
                }
                ok.then_some(())
                    .ok_or_else(|| anyhow::anyhow!("the new daemon (pid {pid}) did not come up"))
            }
            Err(e) => Err(anyhow::Error::from(e).context(format!("starting {}", exe.display()))),
        };
        if let Err(e) = ready {
            st.handoff.unpublish();
            st.handoff.abandon();
            // It may have written its pid already: `mmrc stop` and the keeper look for ours.
            let file = st.paths.dir.join(PID_FILE);
            if let Some(pid) = started
                && std::fs::read_to_string(&file).is_ok_and(|t| t.trim() == pid.to_string())
                && let Err(e) = std::fs::write(&file, format!("{}\n", std::process::id()))
            {
                tracing::warn!("writing {}: {e}", file.display());
            }
            // Without the lock again, another daemon came up meanwhile and keeps the farm's files
            // and the socket path.
            #[cfg(windows)]
            if let Some(f) = lock {
                if !lock_exclusive(&f).unwrap_or(false) {
                    st.handoff.set_superseded();
                    return Err(e);
                }
                st.handoff.set_lock(Some(f));
            }
            st.membership.take_back();
            return Err(e);
        }
        #[cfg(windows)]
        drop(lock);
        // The successor holds it alone from here on: once that has ended, the next daemon must
        // get it, however long this one still drains.
        #[cfg(unix)]
        drop(st.handoff.release_lock());
        st.handoff.set_handed();
        st.admission.give_way();
        Ok(())
    }

    /// Drain after a handoff, accepting already stopped: the successor accepts from the same
    /// listening socket (Unix), so nothing is removed and no `drain.until` written; on
    /// Windows the connections still in this listener's backlog are told to resubmit. Queued
    /// requests, and followers that have relayed nothing, get `GiveUp(Restarting)` and
    /// resubmit to the successor. Then wait until no request connection remains, or
    /// `drain_max`; from then on for this machine's own and then for other machines', at most
    /// [`HANDED_MAX`] each: a command that runs on another machine, or a compile, is lost with
    /// this process, and the successor serves all else. What is held is published until this
    /// machine's own are over.
    pub fn drain_handed_off(&self, listener: UnixListener) {
        let st = &self.state;
        #[cfg(windows)]
        hand_back_backlog(&listener);
        drop(listener);
        let given = st.conns.drain();
        tracing::info!(
            "handed over: {given} requests handed back; waiting up to {:?} for {} more",
            st.opts.drain_max,
            st.conns.len()
        );
        let every = Duration::from_secs(1);
        if !st.conns.wait_empty(st.opts.drain_max) {
            tracing::info!(
                "drain: {} connections still open after {:?}: staying until they end",
                st.conns.len(),
                st.opts.drain_max
            );
            stay(st, "requests of this machine", HANDED_MAX, || {
                st.conns.wait_own(every)
            });
        }
        st.handoff.leave_counts(st);
        st.handoff.unpublish();
        stay(st, "jobs of other machines", HANDED_MAX, || {
            st.conns.wait_peers(every)
        });
    }

    /// Drain, accepting already stopped: new connections go to the next daemon
    /// (an owned socket path is removed, so wrappers retry until the next daemon binds it,
    /// unless that daemon has bound it already ([`crate::daemon::handoff::Handoff::superseded`]);
    /// an activated socket queues them in the service manager's backlog). `drain.until` tells
    /// wrappers how long to wait for that daemon. Queued requests, and followers that have
    /// relayed nothing, get `GiveUp(Restarting)` and resubmit to it. Then wait until no
    /// request connection remains, or `drain_max`.
    pub fn drain(&self, listener: UnixListener) {
        let st = &self.state;
        // Another daemon may run on this state dir now: it does the janitor's work.
        st.stores.stop_janitor();
        st.saved.save();
        if owns_socket(st.started_by.get().copied()) && !st.handoff.superseded() {
            let _ = std::fs::remove_file(&st.paths.socket);
        }
        drop(listener);
        let until = SystemTime::now() + st.opts.drain_max;
        let ms = until
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        // Written aside and renamed: a wrapper never reads half of it.
        let tmp = st
            .paths
            .dir
            .join(format!(".{DRAIN_UNTIL_FILE}.{}", std::process::id()));
        if std::fs::write(&tmp, format!("{ms}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, st.paths.dir.join(DRAIN_UNTIL_FILE));
        }
        let given = st.conns.drain();
        crate::daemon::listen::close(st);
        tracing::info!(
            "draining: {given} requests handed back; waiting up to {:?} for {} more",
            st.opts.drain_max,
            st.conns.len()
        );
        if !st.conns.wait_empty(st.opts.drain_max) {
            tracing::warn!(
                "drain: {} connections still open after {:?}",
                st.conns.len(),
                st.opts.drain_max
            );
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Whether the socket path is the daemon's to remove: not when a service manager owns it.
fn owns_socket(by: Option<StartedBy>) -> bool {
    !matches!(by, Some(StartedBy::Launchd | StartedBy::Systemd))
}

/// The accept thread: accept, spawn a handler thread, repeat, until `woken` is readable (the
/// daemon ends) or `exe` shows a replaced binary (then it asks for a drain). Returns the
/// listener; a fatal accept error ends the daemon.
fn accept_loop(
    state: &Arc<State>,
    listener: UnixListener,
    woken: crate::sys::net::RawSock,
    mut exe: Option<&ExeWatch>,
    ends: &Sender<End>,
) -> io::Result<UnixListener> {
    use crate::sys::net::{POLLIN, entry, raw};
    set_accept_qos();
    let fail = |e: io::Error| {
        let _ = ends.send(End::Shutdown);
        e
    };
    // Non-blocking: a connection gone between `poll` and `accept` must not block the loop.
    listener.set_nonblocking(true).map_err(fail)?;
    // A daemon asked for on demand is here and accepting (us, or one that came up meanwhile).
    // Only now: a daemon that dies earlier in its start, while launchd
    // relaunches it, leaves the attempt to be recorded failed, so compiles cap at once.
    let _ = std::fs::remove_file(state.paths.dir.join(START_ATTEMPT_FILE));
    // A successor tells its predecessor it accepts.
    crate::daemon::handoff::announce_ready();
    let mut backoff = AcceptBackoff::default();
    loop {
        let mut fds = [entry(raw(&listener), POLLIN), entry(woken, POLLIN)];
        // Two sockets that stay open meanwhile; blocks until one is ready.
        if let Err(e) = crate::sys::net::poll(&mut fds, -1) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(fail(e));
        }
        if fds[1].revents != 0 {
            break;
        }
        let stream = match listener.accept() {
            Ok((s, _)) => {
                backoff.accepted();
                s
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
            Err(e) => match backoff.after_error(&e) {
                Some(pause) => {
                    std::thread::sleep(pause);
                    continue;
                }
                None => return Err(fail(e)),
            },
        };
        // BSD hands the listener's O_NONBLOCK on to the accepted socket.
        if stream.set_nonblocking(false).is_err() {
            continue;
        }
        // Checked before the connection is served, so its answer means it was checked.
        let replaced = exe.is_some_and(ExeWatch::replaced);
        serve_one(state, stream);
        if replaced {
            tracing::info!("the mmrc binary was replaced: handing over");
            exe = None;
            let _ = ends.send(End::Handoff);
        }
    }
    // Left non-blocking: after a handoff the successor accepts from the same listener (the flag
    // is shared).
    Ok(listener)
}

/// One thread for `stream`'s connection. Without a thread (out of memory or threads), the
/// wrapper is told `GiveUp(Overloaded)` and runs its compile through the fallback cap:
/// never a dropped connection, which it would retry.
fn serve_one(state: &Arc<State>, stream: UnixStream) {
    serve_one_as(state, stream, crate::sys::euid());
}

/// [`serve_one`] for a daemon run by uid `me`: another user's connection is closed unanswered
/// ([`foreign_peer`]).
fn serve_one_as(state: &Arc<State>, stream: UnixStream, me: crate::sys::Uid) {
    if let Some(uid) = foreign_peer(&stream, me) {
        crate::log::limited("foreign_uid", |n| {
            tracing::warn!(
                "refused a connection from uid {uid}: only this user's are served{}",
                crate::log::more(n)
            )
        });
        return;
    }
    // Shared with the thread, so a failed spawn (which drops the closure) leaves it here.
    let slot = Arc::new(Mutex::new(Some(stream)));
    let theirs = slot.clone();
    let st = state.clone();
    // Only the accept thread counts it down.
    let fails = &state.opts.fail_spawns;
    let fail = fails.load(Ordering::Relaxed) > 0 && fails.fetch_sub(1, Ordering::Relaxed) > 0;
    let spawned = if fail {
        Err(io::Error::other("handler threads disabled"))
    } else {
        std::thread::Builder::new()
            .name("mmrc-conn".into())
            // Thousands may wait at once.
            .stack_size(HANDLER_STACK)
            .spawn(move || {
                let stream = lock(&theirs).take();
                drop(theirs);
                if let Some(stream) = stream
                    && let Err(e) = handle_connection(&st, stream)
                {
                    log_handler_error(&e);
                }
            })
    };
    if spawned.is_err()
        && let Some(stream) = lock(&slot).take()
    {
        state.stats.spawn_failures.fetch_add(1, Ordering::Relaxed);
        turn_away(stream);
    }
}

/// Close `stream`, which can't be served, once its wrapper is told so ([`overloaded`]).
pub(crate) fn turn_away(stream: UnixStream) {
    overloaded(&stream);
    #[cfg(windows)]
    close_once_read(stream);
}

/// Close `stream` without the peer losing what was written to it: Windows resets a connection
/// closed while something its peer sent is unread, and what was on its way to the peer goes
/// with it. It is kept open, unwatched, until one closed [`UNREAD_KEPT`] later (or the daemon
/// ends): by then the peer has read it and hung up.
#[cfg(windows)]
fn close_once_read(stream: UnixStream) {
    static KEPT: Mutex<std::collections::VecDeque<(std::time::Instant, UnixStream)>> =
        Mutex::new(std::collections::VecDeque::new());
    let now = std::time::Instant::now();
    let mut kept = lock(&KEPT);
    while kept
        .front()
        .is_some_and(|(at, _)| now.duration_since(*at) >= UNREAD_KEPT)
    {
        kept.pop_front();
    }
    kept.push_back((now, stream));
}

/// How long [`close_once_read`] keeps a connection at least.
#[cfg(windows)]
const UNREAD_KEPT: Duration = Duration::from_secs(10);

/// The uid of `stream`'s peer if it is another user's (neither `me` nor root, who can reach
/// any socket anyway): refused unserved. The socket's mode keeps others out,
/// but a connect made between its bind and its chmod (a group-writable umask) would stay
/// open. `None` too when the kernel does not say.
pub(crate) fn foreign_peer(stream: &UnixStream, me: crate::sys::Uid) -> Option<crate::sys::Uid> {
    peer_uid(stream).filter(|&u| u != me && u != 0)
}

/// `stream`'s peer's effective uid, if the kernel says.
#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> Option<crate::sys::Uid> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: getpeereid writes two ids into locals.
    (unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

/// `stream`'s peer's user, if the kernel says.
#[cfg(windows)]
fn peer_uid(stream: &UnixStream) -> Option<crate::sys::Uid> {
    crate::sys::net::peer(stream).map(|(_, uid)| uid)
}

/// `stream`'s peer's effective uid, if the kernel says.
#[cfg(all(unix, not(target_os = "macos")))]
fn peer_uid(stream: &UnixStream) -> Option<crate::sys::Uid> {
    // SAFETY: a zeroed ucred is valid; getsockopt writes at most `len` bytes into it.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        ) == 0
    };
    ok.then_some(cred.uid)
}

/// Answer a connection no thread can serve, to be closed then: our hello reply (accepting, so
/// the wrapper reads on), then `GiveUp(Overloaded)`. Never blocks: a fresh connection's send
/// buffer is empty and both fit in it (a write that doesn't fit is dropped).
fn overloaded(stream: &UnixStream) {
    let mut b = Vec::new();
    let _ = crate::protocol::write_hello_reply(&mut b, true, &Hello::ours(Channel::Local));
    let _ = crate::protocol::write_frame(&mut b, &ServerMsg::GiveUp(GiveUpReason::Overloaded));
    if stream.set_nonblocking(true).is_ok() {
        let _ = io::Write::write(&mut &*stream, &b);
    }
}

/// Tell every connection waiting in `listener`'s backlog to resubmit: our hello reply, then
/// `GiveUp(Restarting)`; then it is closed. The successor listens at the socket path now.
#[cfg(windows)]
fn hand_back_backlog(listener: &UnixListener) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    while let Ok((stream, _)) = listener.accept() {
        let mut b = Vec::new();
        let _ = crate::protocol::write_hello_reply(&mut b, true, &Hello::ours(Channel::Local));
        let _ = crate::protocol::write_frame(&mut b, &ServerMsg::GiveUp(GiveUpReason::Restarting));
        if stream.set_nonblocking(true).is_ok() {
            let _ = io::Write::write(&mut &stream, &b);
        }
    }
}

/// The accept thread runs at `QOS_CLASS_USER_INTERACTIVE`: under a load of hundreds of
/// compiles it must still be scheduled within the wrappers' connect timeout.
#[cfg(target_os = "macos")]
fn set_accept_qos() {
    // <pthread/qos.h>; not in the libc crate.
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(qos: libc::c_uint, relpri: libc::c_int) -> libc::c_int;
    }
    const QOS_CLASS_USER_INTERACTIVE: libc::c_uint = 0x21;
    // SAFETY: sets the calling thread's own QoS class; no pointers.
    if unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) } != 0 {
        tracing::warn!("accept thread QoS: {}", io::Error::last_os_error());
    }
}

#[cfg(not(target_os = "macos"))]
fn set_accept_qos() {}

/// A socket pair whose write end wakes the accept thread's `poll` (Windows polls only
/// sockets).
#[cfg(windows)]
struct WakePipe {
    r: UnixStream,
    w: UnixStream,
}

#[cfg(windows)]
impl WakePipe {
    fn new() -> io::Result<WakePipe> {
        let (r, w) = UnixStream::pair()?;
        Ok(WakePipe { r, w })
    }

    fn read_fd(&self) -> crate::sys::net::RawSock {
        crate::sys::net::raw(&self.r)
    }

    fn wake(&self) {
        let _ = io::Write::write(&mut &self.w, &[1u8]);
    }
}

/// A pipe whose write end wakes the accept thread's `poll`.
#[cfg(unix)]
struct WakePipe {
    r: OwnedFd,
    w: OwnedFd,
}

#[cfg(unix)]
impl WakePipe {
    fn new() -> io::Result<WakePipe> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: pipe fills two descriptors we then own.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both were just created and nothing else owns them.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        set_cloexec(r.as_raw_fd())?;
        set_cloexec(w.as_raw_fd())?;
        Ok(WakePipe { r, w })
    }

    fn read_fd(&self) -> RawFd {
        self.r.as_raw_fd()
    }

    fn wake(&self) {
        // SAFETY: a one-byte write from a live buffer to a descriptor we own.
        let _ = unsafe { libc::write(self.w.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    }
}

/// A file's identity: device, inode and modification time.
type FileId = (u64, u64, i64, i64);

fn file_id(path: &Path) -> Option<FileId> {
    use crate::sys::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    let st = crate::sys::fs::stat_of(path, &m).ok()?;
    Some((st.dev, st.ino, m.mtime(), m.mtime_nsec()))
}

/// Notices that the running binary was replaced (`cargo install`, an upgrade): the
/// path it was started from ([`watched_path`]: a symlinked install's link, else the binary's
/// canonical path), resolved at start, stops naming the same file.
#[derive(Debug)]
pub(crate) struct ExeWatch {
    path: PathBuf,
    at_start: FileId,
}

impl ExeWatch {
    /// `None` if the binary's path or identity can't be had (then nothing is watched).
    pub(crate) fn new() -> Option<ExeWatch> {
        let exe = crate::service::daemon_exe().ok()?;
        let argv0 = std::env::args_os().next().map(PathBuf::from);
        ExeWatch::at(watched_path(exe, argv0))
    }

    fn at(path: PathBuf) -> Option<ExeWatch> {
        let at_start = file_id(&path)?;
        Some(ExeWatch { path, at_start })
    }

    /// The path watched: the binary installed there is the one a successor runs.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// True once another file is at the path. A path with no file (uninstalled) is not a
    /// replacement: there is nothing newer to run.
    pub(crate) fn replaced(&self) -> bool {
        file_id(&self.path).is_some_and(|id| id != self.at_start)
    }
}

/// Two looks at a binary this far apart that agree find it whole.
const SETTLE: Duration = Duration::from_millis(200);
/// How long a handoff waits at most for the new binary to be whole.
const SETTLE_MAX: Duration = Duration::from_secs(20);

/// Wait, at most `limit`, until the binary at `path` is whole: one copied into place (not
/// renamed) is there before all of it is. At once if it was last written over a second ago.
fn settled(path: &Path, limit: Duration) {
    let look = || {
        let m = std::fs::metadata(path).ok()?;
        let old = (m.modified().ok()?.elapsed()).is_ok_and(|d| d > Duration::from_secs(1));
        Some((file_id(path)?, m.len(), old))
    };
    let until = std::time::Instant::now() + limit;
    let mut last = look();
    while last.is_none_or(|(_, _, old)| !old) && std::time::Instant::now() < until {
        std::thread::sleep(SETTLE);
        let now = look();
        let same = |a: &(FileId, u64, bool), b: &(FileId, u64, bool)| (a.0, a.1) == (b.0, b.1);
        if let (Some(a), Some(b)) = (&last, &now)
            && same(a, b)
        {
            return;
        }
        last = now;
    }
}

/// The path [`ExeWatch`] watches: the one this daemon was started by when it is a symlink to
/// this binary (a package manager's `<prefix>/bin/mmrc` ->
/// `../Cellar/mmrc/<version>/bin/mmrc`, a Nix profile; an upgrade moves the link and removes
/// the old version), as the service runs it ([`crate::service::program`]). `exe` is that path
/// on macOS, and resolved on Linux, where `argv0` keeps it. Else the canonical path.
fn watched_path(exe: PathBuf, argv0: Option<PathBuf>) -> PathBuf {
    let canon = exe.canonicalize().unwrap_or_else(|_| exe.clone());
    crate::service::stable_path(&canon, std::iter::once(exe).chain(argv0))
}

/// How long `accept` waits after an error it can outlive (out of fds or memory: handlers will
/// close some): 10 ms, doubling per consecutive error up to 50 ms.
#[derive(Debug, Default)]
struct AcceptBackoff {
    errors: u32,
}

impl AcceptBackoff {
    /// The pause before accepting again, or `None` for an error the listener can't recover
    /// from.
    fn after_error(&mut self, e: &io::Error) -> Option<Duration> {
        if !is_transient_accept_error(e) {
            return None;
        }
        let ms = (10u64 << self.errors.min(3)).min(50);
        self.errors = self.errors.saturating_add(1);
        Some(Duration::from_millis(ms))
    }

    fn accepted(&mut self) {
        self.errors = 0;
    }
}

/// Soft `RLIMIT_NOFILE` the daemon wants: 65536 (two fds per connection, plus store and `.d`
/// files, for thousands of waiting wrappers), within `hard` and, on macOS, the per-process
/// maximum (`kern.maxfilesperproc`).
pub fn nofile_target(hard: u64) -> u64 {
    let n = hard.min(65536);
    #[cfg(target_os = "macos")]
    let n = {
        let mut v: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>();
        // SAFETY: the name is NUL-terminated and `v`/`len` describe a writable c_int.
        let ok = unsafe {
            libc::sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut v as *mut libc::c_int).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if ok && v > 0 { n.min(v as u64) } else { n }
    };
    n
}

/// Windows has no descriptor limit to raise (handles are bounded only by memory): the target
/// is in force.
#[cfg(windows)]
pub fn raise_nofile_limit() -> io::Result<u64> {
    Ok(nofile_target(u64::MAX))
}

/// Raise the soft `RLIMIT_NOFILE` to [`nofile_target`] (never lowering it). Returns the soft
/// limit now in force.
#[cfg(unix)]
pub fn raise_nofile_limit() -> io::Result<u64> {
    raise_nofile_to(u64::MAX)
}

/// Raise the soft limit of open files for the cargo this process becomes or starts. Cargo keeps
/// two per job and a few more while each starts, and runs a job for every slot of the farm
/// ([`farm_jobs`]): a shell's 256 (macOS) end a build with "Too many open files". Its programs
/// have the limit too, so no more than that takes.
pub fn raise_nofile_for_cargo() {
    #[cfg(unix)]
    let _ = raise_nofile_to(CARGO_FILES);
}

/// Open files enough for a cargo with the jobs of a large farm: macOS's `OPEN_MAX`.
pub const CARGO_FILES: u64 = 10240;

/// The soft limit of open files (`None`: none, or unknown).
pub fn nofile_soft() -> Option<u64> {
    #[cfg(unix)]
    {
        let mut l = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit only writes the struct we pass.
        let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } == 0;
        (ok && l.rlim_cur != libc::RLIM_INFINITY).then_some(l.rlim_cur)
    }
    #[cfg(windows)]
    None
}

/// [`raise_nofile_limit`], to no more than `most`.
#[cfg(unix)]
fn raise_nofile_to(most: u64) -> io::Result<u64> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit only read and write the struct we pass.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let hard = if l.rlim_max == libc::RLIM_INFINITY {
        u64::MAX
    } else {
        l.rlim_max
    };
    let current = l.rlim_cur;
    let want = nofile_target(hard).min(most);
    if l.rlim_cur != libc::RLIM_INFINITY && want > current {
        // macOS refuses more than OPEN_MAX (10240, <sys/syslimits.h>) in some configurations:
        // fall back to it.
        const OPEN_MAX: u64 = 10240;
        for n in [want, want.min(OPEN_MAX)] {
            if n <= current {
                break;
            }
            l.rlim_cur = n as libc::rlim_t;
            // SAFETY: setrlimit reads the struct we own; it touches no other memory.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) } == 0 {
                return Ok(n);
            }
        }
        return Err(io::Error::last_os_error());
    }
    Ok(current)
}

#[cfg(unix)]
fn is_transient_accept_error(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::ECONNABORTED)
    ) || e.kind() == io::ErrorKind::Interrupted
}

/// WinSock's out-of-sockets, out-of-buffers and aborted-connection errors.
#[cfg(windows)]
fn is_transient_accept_error(e: &io::Error) -> bool {
    use windows_sys::Win32::Networking::WinSock::{WSAECONNABORTED, WSAEMFILE, WSAENOBUFS};
    matches!(
        e.raw_os_error(),
        Some(WSAEMFILE | WSAENOBUFS | WSAECONNABORTED)
    ) || e.kind() == io::ErrorKind::Interrupted
}

/// Wrappers vanish all the time (cargo killed, build interrupted): only log the unexpected.
fn log_handler_error(e: &anyhow::Error) {
    let quiet = e.chain().any(|c| {
        c.downcast_ref::<io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
            )
        })
    });
    if !quiet {
        crate::log::limited("connection", |n| {
            tracing::warn!("connection: {e:#}{}", crate::log::more(n))
        });
    }
}

/// The listener, on Windows: no service manager or starter hands a socket over, so the daemon
/// binds its own under `daemon.lock`. One started by the logon task or on demand
/// (`MMRC_AUTOSTART=1`) is [`StartedBy::Autostart`], the service's task's
/// [`StartedBy::TaskScheduler`]. `None` means another daemon runs.
#[cfg(windows)]
pub fn take_listener(
    paths: &Paths,
) -> anyhow::Result<Option<(StartedBy, Option<File>, UnixListener)>> {
    use crate::daemon::handoff;
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| v == "1");
    let successor = handoff::predecessor().is_some();
    let by = if successor {
        std::env::var(handoff::BY_ENV)
            .ok()
            .and_then(|b| handoff::by_from(&b))
            .unwrap_or(StartedBy::Foreground)
    } else if set(crate::service::windows::SERVICE_TASK_ENV) {
        StartedBy::TaskScheduler
    } else if set(crate::service::AUTOSTART_ENV) {
        StartedBy::Autostart
    } else {
        StartedBy::Foreground
    };
    Ok(bind_single(paths, successor)?.map(|(lock, l)| (by, Some(lock), l)))
}

/// The listener: launchd `launch_activate_socket("Listeners")`, systemd `LISTEN_FDS`/`LISTEN_PID`,
/// or (autostart) the fds named by MMRC_LISTEN_FD/MMRC_LOCK_FD; else bind it here
/// (`mmrc daemon` in the foreground, which takes `daemon.lock` non-blocking and exits 0 if held).
///
/// `None` means another daemon runs. The file, if any, holds `daemon.lock` for as long as it
/// is open. An inherited listener gets `listen(BACKLOG)` again (the kernel takes a new backlog
/// on a listening socket), so a service manager's default backlog never applies.
#[cfg(unix)]
pub fn take_listener(
    paths: &Paths,
) -> anyhow::Result<Option<(StartedBy, Option<File>, UnixListener)>> {
    let getenv = |k: &str| std::env::var(k).ok();
    // The environment's descriptors first: launchd's checkin may start threads (see `run`).
    let inherited = if let Some((by, listen, lock)) = fds_from_predecessor(&getenv) {
        let lock = match lock {
            // SAFETY: the predecessor handed us this descriptor, locked, for us alone.
            Some(fd) => {
                let f = unsafe { File::from_raw_fd(fd) };
                set_cloexec(f.as_raw_fd()).context("inherited daemon.lock")?;
                Some(f)
            }
            None => None,
        };
        Some((by, lock, listen))
    } else if let Some((listen, lock)) = fds_from_starter(&getenv) {
        // SAFETY: the starter handed us this descriptor, locked, for us alone.
        let lock = unsafe { File::from_raw_fd(lock) };
        set_cloexec(lock.as_raw_fd()).context("inherited daemon.lock")?;
        Some((StartedBy::Autostart, Some(lock), listen))
    } else if let Some(fd) = listener_from_systemd(&getenv, std::process::id()) {
        Some((StartedBy::Systemd, None, fd))
    } else {
        listener_from_launchd()?.map(|fd| (StartedBy::Launchd, None, fd))
    };
    if let Some((by, lock, fd)) = inherited {
        // SAFETY: the descriptor was handed to us and nothing else owns it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        set_cloexec(fd.as_raw_fd()).context("inherited listener")?;
        // SAFETY: listen on a socket descriptor we own.
        if unsafe { libc::listen(fd.as_raw_fd(), BACKLOG) } != 0 {
            return Err(io::Error::last_os_error()).context("listen on the inherited socket");
        }
        return Ok(Some((by, lock, UnixListener::from(fd))));
    }
    Ok(bind_single(paths, false)?.map(|(lock, l)| (StartedBy::Foreground, Some(lock), l)))
}

/// The systemd-passed listener (`sd_listen_fds`): fd 3, when `LISTEN_PID` is our `pid` and
/// `LISTEN_FDS` is at least 1. A `LISTEN_PID` of another process was meant for it, not us.
#[cfg(unix)]
fn listener_from_systemd(getenv: &dyn Fn(&str) -> Option<String>, pid: u32) -> Option<RawFd> {
    /// `SD_LISTEN_FDS_START`.
    const FIRST: RawFd = 3;
    let listen_pid: u32 = getenv("LISTEN_PID")?.trim().parse().ok()?;
    let n: u32 = getenv("LISTEN_FDS")?.trim().parse().ok()?;
    (listen_pid == pid && n >= 1).then_some(FIRST)
}

/// The launchd-passed listener (the plist's `Sockets` → `Listeners`), if launchd started us.
#[cfg(target_os = "macos")]
fn listener_from_launchd() -> anyhow::Result<Option<RawFd>> {
    // <launch.h>; in libSystem since macOS 10.10, not in the libc crate.
    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const libc::c_char,
            fds: *mut *mut libc::c_int,
            cnt: *mut libc::size_t,
        ) -> libc::c_int;
    }
    let mut fds: *mut libc::c_int = std::ptr::null_mut();
    let mut cnt: libc::size_t = 0;
    // SAFETY: the name is NUL-terminated; on success launchd returns a malloc'd array of `cnt`
    // descriptors, which we free.
    let err = unsafe { launch_activate_socket(c"Listeners".as_ptr(), &mut fds, &mut cnt) };
    if err != 0 {
        // ESRCH: not started by launchd; ENOENT: no such socket in its plist.
        return match err {
            libc::ESRCH | libc::ENOENT => Ok(None),
            e => Err(io::Error::from_raw_os_error(e)).context("launch_activate_socket"),
        };
    }
    // SAFETY: `fds` holds `cnt` descriptors (see above).
    let all = unsafe { std::slice::from_raw_parts(fds, cnt) }.to_vec();
    // SAFETY: launchd allocated `fds` with malloc for us to free; it was copied above.
    unsafe { libc::free(fds.cast()) };
    // One listener is configured; close any others.
    for &fd in all.iter().skip(1) {
        // SAFETY: a descriptor launchd handed us, used nowhere else.
        unsafe { libc::close(fd) };
    }
    Ok(all.first().copied())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn listener_from_launchd() -> anyhow::Result<Option<RawFd>> {
    Ok(None)
}

/// How the predecessor that handed over to us was started, its listener and (if it held one)
/// its locked `daemon.lock` ([`LISTEN_FD_ENV`], [`LOCK_FD_ENV`]), if we are a successor
/// ([`crate::daemon::handoff`]) and the listener is an open descriptor.
#[cfg(unix)]
fn fds_from_predecessor(
    getenv: &dyn Fn(&str) -> Option<String>,
) -> Option<(StartedBy, RawFd, Option<RawFd>)> {
    use crate::daemon::handoff;
    handoff::predecessor()?;
    let fd = |name: &str| {
        let fd: RawFd = getenv(name)?.trim().parse().ok()?;
        // SAFETY: F_GETFD only reads the descriptor's flags.
        (fd > 2 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0).then_some(fd)
    };
    let by = getenv(handoff::BY_ENV)
        .and_then(|b| handoff::by_from(&b))
        .unwrap_or(StartedBy::Foreground);
    Some((by, fd(LISTEN_FD_ENV)?, fd(LOCK_FD_ENV)))
}

/// The listener and locked `daemon.lock` an autostarting wrapper handed us
/// ([`LISTEN_FD_ENV`], [`LOCK_FD_ENV`]), if both name open descriptors.
#[cfg(unix)]
fn fds_from_starter(getenv: &dyn Fn(&str) -> Option<String>) -> Option<(RawFd, RawFd)> {
    let fd = |name: &str| {
        let fd: RawFd = getenv(name)?.trim().parse().ok()?;
        // SAFETY: F_GETFD only reads the descriptor's flags.
        (fd > 2 && unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0).then_some(fd)
    };
    Some((fd(LISTEN_FD_ENV)?, fd(LOCK_FD_ENV)?))
}

#[cfg(unix)]
fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Become the only daemon for `paths` in the foreground: exclusive non-blocking `flock` on
/// `<dir>/daemon.lock`, then bind the socket. `None` means another daemon runs (the lock is
/// held, or the socket answers). The returned file holds the lock for as long as it is open.
/// A successor (`replace`) takes the socket path over from the predecessor that answers on it.
fn bind_single(paths: &Paths, replace: bool) -> anyhow::Result<Option<(File, UnixListener)>> {
    crate::config::create_state_dir(&paths.dir)
        .with_context(|| format!("creating {}", paths.dir.display()))?;
    let lock_path = paths.dir.join(DAEMON_LOCK);
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    if !lock_exclusive(&lock).context("locking daemon.lock")? {
        return Ok(None);
    }
    if std::fs::symlink_metadata(&paths.socket).is_ok() {
        // Never anything but a socket: Linux refuses a connect to a regular
        // file with ECONNREFUSED, which would read as a stale socket below.
        refuse_non_socket(&paths.socket)?;
        match UnixStream::connect(&paths.socket) {
            // The predecessor, which let go of the lock for us.
            Ok(_) if replace => {
                std::fs::remove_file(&paths.socket).context("removing the predecessor's socket")?
            }
            // A live daemon that does not use our lock (a service's socket, or a different
            // MMRC_DIR with the same socket): never take its socket away.
            Ok(_) => return Ok(None),
            Err(e) if crate::sys::net::nobody_listens(&e) => {
                match std::fs::remove_file(&paths.socket) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).context("removing stale socket"),
                }
            }
            Err(e) => return Err(e).context("probing existing socket"),
        }
    }
    let listener = listen_private(&paths.socket)
        .with_context(|| format!("binding {}", paths.socket.display()))?;
    Ok(Some((lock, listener)))
}

/// An error naming `path` if it exists and is not a socket (followed through a symlink): what
/// is there is the user's (a mistyped `MMRC_SOCKET`), never removed to bind in its place.
fn refuse_non_socket(path: &Path) -> anyhow::Result<()> {
    match std::fs::metadata(path) {
        Ok(_) if !crate::sys::fs::is_socket(path) => anyhow::bail!(
            "{} exists and is not a socket: not replacing it (check MMRC_SOCKET)",
            path.display()
        ),
        _ => Ok(()),
    }
}

/// Take `f`'s `flock` exclusively without waiting on another daemon: `Ok(false)` if one holds
/// it. Wrappers test whether a daemon holds `daemon.lock` by taking it shared for an instant,
/// which makes an exclusive attempt fail spuriously; while a shared lock can still be had (so
/// only such probes hold it), the attempt is retried, for at most 2 s. Still held only shared
/// after that: an error of kind `TimedOut` (no daemon holds it, yet it could not be taken).
pub fn lock_exclusive(f: &File) -> io::Result<bool> {
    const PATIENCE: Duration = Duration::from_secs(2);
    use crate::sys::{LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN, flock};
    let start = std::time::Instant::now();
    loop {
        let e = match flock(f, LOCK_EX | LOCK_NB) {
            Ok(()) => return Ok(true),
            Err(e) => e,
        };
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(e);
        }
        // A shared lock we got is dropped again at once.
        let probes_only = flock(f, LOCK_SH | LOCK_NB).is_ok();
        if probes_only {
            let _ = flock(f, LOCK_UN);
        }
        if !probes_only {
            return Ok(false);
        }
        if start.elapsed() > PATIENCE {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("held shared (by no daemon) for over {PATIENCE:?}"),
            ));
        }
        // A probe holds it for two syscalls: a bounded retry, not a wait on a daemon.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// True if no daemon holds `<dir>/daemon.lock` (or there is no such file): it can be had
/// shared, for an instant. Shared, as a wrapper's probe, so a daemon starting
/// meanwhile waits it out ([`lock_exclusive`]) instead of exiting as "already running";
/// and a shared holder is no daemon.
pub(crate) fn daemon_lock_free(dir: &Path) -> bool {
    match File::open(dir.join(DAEMON_LOCK)) {
        // Closing it releases the lock.
        Ok(f) => crate::sys::flock(&f, crate::sys::LOCK_SH | crate::sys::LOCK_NB).is_ok(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Wait until no daemon holds `<dir>/daemon.lock`, for at most `within`: a blocking shared
/// `flock` on a thread of its own, so the wait ends when the daemon lets go, with no polling.
/// True if it did. On a timeout the thread stays blocked until the daemon
/// exits, then lets go at once.
pub(crate) fn wait_daemon_lock_free(dir: &Path, within: Duration) -> bool {
    let f = match File::open(dir.join(DAEMON_LOCK)) {
        Ok(f) => f,
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let waiting = std::thread::Builder::new()
        .name("mmrc-lock-wait".into())
        .spawn(move || {
            // Closing it releases the lock.
            let _ = tx.send(crate::sys::flock(&f, crate::sys::LOCK_SH).is_ok());
        });
    waiting.is_ok() && rx.recv_timeout(within).unwrap_or(false)
}

/// Bind `path` (creating its parent) and `listen(BACKLOG)`, private to this user: connecting
/// needs write permission on the socket, which the umask may have granted to the group.
/// On Windows the socket inherits its directory's ACL (the user's profile: private already).
pub(crate) fn listen_private(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = listen(path, BACKLOG)?;
    #[cfg(unix)]
    crate::sys::fs::set_mode(path, 0o600)?;
    Ok(listener)
}

/// `bind` and `listen` (WinSock's backlog for AF_UNIX).
#[cfg(windows)]
fn listen(path: &Path, _backlog: i32) -> io::Result<UnixListener> {
    UnixListener::bind(path)
}

/// `socket` + `bind` + `listen(backlog)` (std's `UnixListener::bind` fixes the backlog at 128).
#[cfg(unix)]
fn listen(path: &Path, backlog: libc::c_int) -> io::Result<UnixListener> {
    use crate::sys::fs::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: zeroed sockaddr_un is valid; we fill family and a NUL-terminated path.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long or contains NUL",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    // SAFETY: plain socket syscalls on a descriptor we own (OwnedFd closes it on error).
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        if libc::bind(
            fd.as_raw_fd(),
            &addr as *const libc::sockaddr_un as *const libc::sockaddr,
            len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if libc::listen(fd.as_raw_fd(), backlog) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(UnixListener::from(fd))
    }
}

/// Run the daemon, with the config at `paths.config_file`, on the listener [`take_listener`]
/// finds. Returns `Ok(())` at once if another daemon is running, and once the daemon is done:
/// told to shut down, or drained (SIGTERM, SIGINT). Then it exits 0 for the next one: the
/// service manager restarts it, or a wrapper asks for one on demand. With its binary replaced
/// it hands over to the new binary ([`crate::daemon::handoff`]) and drains; then, on Unix, a
/// process that is no successor itself becomes the keeper, and returns once the daemons after
/// it have all exited. With [`crate::daemon::handoff::KEEPER_ENV`] it is the keeper from the
/// start.
pub fn run(paths: &Paths) -> anyhow::Result<()> {
    // Relative MMRC_DIR / MMRC_SOCKET must survive the chdir below.
    let abs = |p: &Path| std::path::absolute(p).with_context(|| format!("{}", p.display()));
    let paths = &Paths {
        dir: abs(&paths.dir)?,
        socket: abs(&paths.socket)?,
        config_file: abs(&paths.config_file)?,
    };
    crate::sys::few_heaps();
    // Blocked before any thread exists (the log's writer is one; so may be launchd's checkin),
    // so only the signal thread below receives them: delivered to any other thread, SIGHUP
    // would end the daemon.
    #[cfg(unix)]
    let exit_signals = block_exit_signals();
    #[cfg(windows)]
    let exit_signals = crate::sys::exit_event();
    #[cfg(unix)]
    if crate::daemon::handoff::is_keeper() {
        return crate::daemon::handoff::keep(&paths.dir, Some(exit_signals));
    }
    // Read before the environment is cleaned below.
    let successor = crate::daemon::handoff::predecessor().is_some();
    crate::config::create_state_dir(&paths.dir)
        .with_context(|| format!("creating {}", paths.dir.display()))?;
    // Before it is read, so an edit made from here on is seen as one.
    let config_read = crate::daemon::control::config_stamp(&paths.config_file);
    let (cfg, config_error) = Config::load_and_keep_or_last_good(paths);
    // Before the wait below: a binary replaced during it is a replacement.
    let exe = ExeWatch::new();
    // `mmrc setup --storage` may be moving the store: wait for it, before
    // taking the daemon lock (setup waits for that to be free).
    if cfg.storage.is_some() {
        crate::storage::wait_for_migration(&paths.dir);
    }
    let Some((started_by, mut lock, listener)) = take_listener(paths)? else {
        eprintln!(
            "mmrc: a daemon is already running on {}",
            paths.socket.display()
        );
        return Ok(());
    };
    // Once we are the daemon, before anything is logged: the service's stdout and stderr
    // file (launchd's, and the on-demand job's) is rotated, one kept, and we write to a fresh
    // one.
    let service_log = paths.dir.join(crate::service::DAEMON_LOG);
    let rotated = crate::log::rotate_service_log(&service_log, crate::log::SERVICE_LOG_MAX);
    if lock.is_none() {
        // Activated by the service manager: hold `daemon.lock` too, so wrappers see a daemon
        // is expected while it drains or restarts. Not fatal if another holds it.
        lock = activated_lock(&paths.dir);
    }
    if successor || matches!(started_by, StartedBy::Autostart | StartedBy::Systemd) {
        // Not for our children: a `mmrc daemon` among them would take whatever has these
        // numbers in it for its listener.
        for k in [
            LISTEN_FD_ENV,
            LOCK_FD_ENV,
            "LISTEN_PID",
            "LISTEN_FDS",
            "LISTEN_FDNAMES",
            crate::daemon::handoff::FROM_ENV,
            crate::daemon::handoff::BY_ENV,
        ] {
            // SAFETY: no other thread exists yet: the log's writer starts below, and launchd's
            // checkin (which may start some) is not reached for these two.
            unsafe { std::env::remove_var(k) };
        }
    }
    // The service manager owns an activated socket's path; otherwise it is ours to remove.
    let owns_socket = owns_socket(Some(started_by));
    // Wrappers that find no daemon cap their compiles at our core count. Written
    // before the pid file, so whoever sees our pid sees the cap too.
    let cap = crate::wrapper::fallback::write_cap(&paths.dir, cfg.cores());
    // Wrappers read no config: they learn `notices = "off"` from a marker.
    crate::notice::set_marker(&paths.dir, cfg.notices_on());
    // `mmrc stop` finds a daemon of another protocol by it (a failure is logged below,
    // once the log is up).
    let pid_file = paths.dir.join(PID_FILE);
    let pid_written = std::fs::write(&pid_file, format!("{}\n", std::process::id()));
    // Kept alive until `run` returns: dropping it flushes the log.
    let _log = crate::log::init_daemon(&paths.dir, cfg.log_level());
    match rotated {
        Ok(true) => tracing::info!("{} rotated", service_log.display()),
        Ok(false) => {}
        Err(e) => tracing::warn!("rotating {}: {e}", service_log.display()),
    }
    if let Some(e) = &config_error {
        tracing::error!("config: {e}");
    }
    tracing::info!("listening on {} ({started_by:?})", paths.socket.display());
    crate::daemon::handoff::watch_start();
    // What failed is written again below, until it is.
    let mut start_files = StartFiles {
        cap: cap.is_err(),
        pid: pid_written.is_err(),
    };
    if let Err(e) = cap {
        tracing::warn!("writing the fallback cap: {e}");
    }
    if let Err(e) = pid_written {
        tracing::warn!(
            "writing {}: {e} (`mmrc stop` cannot stop this daemon once its protocol differs)",
            pid_file.display()
        );
    }
    // The service's daemon on Windows: the hard links to mmrc follow the binary installed now.
    #[cfg(windows)]
    if let Some(installed) =
        std::env::var_os(crate::service::windows::INSTALLED_EXE_ENV).filter(|p| !p.is_empty())
    {
        for l in crate::activation::renew_links(Path::new(&installed)) {
            tracing::info!("{} renewed", l.display());
        }
    }
    // The service's daemon on a new build: what setup set up follows it, once.
    if matches!(
        started_by,
        StartedBy::Launchd | StartedBy::Systemd | StartedBy::TaskScheduler
    ) && let Some(mmrc) = service_program()
    {
        use crate::setup::refresh;
        crate::daemon::handoff::starting("what setup set up");
        refresh::on_new_build(&paths.dir, crate::build(), || {
            refresh::Place::here(mmrc.clone(), &paths.dir)
        });
        let place = refresh::Place::here(mmrc, &paths.dir);
        let spawned = std::thread::Builder::new()
            .name("mmrc-uninstalled".into())
            .stack_size(256 * 1024)
            .spawn(move || refresh::watch_uninstalled(&place));
        if let Err(e) = spawned {
            tracing::warn!("an uninstalled mmrc will not be noticed: {e}");
        }
    }
    crate::daemon::handoff::starting("what earlier daemons left");
    // An earlier daemon's drain is over: we are its successor.
    let _ = std::fs::remove_file(paths.dir.join(DRAIN_UNTIL_FILE));
    crate::daemon::handoff::sweep(&paths.dir, crate::daemon::handoff::predecessor());
    crate::wrapper::events::prune(&paths.dir, EVENTS_KEPT);
    crate::wrapper::replay::sweep_after(&paths.dir, None);
    // Never pin a mount point; every path we use is absolute.
    std::env::set_current_dir("/").context("chdir /")?;
    // Thousands of waiting wrappers hold two fds each.
    if let Err(e) = raise_nofile_limit() {
        tracing::warn!("raising the open-file limit: {e}");
    }
    crate::daemon::handoff::starting("the config");
    let mut opts = Options::from_config(paths, &cfg);
    // `Control("shutdown")` ends `serve`, and we save the counters below before exiting.
    opts.exit_on_shutdown = false;
    #[cfg(feature = "test-hooks")]
    {
        opts.hooks = Hooks::from_env(&|k| std::env::var(k).ok());
        opts.apply_test_env(&|k| std::env::var(k).ok());
    }
    let daemon = Daemon::new(paths, cfg, opts);
    *(daemon.state().config_read.lock()).unwrap_or_else(|p| p.into_inner()) = config_read;
    let _ = daemon.state().started_by.set(started_by);
    daemon.state().handoff.set_lock(lock.take());
    if let Some(pid) = crate::daemon::handoff::predecessor() {
        tracing::info!("taking over from the daemon with pid {pid}");
        crate::daemon::handoff::Handoff::watch_predecessor(daemon.state(), pid);
    }
    *daemon
        .state()
        .config_error
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = config_error;
    crate::daemon::handoff::starting("the timers");
    // Waking from sleep, or a network change, restarts every peer forward now.
    let weak = Arc::downgrade(daemon.state());
    if let Err(e) = wake::watch(Box::new(move || {
        if let Some(st) = weak.upgrade() {
            // The system tells of one change several times over.
            crate::log::limited("network_changed", |n| {
                tracing::info!(
                    "woke, or the network changed: reconnecting peers{}",
                    crate::log::more(n)
                )
            });
            crate::farm::nearby::networks_changed(&st);
            crate::farm::vpn::changed(&st);
            st.peers.nudge();
        }
    })) {
        tracing::warn!("wake and network watch: {e}");
    }
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-evict".into())
        .spawn(move || {
            let mut looked: Option<(Look, Arc<Config>)> = None;
            loop {
                // Sooner on a drive that runs low.
                let began = std::time::Instant::now();
                while began.elapsed() < EVICT_EVERY {
                    std::thread::sleep(EVICT_LOW);
                    if state.stores.drive_is_low() {
                        break;
                    }
                }
                // An idle machine's pass would size every pool slot and go over the stores for
                // nothing.
                let now = evict_look(&state).map(|l| (l, state.cfg()));
                let idle = matches!((&now, &looked),
                    (Some((n, cfg)), Some((l, then))) if n.same(l) && cfg == then);
                if !idle || state.janitor.short_of_space() {
                    state.stores.evict();
                    if state.cfg().tidy() {
                        let idle = state.cfg().stale_idle().unwrap_or(state.opts.stale_idle);
                        let gone = state.opts.workspace_idle.gone;
                        state.stores.drop_superseded(Some((idle, gone)));
                    }
                    looked = now;
                }
                crate::remote::detach::sweep();
            }
        })
        .context("spawning eviction thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-older".into())
        .spawn(move || {
            let mut seen = 0;
            loop {
                crate::store::wait_superseded(&mut seen);
                // What a build replaces meanwhile goes with it.
                std::thread::sleep(SUPERSEDED_AFTER);
                if state.cfg().tidy() {
                    state.stores.drop_superseded(None);
                }
            }
        })
        .context("spawning the thread that deletes older builds")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-room".into())
        .spawn(move || {
            loop {
                std::thread::sleep(ROOM_EVERY);
                state.stores.make_room();
            }
        })
        .context("spawning the thread that watches the storage drive")?;
    crate::daemon::room::watch(daemon.state())
        .context("spawning the thread that watches the drives builds write to")?;
    // A jobserver, fallback cap or pid file that could not be made at the start is tried again
    // until it is (a full disk at startup, say). The files only until a drain begins: the next
    // daemon writes its own then. If no thread can be had, they stay as they are.
    if !daemon.state().retry_jobserver() || start_files != StartFiles::default() {
        let state = daemon.state().clone();
        let dir = paths.dir.clone();
        let spawned = std::thread::Builder::new()
            .name("mmrc-start-retry".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let pid = std::process::id();
                loop {
                    let js = state.retry_jobserver();
                    let files = state.conns.draining()
                        || state.handoff.handing()
                        || start_files.retry(&dir, state.cfg().cores(), pid);
                    if js && files {
                        break;
                    }
                    std::thread::sleep(JOBSERVER_RETRY);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("what failed at the start is not tried again: {e}");
        }
    }
    // The pools' size, measured now in the background: `status` only reports it, and the
    // first eviction pass is `EVICT_EVERY` away.
    crate::daemon::control::measure_pools(daemon.state().cfg());
    // The tidy watchdog queues a pass every `tidy_every` (the janitor's worker runs it
    // at background priority); one also runs once the first build has finished. It wakes at
    // least every `SAVE_EVERY` to write the units and toolchain uses requests changed (never
    // on a request's thread), and counts `tidy_every` by the wall clock, so a Mac that slept
    // through it tidies on waking.
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-tidy".into())
        .spawn(move || {
            let every = state.opts.tidy_every;
            let budget_every = state.opts.budget_every;
            let tick = every
                .min(budget_every)
                .min(crate::daemon::janitor::SAVE_EVERY);
            let mut last = std::time::SystemTime::now();
            let mut last_budget = last;
            loop {
                std::thread::sleep(tick);
                state.janitor.save_records();
                let now = std::time::SystemTime::now();
                let due = |at: std::time::SystemTime, every| {
                    now.duration_since(at).map_or(true, |d| d >= every)
                };
                if due(last, every) {
                    last = now;
                    last_budget = now;
                    state.janitor.tidy();
                } else if due(last_budget, budget_every / LOW_BUDGET_DIVISOR)
                    && (due(last_budget, budget_every) || state.stores.drive_is_low())
                {
                    last_budget = now;
                    state.janitor.budget();
                }
            }
        })
        .context("spawning tidy thread")?;
    // Re-hash blobs, and convert stores to the encryption switch, at background priority, a
    // step per second.
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-scrub".into())
        .spawn(move || {
            crate::daemon::janitor::background_priority();
            let mut scrubber = crate::daemon::janitor::Scrubber::new(&state.opts);
            loop {
                std::thread::sleep(SCRUB_EVERY);
                // Another daemon serves the stores now.
                if state.handoff.handing() {
                    continue;
                }
                state.stores.seal_tick(CONVERT_PER_TICK);
                state.stores.index_tick();
                let stores = state.stores.open_stores();
                for s in &stores {
                    // A drive that hangs would hold this thread, and every other store with it.
                    if state.stores.hung(s.root()).is_none() {
                        scrubber.tick(s, &state.stats);
                    }
                }
                scrubber.retain(&stores.iter().map(|s| s.root().to_path_buf()).collect());
            }
        })
        .context("spawning scrub thread")?;
    // What `Load`s and `Alive`s carry that touches the disk, sampled here so no peer session
    // ever waits on a drive (one macOS holds behind a permission prompt blocks every call).
    let state = daemon.state().clone();
    state.farm.sampler_started();
    std::thread::Builder::new()
        .name("mmrc-load-sample".into())
        .spawn(move || {
            loop {
                let full = crate::remote::server::store_full(&state);
                let me = state.farm.me(&state);
                state.farm.publish(full, me);
                let passed = state.admission.pass_long_tests();
                if passed > 0 {
                    tracing::info!(
                        "{passed} test programs that have run for a minute gave their slots to \
                         waiting builds"
                    );
                }
                std::thread::sleep(state.opts.load_every * load_periods(&state));
            }
        })
        .context("spawning load sample thread")?;
    // Compiles outside mmrc: their load comes out of the slots.
    if let Some(under) = daemon.state().opts.hooks.unmanaged_scan() {
        let state = daemon.state().clone();
        let own = crate::daemon::unmanaged::Instance {
            dir: state.paths.dir.clone(),
            socket: state.paths.socket.clone(),
            grant_tag: state.grant_tag,
        };
        std::thread::Builder::new()
            .name("mmrc-unmanaged".into())
            .spawn(move || {
                let mut pace = ScanPace::default();
                loop {
                    if pace.due(std::time::Instant::now(), building(&state)) {
                        state.unmanaged.scan(under.as_deref(), &own);
                        state.admission.set_external(state.unmanaged.slots_taken());
                    }
                    std::thread::sleep(crate::daemon::unmanaged::EVERY);
                }
            })
            .context("spawning unmanaged compiles thread")?;
    }
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-stats".into())
        .spawn(move || {
            let mut trimmed = std::time::Instant::now();
            loop {
                std::thread::sleep(STATS_EVERY);
                persist_stats(&state);
                if trimmed.elapsed() >= TRIM_EVERY {
                    crate::sys::trim_memory();
                    trimmed = std::time::Instant::now();
                }
            }
        })
        .context("spawning stats thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-config".into())
        .spawn(move || {
            loop {
                std::thread::sleep(crate::daemon::control::CONFIG_EVERY);
                crate::daemon::control::reload_if_edited(&state);
                if state.extras.due(state.cfg().auto_install == Some(true)) {
                    install_extras(&state, false);
                }
            }
        })
        .context("spawning config thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-tools".into())
        .spawn(move || crate::buildtools::keep(&state))
        .context("spawning tools thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-recheck".into())
        .spawn(move || {
            loop {
                std::thread::sleep(RECHECK_EVERY);
                if state.admission.waiting() > 0 {
                    state.peers.wake_waiting();
                }
            }
        })
        .context("spawning recheck thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-cargo-jobs".into())
        .spawn(move || keep_cargo_jobs(&state))
        .context("spawning cargo jobs thread")?;
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-placement".into())
        .spawn(move || {
            loop {
                std::thread::sleep(crate::placement::live::TICK);
                crate::placement::live::tick(&state);
            }
        })
        .context("spawning placement thread")?;
    // Tests on Windows: one tidy pass each time the `tidy` event is set (SIGUSR1 on Unix).
    #[cfg(all(windows, feature = "test-hooks"))]
    {
        let state = daemon.state().clone();
        let ev = crate::sys::own_event("tidy").context("making the tidy event")?;
        std::thread::Builder::new()
            .name("mmrc-tidy-event".into())
            .spawn(move || {
                loop {
                    crate::sys::wait_event(&ev);
                    state.janitor.tidy();
                }
            })
            .context("spawning tidy event thread")?;
    }
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-signals".into())
        .spawn(move || {
            let mut draining = false;
            loop {
                #[cfg(unix)]
                {
                    let mut sig = 0;
                    // SAFETY: sigwait on a set of signals blocked in every thread.
                    if unsafe { libc::sigwait(&exit_signals, &mut sig) } != 0 {
                        return;
                    }
                    if sig == libc::SIGHUP {
                        // Re-read the config (`reload` logs a failure itself).
                        crate::daemon::control::reload(&state);
                        continue;
                    }
                    // Tests: one tidy pass now.
                    #[cfg(feature = "test-hooks")]
                    if sig == libc::SIGUSR1 {
                        state.janitor.tidy();
                        continue;
                    }
                }
                // Windows: the termination event (`mmrc stop`'s fallback, Ctrl-C, the console
                // closing) stands for SIGTERM and SIGINT.
                #[cfg(windows)]
                {
                    let Some(ev) = exit_signals else { return };
                    crate::sys::wait_event(ev);
                    crate::sys::reset_event(ev);
                }
                // SIGTERM (launchctl, systemctl), SIGINT: drain; `serve` returns
                // once it is over, and the process ends `EXIT_GRACE` after `drain_max` at the
                // latest. A daemon handing over drains anyway, and its successor is told to
                // stop as well.
                let handing = state.handoff.stop();
                if !draining && (handing || state.end(End::Drain)) {
                    draining = true;
                    let st = state.clone();
                    let spawned = std::thread::Builder::new()
                        .name("mmrc-drain-limit".into())
                        .spawn(move || {
                            std::thread::sleep(st.opts.drain_max + EXIT_GRACE);
                            tracing::warn!("the drain ran past its limit: exiting");
                            exit_now(&st, true, owns_socket);
                        });
                    if spawned.is_ok() {
                        continue;
                    }
                }
                // A second one (or no `serve` to drain): save, clean up, exit now.
                exit_now(&state, true, owns_socket);
            }
        })
        .context("spawning signal thread")?;
    let watched = Watched::start(daemon.state(), owns_socket);
    let state = daemon.state().clone();
    std::thread::Builder::new()
        .name("mmrc-gone".into())
        .spawn(move || {
            loop {
                std::thread::sleep(GONE_EVERY);
                let Some(gone) = watched.unwanted(&state) else {
                    continue;
                };
                tracing::warn!("{gone}: exiting");
                // Nothing is saved into a state dir that is gone, nor a socket removed that
                // may be another daemon's.
                exit_now(&state, !matches!(gone, Gone::Dir(_)), false);
            }
        })
        .context("spawning state dir watch thread")?;
    #[cfg(unix)]
    let exe_path = exe.as_ref().map(|e| e.path().to_path_buf());
    let res = daemon.serve_watching(listener, exe);
    // The process exits without dropping the state: the peers' ssh forwards end here.
    daemon.state().peers.stop_all();
    persist_stats(daemon.state());
    daemon.state().targets.save_at_exit();
    daemon.state().janitor.save_at_exit();
    save_indexes(daemon.state(), false);
    if owns_socket && matches!(res, Ok(End::Shutdown)) {
        // Removed after the counters are saved: a gone socket means the daemon is done. (A
        // drain removed it as it began.)
        let _ = std::fs::remove_file(&paths.socket);
    }
    drop(lock);
    drop(daemon.state().handoff.release_lock());
    // The process its starter knows holds the starter's place while the new daemon serves.
    #[cfg(unix)]
    if daemon.state().handoff.handed() && !successor {
        tracing::info!("drained: this process keeps the service's place for the new daemon");
        if let Some(exe) = exe_path {
            drop(_log);
            let e = crate::daemon::handoff::become_keeper(&exe, paths);
            eprintln!("mmrc: becoming the keeper: {e}");
        }
        return crate::daemon::handoff::keep(&paths.dir, None);
    }
    res.map(drop).context("accepting connections")
}

/// Wait until `over` (which itself waits a moment) says that `what` have ended, or `limit`
/// passes, or the daemon that took over has ended: mmrc was stopped, and this process must not
/// hold `daemon.lock` against the next one.
fn stay(st: &State, what: &str, limit: Duration, over: impl Fn() -> bool) {
    let until = Instant::now() + limit;
    let pid_file = st.paths.dir.join(PID_FILE);
    while !over() {
        let serving = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<crate::sys::Pid>().ok());
        if serving.is_some_and(ended) {
            tracing::info!("drain: the new daemon has ended; {what} end here too");
            return;
        }
        if Instant::now() >= until {
            tracing::warn!("drain: {what} still run after {limit:?}");
            return;
        }
    }
}

/// Whether daemon `pid` has ended. The successor is this process's child: ended, it stays a
/// zombie, which [`crate::sys::alive`] can't tell from a running process everywhere, until it is
/// waited for.
fn ended(pid: crate::sys::Pid) -> bool {
    // SAFETY: waitpid on one pid, without blocking or a status; an error for no child of ours.
    #[cfg(unix)]
    if pid > 1 && unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == pid {
        return true;
    }
    !crate::sys::alive(pid)
}

/// The default store's drive and all stores as the eviction timer looks at them ([`Look`]);
/// `None`, so that a pass runs, while the drive hangs or has less than the free-space floor.
fn evict_look(state: &State) -> Option<Look> {
    let root = &state.opts.store_root;
    if state.stores.hung(root).is_some() {
        return None;
    }
    let free =
        (state.opts.hooks.free_bytes(root)).unwrap_or_else(|| crate::store::free_bytes(root));
    if free.is_none_or(|f| f < state.cfg().min_free()) {
        return None;
    }
    Some(Look {
        requests: (state.stats.requests).load(std::sync::atomic::Ordering::Relaxed),
        stored: (state.stores.open_stores().iter()).map(|s| s.bytes()).sum(),
        free,
        at: SystemTime::now(),
    })
}

/// How many [`Options::load_every`] lie between two samples of this machine's load: one while a
/// machine is connected, either way, and one of them builds. Else, and alone, [`ALONE_PERIODS`]:
/// `Load`s come as seldom ([`crate::remote::metered::IDLE_LOADS`]), or nobody is sent any and
/// the sample only keeps the low-power slots current.
fn load_periods(state: &State) -> u32 {
    let served = state.peer_sessions.count(&state.membership.key()).1;
    let connected = served > 0 || !state.peers.sessions().is_empty();
    if connected && state.peers.anyone_builds() {
        1
    } else {
        ALONE_PERIODS
    }
}

/// See [`load_periods`].
const ALONE_PERIODS: u32 = 4;

/// Compiles run here, or may: a request is open or came since the last look, a peer's job
/// runs, or a compile outside mmrc (or a cargo at a build dir's lock) was seen at the last look.
/// The number of requests so far, and whether any of the others holds.
fn building(state: &State) -> (u64, bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let now = state.conns.len() > 0
        || state.stats.served_jobs_running.load(Relaxed) > 0
        || !state.unmanaged.running().is_empty()
        || !state.unmanaged.at_lock().is_empty();
    (state.stats.requests.load(Relaxed), now)
}

/// When to look for compiles outside mmrc: each look asks for the program of every process. Every
/// [`crate::daemon::unmanaged::EVERY`] while something builds here and for [`QUIET_AFTER`] after,
/// else every [`QUIET_SCAN`].
#[derive(Debug, Default)]
struct ScanPace {
    requests: u64,
    /// When something last built here.
    built: Option<std::time::Instant>,
    looked: Option<std::time::Instant>,
}

const QUIET_AFTER: Duration = Duration::from_secs(60);
const QUIET_SCAN: Duration = Duration::from_secs(10);

impl ScanPace {
    /// Whether to look at `now`, [`building`] being `(requests, building)`.
    fn due(&mut self, now: std::time::Instant, (requests, building): (u64, bool)) -> bool {
        if building || requests != self.requests {
            self.built = Some(now);
            self.requests = requests;
        }
        let since = |t: Option<std::time::Instant>| t.map(|t| now.saturating_duration_since(t));
        let quiet = since(self.built).is_none_or(|d| d >= QUIET_AFTER);
        let due = !quiet || since(self.looked).is_none_or(|d| d >= QUIET_SCAN);
        if due {
            self.looked = Some(now);
        }
        due
    }
}

/// [`crate::daemon::stores::Stores::save_indexes`], waiting at most [`EXIT_SAVE_MAX`]: without
/// them the next daemon only takes longer to index the stores.
fn save_indexes(state: &Arc<State>, handing_over: bool) {
    let st = state.clone();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("mmrc-save-index".into())
        .spawn(move || {
            st.stores.save_indexes(handing_over);
            drop(tx);
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(EXIT_SAVE_MAX);
    }
}

/// End the process now: the peers' links are stopped and, with `save`, the counters, targets,
/// units and store indexes saved (and with `remove_socket` the socket path removed), on a thread
/// of their own given [`EXIT_SAVE_MAX`]; then the process exits whether they are done or not.
fn exit_now(state: &Arc<State>, save: bool, remove_socket: bool) -> ! {
    // After a handoff the socket is the successor's, or that of the daemon that came up instead.
    let remove_socket = remove_socket && !state.handoff.handing() && !state.handoff.superseded();
    let st = state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("mmrc-exit".into())
        .spawn(move || {
            st.peers.stop_all();
            if save {
                persist_stats(&st);
                st.targets.save_at_exit();
                st.janitor.save_at_exit();
                st.stores.save_indexes(false);
            }
            if remove_socket {
                // We hold the daemon lock, so the socket is ours.
                let _ = std::fs::remove_file(&st.paths.socket);
            }
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(EXIT_SAVE_MAX);
    }
    std::process::exit(0)
}

/// Why a daemon is no longer wanted ([`Watched::gone`]).
#[derive(Debug)]
enum Gone {
    /// Its state dir was removed or replaced.
    Dir(PathBuf),
    /// Its socket path was removed or replaced.
    Socket(PathBuf),
    /// The test process it was started for has exited (test builds).
    #[cfg_attr(not(feature = "test-hooks"), allow(dead_code))]
    Parent(crate::sys::Pid),
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Gone::Dir(d) => write!(f, "the state dir {} is gone", d.display()),
            Gone::Socket(s) => write!(f, "the socket {} is gone or another's", s.display()),
            Gone::Parent(p) => write!(f, "the test process {p} has exited"),
        }
    }
}

/// What tells a daemon it is still wanted: its state dir, and an owned socket path, as they
/// were when it started; in test builds also the test process named by `MMRC_TEST_PARENT`.
struct Watched {
    dir: PathBuf,
    dir_id: Option<(u64, u64)>,
    socket: PathBuf,
    socket_id: Option<(u64, u64)>,
    /// The test process's pid and its start time.
    parent: Option<(crate::sys::Pid, Option<u64>)>,
}

impl Watched {
    fn start(state: &State, owns_socket: bool) -> Watched {
        let parent = None;
        #[cfg(feature = "test-hooks")]
        let parent = parent.or_else(|| {
            let pid = std::env::var("MMRC_TEST_PARENT")
                .ok()?
                .parse::<crate::sys::Pid>()
                .ok()?;
            Some((pid, crate::daemon::procwatch::start_time(pid)))
        });
        Watched {
            dir: state.paths.dir.clone(),
            dir_id: crate::sys::fs::file_id(&state.paths.dir).ok(),
            socket: state.paths.socket.clone(),
            socket_id: owns_socket
                .then(|| crate::sys::fs::link_id(&state.paths.socket).ok())
                .flatten(),
            parent,
        }
    }

    /// [`Watched::gone`] for the daemon of `state`. One that has begun to end (`state.ends` is
    /// gone) removes its socket itself and waits for the compiles it has; it may have begun
    /// during the look.
    fn unwanted(&self, state: &State) -> Option<Gone> {
        let ending =
            || lock(&state.ends).is_none() || state.conns.draining() || state.handoff.handing();
        let gone = self.gone(ending())?;
        (!matches!(gone, Gone::Socket(_)) || !ending()).then_some(gone)
    }

    /// Why the daemon is no longer wanted, if it is not. A drain removes the socket path
    /// itself: then it is not looked at.
    fn gone(&self, draining: bool) -> Option<Gone> {
        // Only a path that is not there, or is another file: a look that fails otherwise (out
        // of descriptors, say) says nothing.
        let other = |now: std::io::Result<(u64, u64)>, was: (u64, u64)| match now {
            Ok(id) => id != was,
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if let Some(id) = self.dir_id
            && other(crate::sys::fs::file_id(&self.dir), id)
        {
            return Some(Gone::Dir(self.dir.clone()));
        }
        if let Some(id) = self.socket_id
            && !draining
            && other(crate::sys::fs::link_id(&self.socket), id)
        {
            return Some(Gone::Socket(self.socket.clone()));
        }
        if let Some((pid, start)) = self.parent
            && (!crate::sys::alive(pid)
                || (start.is_some() && crate::daemon::procwatch::start_time(pid) != start))
        {
            return Some(Gone::Parent(pid));
        }
        None
    }
}

/// Whether a daemon announces itself and browses with Bonjour: with the `discovery` feature;
/// a test build only when its test sets `MMRC_TEST_DISCOVERY=1` or `MMRC_TEST_BONJOUR`, so
/// test daemons never announce on the network unasked.
fn bonjour_wanted(getenv: &dyn Fn(&str) -> Option<String>) -> bool {
    let _ = getenv;
    #[cfg(feature = "test-hooks")]
    if getenv("MMRC_TEST_DISCOVERY").as_deref() != Some("1")
        && getenv("MMRC_TEST_BONJOUR").is_none()
    {
        return false;
    }
    cfg!(feature = "discovery")
}

/// Wake and network-change notifications: each calls the daemon's callback, which nudges
/// every peer forward ([`crate::remote::peers::Peers::nudge`]). On macOS an `SCDynamicStore`
/// watch on `State:/Network/Global/IPv4` and an `IORegisterForSystemPower` wake callback, on
/// a run loop thread of their own. The frameworks are loaded with `dlopen` by the daemon
/// alone: the binary links none, so a wrapper's exec loads nothing more. Neither needs an
/// entitlement or asks anything. Elsewhere nothing is watched: forwards keep their backoff.
pub(crate) mod wake {
    /// Called on each wake or network change.
    pub type OnWake = Box<dyn Fn() + Send + Sync>;

    /// Start watching, calling `on` for every wake and network change.
    #[cfg(target_os = "macos")]
    pub fn watch(on: OnWake) -> std::io::Result<()> {
        mac::watch(on)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn watch(on: OnWake) -> std::io::Result<()> {
        drop(on);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use super::OnWake;
        use std::ffi::{CStr, c_char, c_void};
        use std::io;
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicU32, Ordering};

        type Ref = *const c_void;
        type CFIndex = isize;
        /// `kCFStringEncodingUTF8`.
        const UTF8: u32 = 0x0800_0100;
        /// `iokit_common_msg(0x270)`, `(0x280)`, `(0x300)`: may the system sleep, it will
        /// sleep, it has powered on.
        const CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;
        const SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
        const SYSTEM_HAS_POWERED_ON: u32 = 0xE000_0300;

        /// The functions used, from the frameworks loaded at run time.
        struct Api {
            cf_string: unsafe extern "C" fn(Ref, *const c_char, u32) -> Ref,
            cf_array: unsafe extern "C" fn(Ref, *const Ref, CFIndex, Ref) -> Ref,
            array_callbacks: Ref,
            default_mode: Ref,
            current_loop: unsafe extern "C" fn() -> Ref,
            add_source: unsafe extern "C" fn(Ref, Ref, Ref),
            run: unsafe extern "C" fn(),
            store_create: unsafe extern "C" fn(
                Ref,
                Ref,
                Option<unsafe extern "C" fn(Ref, Ref, *mut c_void)>,
                *mut c_void,
            ) -> Ref,
            set_keys: unsafe extern "C" fn(Ref, Ref, Ref) -> u8,
            store_source: unsafe extern "C" fn(Ref, Ref, CFIndex) -> Ref,
            register_power: unsafe extern "C" fn(
                *mut c_void,
                *mut *mut c_void,
                unsafe extern "C" fn(*mut c_void, u32, u32, *mut c_void),
                *mut u32,
            ) -> u32,
            port_source: unsafe extern "C" fn(*mut c_void) -> Ref,
            allow_power: unsafe extern "C" fn(u32, isize) -> i32,
        }

        // SAFETY: the pointers are immutable framework constants, used from one thread.
        unsafe impl Send for Api {}
        unsafe impl Sync for Api {}

        static ON_WAKE: OnceLock<OnWake> = OnceLock::new();
        static API: OnceLock<Api> = OnceLock::new();
        /// `IORegisterForSystemPower`'s root port: sleep notifications are answered on it.
        static ROOT_PORT: AtomicU32 = AtomicU32::new(0);

        fn open(path: &CStr) -> io::Result<*mut c_void> {
            // SAFETY: a NUL-terminated path; the handle is kept for the process's life.
            let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            if h.is_null() {
                return Err(io::Error::other(format!("dlopen {path:?} failed")));
            }
            Ok(h)
        }

        fn sym(h: *mut c_void, name: &CStr) -> io::Result<*mut c_void> {
            // SAFETY: `h` is a live dlopen handle, `name` NUL-terminated.
            let p = unsafe { libc::dlsym(h, name.as_ptr()) };
            if p.is_null() {
                return Err(io::Error::other(format!("no {name:?}")));
            }
            Ok(p)
        }

        /// Symbol `p` as the C function pointer type `F`.
        ///
        /// # Safety
        /// `p` must be a function with exactly `F`'s signature.
        unsafe fn func<F: Copy>(p: *mut c_void) -> F {
            assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
            // SAFETY: same size (checked), and the caller vouches for the signature.
            unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) }
        }

        fn load() -> io::Result<Api> {
            let cf = open(c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")?;
            let sc = open(
                c"/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration",
            )?;
            let io = open(c"/System/Library/Frameworks/IOKit.framework/IOKit")?;
            // SAFETY: each symbol has the C signature it is transmuted to (Apple's headers);
            // the data symbols are read as the constants they are.
            unsafe {
                Ok(Api {
                    cf_string: func(sym(cf, c"CFStringCreateWithCString")?),
                    cf_array: func(sym(cf, c"CFArrayCreate")?),
                    array_callbacks: sym(cf, c"kCFTypeArrayCallBacks")?.cast_const(),
                    default_mode: *sym(cf, c"kCFRunLoopDefaultMode")?.cast::<Ref>(),
                    current_loop: func(sym(cf, c"CFRunLoopGetCurrent")?),
                    add_source: func(sym(cf, c"CFRunLoopAddSource")?),
                    run: func(sym(cf, c"CFRunLoopRun")?),
                    store_create: func(sym(sc, c"SCDynamicStoreCreate")?),
                    set_keys: func(sym(sc, c"SCDynamicStoreSetNotificationKeys")?),
                    store_source: func(sym(sc, c"SCDynamicStoreCreateRunLoopSource")?),
                    register_power: func(sym(io, c"IORegisterForSystemPower")?),
                    port_source: func(sym(io, c"IONotificationPortGetRunLoopSource")?),
                    allow_power: func(sym(io, c"IOAllowPowerChange")?),
                })
            }
        }

        fn fire() {
            if let Some(f) = ON_WAKE.get() {
                f();
            }
        }

        unsafe extern "C" fn network_changed(_store: Ref, _keys: Ref, _info: *mut c_void) {
            fire();
        }

        unsafe extern "C" fn power(
            _refcon: *mut c_void,
            _service: u32,
            msg: u32,
            arg: *mut c_void,
        ) {
            match msg {
                // Never hold sleep up: answered at once.
                CAN_SYSTEM_SLEEP | SYSTEM_WILL_SLEEP => {
                    if let Some(api) = API.get() {
                        // SAFETY: the root port IORegisterForSystemPower returned; `arg` is the
                        // notification id it gave.
                        unsafe {
                            (api.allow_power)(ROOT_PORT.load(Ordering::Relaxed), arg as isize)
                        };
                    }
                }
                SYSTEM_HAS_POWERED_ON => fire(),
                _ => {}
            }
        }

        /// Set both sources up on this thread's run loop. Err if either can't be.
        fn arm(api: &Api) -> io::Result<()> {
            // SAFETY: Core Foundation calls with valid arguments; what they create lives for
            // the process (the run loop never returns).
            unsafe {
                let name = (api.cf_string)(std::ptr::null(), c"mmrc".as_ptr(), UTF8);
                let store = (api.store_create)(
                    std::ptr::null(),
                    name,
                    Some(network_changed),
                    std::ptr::null_mut(),
                );
                if store.is_null() {
                    return Err(io::Error::other("SCDynamicStoreCreate failed"));
                }
                let key = (api.cf_string)(
                    std::ptr::null(),
                    c"State:/Network/Global/IPv4".as_ptr(),
                    UTF8,
                );
                let keys = (api.cf_array)(std::ptr::null(), &key, 1, api.array_callbacks);
                if (api.set_keys)(store, keys, std::ptr::null()) == 0 {
                    return Err(io::Error::other("SCDynamicStoreSetNotificationKeys failed"));
                }
                let rl = (api.current_loop)();
                let src = (api.store_source)(std::ptr::null(), store, 0);
                if src.is_null() {
                    return Err(io::Error::other("SCDynamicStoreCreateRunLoopSource failed"));
                }
                (api.add_source)(rl, src, api.default_mode);
                let mut port: *mut c_void = std::ptr::null_mut();
                let mut notifier = 0u32;
                let root =
                    (api.register_power)(std::ptr::null_mut(), &mut port, power, &mut notifier);
                if root == 0 || port.is_null() {
                    return Err(io::Error::other("IORegisterForSystemPower failed"));
                }
                ROOT_PORT.store(root, Ordering::Relaxed);
                (api.add_source)(rl, (api.port_source)(port), api.default_mode);
            }
            Ok(())
        }

        pub fn watch(on: OnWake) -> io::Result<()> {
            if ON_WAKE.set(on).is_err() {
                return Err(io::Error::other("already watching"));
            }
            let api = load()?;
            let _ = API.set(api);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("mmrc-wake".into())
                .spawn(move || {
                    let Some(api) = API.get() else { return };
                    let armed = arm(api);
                    let ok = armed.is_ok();
                    let _ = tx.send(armed);
                    if ok {
                        // SAFETY: runs this thread's run loop for the life of the process.
                        unsafe { (api.run)() };
                    }
                })?;
            rx.recv()
                .unwrap_or_else(|_| Err(io::Error::other("the wake thread ended")))
        }
    }
}

/// How long wrapper event files and notice markers are kept (pruned at start).
const EVENTS_KEPT: Duration = crate::wrapper::events::KEPT;

/// The mmrc binary the service runs: on Windows the installed one its task names (the daemon
/// may run a copy of it), elsewhere this one.
fn service_program() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(p) =
        std::env::var_os(crate::service::windows::INSTALLED_EXE_ENV).filter(|p| !p.is_empty())
    {
        return Some(PathBuf::from(p));
    }
    crate::service::program().ok()
}

/// `<dir>/daemon.lock`, taken exclusively, for a daemon the service manager started; `None`
/// (logged) if it can't be had.
fn activated_lock(dir: &Path) -> Option<File> {
    let path = dir.join(DAEMON_LOCK);
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .ok()?;
    match lock_exclusive(&f) {
        Ok(true) => {
            #[cfg(unix)]
            set_cloexec(f.as_raw_fd()).ok()?;
            Some(f)
        }
        Ok(false) => {
            tracing::warn!("{} is held by another process", path.display());
            None
        }
        Err(e) => {
            tracing::warn!("locking {}: {e}", path.display());
            None
        }
    }
}

/// Block SIGTERM, SIGINT and SIGHUP (and, for tests, SIGUSR1: a tidy pass now) in the
/// calling thread (and threads it spawns later); the returned set is for `sigwait`. Then their
/// dispositions go back to the default: one ignored by whoever started us
/// (`nohup cargo build`, a background job; posix_spawn keeps `SIG_IGN`) would be discarded when
/// sent, never reaching `sigwait`. Blocked first, so the default action never runs. Child
/// processes start with an empty mask (std resets it).
#[cfg(unix)]
fn block_exit_signals() -> libc::sigset_t {
    let signals = [
        libc::SIGTERM,
        libc::SIGINT,
        libc::SIGHUP,
        #[cfg(feature = "test-hooks")]
        libc::SIGUSR1,
    ];
    // SAFETY: plain sigset construction, pthread_sigmask on the current thread, and the
    // default disposition for signals now blocked.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in signals {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        for s in signals {
            libc::signal(s, libc::SIG_DFL);
        }
        set
    }
}

/// Save the counters to `<dir>/stats.json` (written aside, renamed into place) if they are not
/// what it holds. Best effort.
pub fn persist_stats(state: &State) {
    // The periodic writer and the exit paths share the temp name: one write at a time.
    static WRITING: Mutex<()> = Mutex::new(());
    let _one = WRITING.lock().unwrap_or_else(|p| p.into_inner());
    // Handed over: the successor writes these files; `saved.json` is merged by both.
    if state.handoff.handing() {
        state.saved.save();
        return;
    }
    let path = state.paths.dir.join("stats.json");
    let tmp = state
        .paths
        .dir
        .join(format!(".stats.json.{}", std::process::id()));
    state.rss.save();
    state.compile_times.save();
    state.class_notes.save();
    let snap = state.stats_snapshot();
    state.sample_daily(&snap);
    state.daily.save();
    state.saved.save();
    state.farm.progress.save();
    state
        .cold
        .save(&state.paths.dir.join(crate::daemon::cold::SEEN_FILE));
    state
        .tuning
        .save(&state.paths.dir.join(crate::daemon::tune::FILE));
    state.peers.save_ready();
    let dir = &state.paths.dir;
    use crate::daemon::handle::{SCRIPT_RUNS_FILE, TARGET_USERS_FILE};
    state.script_runs.save(&dir.join(SCRIPT_RUNS_FILE));
    state.levels.save();
    state.target_users.save(&dir.join(TARGET_USERS_FILE));
    let Ok(mut body) = serde_json::to_vec_pretty(&snap) else {
        return;
    };
    body.push(b'\n');
    // Nothing changed since the last save (an idle machine): nothing to write.
    if std::fs::read(&path).is_ok_and(|b| b == body) {
        return;
    }
    if std::fs::write(&tmp, &body)
        .and_then(|()| std::fs::rename(&tmp, &path))
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The start-time files of a state dir a daemon could not write (a full disk):
/// the fallback cap (`fallback/cap`, which wrappers
/// without a daemon cap at) and `daemon.pid` (which `mmrc stop` sends SIGTERM to once the
/// protocol differs). Written again, as at the start, until they are ([`StartFiles::retry`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct StartFiles {
    cap: bool,
    pid: bool,
}

impl StartFiles {
    /// Write what is still pending in `dir`: the cap of `cores`, then `pid` (the order of the
    /// start: whoever sees our pid sees the cap too). True once nothing is pending.
    fn retry(&mut self, dir: &Path, cores: usize, pid: u32) -> bool {
        if self.cap && crate::wrapper::fallback::write_cap(dir, cores).is_ok() {
            self.cap = false;
            tracing::info!("the fallback cap is written after all");
        }
        if self.pid && std::fs::write(dir.join(PID_FILE), format!("{pid}\n")).is_ok() {
            self.pid = false;
            tracing::info!("{PID_FILE} is written after all");
        }
        !self.cap && !self.pid
    }
}

/// Install the missing tools that need nobody, on a thread of its own; `again`: those too whose
/// last install failed.
pub fn install_extras(state: &State, again: bool) {
    let extras = state.extras.clone();
    let skip = state.cfg().skip_tools.clone();
    let run = move || extras.install(&skip, again);
    if let Err(e) = (std::thread::Builder::new().name("mmrc-extras".into())).spawn(run) {
        tracing::warn!("installing missing tools: {e}");
    }
}

/// How often the compiles queued here that a peer could take look again at whether to go
/// there (besides each `Load` showing room and each toolchain answer).
const RECHECK_EVERY: Duration = Duration::from_secs(2);

/// How often the cargo jobs file is brought up to date: peers coming and going show in it
/// within this.
const CARGO_JOBS_EVERY: Duration = Duration::from_secs(1);

/// Cargo's `jobs` for this farm now: the slots this machine's compiles may use here (all, or
/// at most the config's `local_compiles`), and while it sends work to peers, the serve slots
/// each connected peer the config's `send_to` chooses (every one by default) offers in its
/// latest `Load` ([`crate::remote::peers::PeerHandle::live_slots`]: none from a peer whose
/// `Load`s stopped or that takes no work) with the units that wait for the next of them
/// ([`crate::remote::peers::buffer`]). Cargo reads it at each build's start, so a build
/// gets enough compiles at once to keep every machine there is then full; the daemon admits
/// them by slot and sends the overflow to peers.
pub fn farm_jobs(state: &State) -> u32 {
    let (rules, _) = state.placement.rules_for(state, &[], &[]);
    let (total, _) = state.slots_summary();
    let local = rules.local.cap().map_or(total, |cap| cap.min(total));
    let peers: u32 = if state.peers.sending() {
        state
            .peers
            .connected()
            .iter()
            .filter(|h| {
                rules.picks(&h.member(), &|| {
                    let mut names = vec![h.host().to_string()];
                    names.extend(state.farm.peer_names(h.host()));
                    names
                })
            })
            .map(|h| h.live_slots())
            // The fewest: the measured share moves, and this number should not.
            .map(|slots| slots + crate::remote::peers::buffer(slots, 1.0))
            .sum()
    } else {
        0
    };
    local.saturating_add(peers).max(1)
}

/// Cargo's `jobs` for a build that starts now: [`farm_jobs`] for it alone, and less the more
/// builds have compiles here ([`shared_jobs`]).
pub fn cargo_jobs(state: &State) -> u32 {
    let s = state.admission.summary();
    shared_jobs(farm_jobs(state), s.cores, s.builds)
}

/// The `jobs` of one more build beside `builds`, of `all` a build alone gets on a machine with
/// `slots` slots. Every compile cargo starts is a process that waits here for its turn, and fifty
/// builds of a farm's jobs each are thousands of them: together they get twice what the machines
/// can run, so none runs dry while another finishes. A build keeps the number it started with, so
/// it is never left with less than half this machine.
fn shared_jobs(all: u32, slots: u32, builds: u32) -> u32 {
    let fair = all.saturating_mul(2).div_ceil(builds.saturating_add(1));
    fair.max((slots / 2).max(4)).min(all)
}

/// Keep `<state dir>/`[`crate::cargo_config::JOBS_FILE`] at [`cargo_jobs`], which the cargo
/// config setup writes includes: checked every [`CARGO_JOBS_EVERY`] and rewritten when it
/// differs (the number changed, or the file is gone). A failed write is logged once per text.
fn keep_cargo_jobs(state: &State) {
    let file = state.paths.dir.join(crate::cargo_config::JOBS_FILE);
    let mut warned: Option<String> = None;
    loop {
        let text = crate::cargo_config::jobs_text(cargo_jobs(state));
        if !state.handoff.handing()
            && std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str())
        {
            match crate::daemon::ingest::write_atomic(&file, text.as_bytes(), 0o644) {
                Ok(()) => warned = None,
                Err(e) if warned.as_deref() != Some(text.as_str()) => {
                    tracing::warn!("writing {}: {e}", file.display());
                    warned = Some(text);
                }
                Err(_) => {}
            }
        }
        std::thread::sleep(CARGO_JOBS_EVERY);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_util::state_paths as paths;

    const SIGNAL_CHILD: &str = "MMRC_SERVER_SIGNAL_TEST_DIR";

    /// A build alone gets the farm's jobs, many at once share twice as many, none less than half
    /// this machine, nor more than there are.
    #[test]
    fn builds_at_once_share_the_jobs() {
        let of = |builds| shared_jobs(65, 18, builds);
        assert_eq!([0, 1, 2, 5, 13, 58].map(of), [65, 65, 44, 22, 10, 9]);
        assert_eq!(shared_jobs(2, 2, 20), 2);
        assert_eq!(shared_jobs(8, 8, 20), 4);
    }

    /// Compiles outside mmrc are looked for at every tick while something builds here and a
    /// while after, seldom otherwise, and at once when a request comes.
    #[test]
    fn an_idle_machine_seldom_scans_its_processes() {
        let mut p = ScanPace::default();
        let t0 = std::time::Instant::now();
        let tick = crate::daemon::unmanaged::EVERY;
        let mut at = t0;
        let mut looks = |p: &mut ScanPace, for_: Duration, what: (u64, bool)| {
            let until = at + for_;
            let mut n = 0;
            while at < until {
                n += u32::from(p.due(at, what));
                at += tick;
            }
            n
        };
        let minute = Duration::from_secs(60);
        assert_eq!(looks(&mut p, minute, (0, false)), 6);
        assert_eq!(looks(&mut p, minute, (0, true)), 30, "a build runs");
        // The minute counts from the build's last tick.
        assert_eq!(looks(&mut p, minute, (0, false)), 29);
        assert_eq!(looks(&mut p, minute, (0, false)), 6);
        assert_eq!(looks(&mut p, tick, (1, false)), 1, "a request came");
        assert_eq!(looks(&mut p, minute / 2, (1, false)), 15);
    }

    /// A daemon started on a full disk writes neither the fallback cap
    /// nor `daemon.pid` at first. Both are written once the dir takes them; only what
    /// failed is written again.
    #[test]
    fn start_files_written_once_the_dir_takes_them() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let dir = td.path();
        let mode = |m| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o555);
        let mut pending = StartFiles {
            cap: true,
            pid: true,
        };
        assert!(!pending.retry(dir, 6, 4242), "still cannot");
        assert_eq!(
            pending,
            StartFiles {
                cap: true,
                pid: true
            }
        );
        mode(0o755);
        assert!(pending.retry(dir, 6, 4242));
        assert_eq!(pending, StartFiles::default());
        assert_eq!(crate::wrapper::fallback::cap(dir), 6);
        assert_eq!(
            std::fs::read_to_string(dir.join(PID_FILE)).unwrap(),
            "4242\n"
        );
        // Only the pid pending: the cap is left as it is.
        std::fs::write(dir.join(PID_FILE), "1\n").unwrap();
        let mut pid_only = StartFiles {
            cap: false,
            pid: true,
        };
        assert!(pid_only.retry(dir, 9, 77));
        assert_eq!(crate::wrapper::fallback::cap(dir), 6);
        assert_eq!(std::fs::read_to_string(dir.join(PID_FILE)).unwrap(), "77\n");
        assert!(StartFiles::default().retry(dir, 1, 1), "nothing pending");
    }

    /// A daemon that handed over ends what it runs for other machines, unless the new daemon has
    /// ended (`mmrc stop`): then it leaves too, and with it the lock the next daemon needs.
    #[test]
    #[cfg(unix)]
    fn a_stop_ends_the_wait_for_other_machines_jobs() {
        let td = tempfile::tempdir().unwrap();
        let p = crate::test_util::state_paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        let _job = st.conns.hold_for_peer();
        let every = Duration::from_millis(20);
        let waits = |limit| {
            let t = Instant::now();
            stay(&st, "jobs", limit, || st.conns.wait_peers(every));
            t.elapsed()
        };
        let mut new = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        std::fs::write(p.dir.join(PID_FILE), format!("{}\n", new.id())).unwrap();
        let limit = Duration::from_millis(300);
        assert!(waits(limit) >= limit, "the new daemon serves");
        new.kill().unwrap();
        new.wait().unwrap();
        assert!(waits(Duration::from_secs(600)) < Duration::from_secs(300));
    }

    /// A daemon started with SIGHUP, SIGTERM and SIGINT ignored (`nohup cargo
    /// build`, a background job; posix_spawn keeps an ignored disposition) still receives them
    /// through `sigwait`: an ignored signal would be discarded when sent, and SIGHUP's reload
    /// would do nothing. Run in a child process, whose dispositions it changes.
    #[test]
    fn exit_signals_reach_sigwait_even_if_ignored_at_start() {
        let td = tempfile::tempdir().unwrap();
        let st = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "daemon::server::tests::exit_signals_child",
                "--ignored",
                "--test-threads=1",
            ])
            .env(SIGNAL_CHILD, td.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "{st:?}");
        assert!(td.path().join("ok").exists(), "the child did not run");
    }

    /// Not a test: run by [`exit_signals_reach_sigwait_even_if_ignored_at_start`] as a child
    /// process.
    #[test]
    #[ignore = "run by exit_signals_reach_sigwait_even_if_ignored_at_start"]
    fn exit_signals_child() {
        let Some(dir) = std::env::var_os(SIGNAL_CHILD).map(PathBuf::from) else {
            return;
        };
        let signals = [libc::SIGHUP, libc::SIGTERM, libc::SIGINT];
        for s in signals {
            // SAFETY: this child process's own dispositions; nothing else sends it these.
            unsafe { libc::signal(s, libc::SIG_IGN) };
        }
        let set = block_exit_signals();
        for s in signals {
            // SAFETY: a signal to this thread, which blocks it; sigwait takes it back below.
            unsafe { libc::pthread_kill(libc::pthread_self(), s) };
            // SAFETY: sigpending fills a set we own.
            let pending = unsafe {
                let mut p: libc::sigset_t = std::mem::zeroed();
                libc::sigpending(&mut p);
                libc::sigismember(&p, s) == 1
            };
            assert!(pending, "signal {s} was discarded");
            let mut got = 0;
            // SAFETY: sigwait on a set blocked in this thread; `s` is pending, so it returns.
            assert_eq!(unsafe { libc::sigwait(&set, &mut got) }, 0);
            assert_eq!(got, s);
        }
        std::fs::write(dir.join("ok"), b"").unwrap();
    }

    /// The macOS wake and network watch starts without an entitlement or a prompt (its
    /// frameworks load at run time; the binary links none).
    #[cfg(target_os = "macos")]
    #[test]
    fn wake_watch_starts() {
        wake::watch(Box::new(|| {})).unwrap();
    }

    /// The tunables default to their production timings; a daemon run as a separate process
    /// takes test overrides from doc-hidden environment variables.
    #[test]
    fn remote_options_default_to_spec_timings() {
        let td = tempfile::tempdir().unwrap();
        let o = Options::for_paths(&paths(td.path()));
        assert_eq!(o.remote_silence, Duration::from_secs(30));
        assert_eq!(o.peer_connect, Duration::from_secs(20));
        assert_eq!(o.ssh_connect_timeout, Duration::from_secs(5));
        assert_eq!(o.peer_alive_interval, Duration::from_secs(5));
        assert_eq!(o.peer_alive_count, 3);
        assert_eq!(o.peer_backoff, Duration::from_secs(1));
        assert_eq!(o.peer_backoff_max, Duration::from_secs(300));
        assert_eq!(o.peer_upgrade_every, Duration::from_secs(3600));
        assert_eq!(o.farm_port, None);
        assert_eq!(o.load_every, Duration::from_millis(500));
        assert_eq!(o.peer_heartbeat, Duration::from_secs(2));
        // The floor; each session's effective value adapts to its `Load` jitter.
        assert_eq!(o.peer_stale, Duration::from_secs(10));
        assert_eq!(o.member_grace, Duration::from_secs(30));
        assert_eq!(o.stall, Duration::from_secs(60));
        assert_eq!(o.watchdog, Duration::from_secs(300));
        assert_eq!(o.drain_max, Duration::from_secs(120));
        assert_eq!(o.leader_stall, Duration::from_secs(120));
        assert_eq!(o.liveness_every, Duration::from_secs(5));
        assert_eq!(o.stopped_for, Duration::from_secs(10));
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn test_env_overrides_remote_options() {
        use std::collections::HashMap;
        let td = tempfile::tempdir().unwrap();
        let mut o = Options::for_paths(&paths(td.path()));
        // Nothing set: nothing changes.
        o.apply_test_env(&|_| None);
        assert_eq!(o.remote_silence, Duration::from_secs(30));
        assert_eq!(o.peer_stale, Duration::from_secs(10));
        assert_eq!(o.peer_stale_max, Duration::from_secs(30));

        let env: HashMap<&str, String> = HashMap::from([
            ("MMRC_TEST_REMOTE_SILENCE_MS", "1500".to_string()),
            ("MMRC_TEST_PEER_CONNECT_MS", "400".to_string()),
            ("MMRC_TEST_PEER_BACKOFF_MS", "20".to_string()),
            ("MMRC_TEST_PEER_STALE_MS", "300".to_string()),
            ("MMRC_TEST_PEER_STALE_MAX_MS", "900".to_string()),
            ("MMRC_TEST_STALL_MS", "2000".to_string()),
            ("MMRC_TEST_DRAIN_MAX_MS", "500".to_string()),
            ("MMRC_TEST_LEADER_STALL_MS", "2000".to_string()),
            ("MMRC_TEST_LIVENESS_MS", "200".to_string()),
            ("MMRC_TEST_STOPPED_FOR_MS", "1000".to_string()),
            ("MMRC_TEST_MEMBER_GRACE_MS", "700".to_string()),
            ("MMRC_TEST_HEARTBEAT_MS", "1000".to_string()),
        ]);
        assert_eq!(o.heartbeat, HEARTBEAT);
        o.apply_test_env(&|k| env.get(k).cloned());
        assert_eq!(o.heartbeat, Duration::from_secs(1));
        assert_eq!(o.member_grace, Duration::from_millis(700));
        assert_eq!(o.stall, Duration::from_secs(2));
        assert_eq!(o.watchdog, Duration::from_secs(2));
        assert_eq!(o.drain_max, Duration::from_millis(500));
        assert_eq!(o.leader_stall, Duration::from_secs(2));
        assert_eq!(o.liveness_every, Duration::from_millis(200));
        assert_eq!(o.stopped_for, Duration::from_secs(1));
        assert_eq!(o.remote_silence, Duration::from_millis(1500));
        assert_eq!(o.peer_connect, Duration::from_millis(400));
        assert_eq!(o.peer_backoff, Duration::from_millis(20));
        assert_eq!(o.peer_stale, Duration::from_millis(300));
        assert_eq!(o.peer_stale_max, Duration::from_millis(900));

        // Unparseable values are ignored.
        let mut o = Options::for_paths(&paths(td.path()));
        o.apply_test_env(&|k| (k == "MMRC_TEST_PEER_STALE_MS").then(|| "soon".to_string()));
        assert_eq!(o.peer_stale, PEER_STALE);
    }

    /// The hygiene options' defaults, and their test overrides.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn test_env_overrides_hygiene_options() {
        use std::collections::HashMap;
        let td = tempfile::tempdir().unwrap();
        let mut o = Options::for_paths(&paths(td.path()));
        assert_eq!(o.janitor_free, 20 << 30);
        assert_eq!(o.target_idle, Duration::from_secs(3 * 86_400));
        assert_eq!(o.emergency_free, 2 << 30);
        assert_eq!(o.floor_recheck, Duration::from_secs(10));
        assert_eq!(o.scrub_rate, 50_000_000);
        assert_eq!(o.scrub_period, Duration::from_secs(7 * 86_400));
        let day = Duration::from_secs(86_400);
        assert_eq!(
            (
                o.tidy_every,
                o.gone_idle,
                o.stale_idle,
                o.unit_keep,
                o.toolchain_keep
            ),
            (day, day, 30 * day, day, 30 * day)
        );
        assert_eq!(
            (
                o.storage_budget,
                o.budget_every,
                o.pressure_keep,
                o.budget_idle
            ),
            (None, BUDGET_EVERY, PRESSURE_KEEP, BUDGET_IDLE)
        );
        assert_eq!((o.older_keep, o.unused_keep), (OLDER_KEEP, UNUSED_KEEP));
        o.apply_test_env(&|_| None);
        assert_eq!(o.hooks.free_bytes(td.path()), None);
        let file = td.path().join("free");
        let env: HashMap<&str, String> = HashMap::from([
            ("MMRC_TEST_TARGET_IDLE_MS", "1000".to_string()),
            ("MMRC_TEST_SCRUB_PERIOD_MS", "5".to_string()),
            ("MMRC_TEST_FREE_BYTES", file.to_str().unwrap().to_string()),
            ("MMRC_TEST_FLOOR_RECHECK_MS", "0".to_string()),
            ("MMRC_TEST_TIDY_EVERY_MS", "11".to_string()),
            ("MMRC_TEST_GONE_IDLE_MS", "12".to_string()),
            ("MMRC_TEST_STALE_IDLE_MS", "13".to_string()),
            ("MMRC_TEST_UNIT_KEEP_MS", "14".to_string()),
            ("MMRC_TEST_TOOLCHAIN_KEEP_MS", "15".to_string()),
            ("MMRC_TEST_BUDGET_EVERY_MS", "16".to_string()),
            ("MMRC_TEST_PRESSURE_KEEP_MS", "17".to_string()),
            ("MMRC_TEST_OLDER_KEEP_MS", "23".to_string()),
            ("MMRC_TEST_UNUSED_KEEP_MS", "24".to_string()),
            ("MMRC_TEST_BUDGET_GONE_IDLE_MS", "18".to_string()),
            ("MMRC_TEST_BUDGET_STALE_IDLE_MS", "19".to_string()),
            ("MMRC_TEST_BUDGET_LAST_IDLE_MS", "20".to_string()),
            ("MMRC_TEST_STORAGE_BUDGET_BYTES", "21".to_string()),
            ("MMRC_TEST_CAP_BYTES", "22".to_string()),
        ]);
        o.apply_test_env(&|k| env.get(k).cloned());
        let ms = Duration::from_millis;
        assert_eq!(
            (
                o.tidy_every,
                o.gone_idle,
                o.stale_idle,
                o.unit_keep,
                o.toolchain_keep
            ),
            (ms(11), ms(12), ms(13), ms(14), ms(15))
        );
        assert_eq!(
            (o.budget_every, o.pressure_keep, o.budget_idle),
            (
                ms(16),
                ms(17),
                crate::daemon::budget::Idle {
                    gone: ms(18),
                    stale: ms(19),
                    last: ms(20)
                }
            )
        );
        assert_eq!((o.older_keep, o.unused_keep), (ms(23), ms(24)));
        assert_eq!(o.storage_budget, Some(21));
        assert_eq!(o.hooks.cap_bytes(), Some(22));
        assert_eq!(o.target_idle, Duration::from_secs(1));
        assert_eq!(o.scrub_period, Duration::from_millis(5));
        assert_eq!(o.floor_recheck, Duration::ZERO);
        // A file: read at each look; without a number in it, the real figure. Other writers
        // change that between two reads, so it is compared within a GiB of the reads around it.
        let real = || crate::store::free_bytes(td.path()).unwrap();
        let before = real();
        let Some(Some(seen)) = o.hooks.free_bytes(td.path()) else {
            panic!("no real figure without a number in the file");
        };
        let after = real();
        let slack = 1 << 30;
        assert!(
            (before.min(after).saturating_sub(slack)..=before.max(after) + slack).contains(&seen),
            "{seen} is not near the real {before}..{after}"
        );
        std::fs::write(&file, "12345\n").unwrap();
        assert_eq!(o.hooks.free_bytes(td.path()), Some(Some(12345)));
        std::fs::write(&file, "99").unwrap();
        assert_eq!(o.hooks.free_bytes(td.path()), Some(Some(99)));
        // A number: fixed.
        let mut o = Options::for_paths(&paths(td.path()));
        o.apply_test_env(&|k| (k == "MMRC_TEST_FREE_BYTES").then(|| "7".to_string()));
        assert_eq!(o.hooks.free_bytes(td.path()), Some(Some(7)));
    }

    #[test]
    fn socket_and_new_state_dir_are_private() {
        use crate::sys::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        assert!(!p.dir.exists());
        let (_lock, _l) = bind_single(&p, false).unwrap().unwrap();
        assert_eq!(mode(&p.dir), 0o700, "new state dir");
        assert_eq!(mode(&p.socket), 0o600, "socket");

        // An existing dir keeps its mode; the socket is still private.
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        std::fs::set_permissions(&p.dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_lock, _l) = bind_single(&p, false).unwrap().unwrap();
        assert_eq!(mode(&p.dir), 0o755, "existing state dir");
        assert_eq!(mode(&p.socket), 0o600, "socket");
    }

    #[test]
    fn single_instance_via_lock() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let first = bind_single(&p, false).unwrap();
        assert!(first.is_some());
        // flock is per open file description: a second open in this process conflicts.
        assert!(bind_single(&p, false).unwrap().is_none());
        drop(first);
        assert!(bind_eventually(&p).is_some());
    }

    /// On macOS a socket's CLOEXEC is set after socket(2), and a lock file is open in a forked
    /// child until it execs: a child spawned meanwhile by a concurrent test can briefly keep a
    /// released socket or lock alive. Retry until it is gone.
    fn bind_eventually(p: &Paths) -> Option<(File, UnixListener)> {
        for _ in 0..100 {
            if let Some(b) = bind_single(p, false).unwrap() {
                return Some(b);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    /// A daemon in the foreground exits at once (no retry: wrappers no longer probe the lock)
    /// while another holds `daemon.lock`.
    #[test]
    fn foreground_gives_way_to_a_held_lock() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let held = File::create(p.dir.join("daemon.lock")).unwrap();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(
            crate::sys::flock_rc(&held, crate::sys::LOCK_EX | crate::sys::LOCK_NB),
            0
        );
        assert!(take_listener(&p).unwrap().is_none());
        assert!(!p.socket.exists(), "bound a socket while the lock was held");
        drop(held);
        // See `bind_eventually`: a concurrent test's child may hold the released lock briefly.
        let (by, lock, _l) = (0..100)
            .find_map(|_| {
                let got = take_listener(&p).unwrap();
                if got.is_none() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                got
            })
            .expect("took the released lock");
        assert_eq!(by, StartedBy::Foreground);
        assert!(lock.is_some());
    }

    #[test]
    fn systemd_fds_only_for_own_pid() {
        let env = |pid: &'static str, n: &'static str| {
            move |k: &str| match k {
                "LISTEN_PID" => Some(pid.to_string()),
                "LISTEN_FDS" => Some(n.to_string()),
                _ => None,
            }
        };
        assert_eq!(listener_from_systemd(&env("4242", "1"), 4243), None);
        assert_eq!(listener_from_systemd(&env("4242", "1"), 4242), Some(3));
        assert_eq!(listener_from_systemd(&env("4242", "0"), 4242), None);
        assert_eq!(listener_from_systemd(&|_| None, 4242), None);
    }

    /// An autostarted daemon takes the listener and lock its starter names, only when both
    /// are open descriptors.
    #[test]
    fn starter_fds_must_be_open() {
        let td = tempfile::tempdir().unwrap();
        let l = UnixListener::bind(td.path().join("s")).unwrap();
        let f = File::create(td.path().join("lock")).unwrap();
        let (lfd, kfd) = (l.as_raw_fd().to_string(), f.as_raw_fd().to_string());
        let env = |listen: String, lock: String| {
            move |k: &str| match k {
                LISTEN_FD_ENV => Some(listen.clone()),
                LOCK_FD_ENV => Some(lock.clone()),
                _ => None,
            }
        };
        assert_eq!(
            fds_from_starter(&env(lfd.clone(), kfd.clone())),
            Some((l.as_raw_fd(), f.as_raw_fd()))
        );
        assert_eq!(fds_from_starter(&env(lfd.clone(), "x".into())), None);
        // Closed, or stdio: not ours.
        assert_eq!(fds_from_starter(&env(lfd, "987654".into())), None);
        assert_eq!(fds_from_starter(&env("1".into(), kfd)), None);
    }

    /// Renaming a fresh copy over the binary is a replacement; the same file, or no
    /// file at all, is not.
    #[test]
    fn exe_watch_sees_a_replaced_binary() {
        let td = tempfile::tempdir().unwrap();
        let exe = td.path().join("mmrc");
        std::fs::write(&exe, b"v1").unwrap();
        let w = ExeWatch::at(exe.clone()).unwrap();
        assert!(!w.replaced());
        let fresh = td.path().join("mmrc.new");
        std::fs::write(&fresh, b"v2").unwrap();
        std::fs::rename(&fresh, &exe).unwrap();
        assert!(w.replaced());
        let w = ExeWatch::at(exe.clone()).unwrap();
        std::fs::remove_file(&exe).unwrap();
        assert!(!w.replaced());
    }

    /// A binary still being copied into place is waited for; one written long ago is not, nor
    /// one that never settles for longer than the limit.
    #[test]
    fn a_binary_being_copied_is_waited_for() {
        let td = tempfile::tempdir().unwrap();
        let exe = td.path().join("mmrc");
        std::fs::write(&exe, b"start").unwrap();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let copying = {
            let (exe, done) = (exe.clone(), done.clone());
            std::thread::spawn(move || {
                let mut f = std::fs::File::options().append(true).open(&exe).unwrap();
                let until = std::time::Instant::now() + Duration::from_secs(1);
                while std::time::Instant::now() < until {
                    io::Write::write_all(&mut f, b"more").unwrap();
                    std::thread::sleep(Duration::from_millis(2));
                }
                done.store(true, Ordering::SeqCst);
            })
        };
        settled(&exe, Duration::from_secs(60));
        assert!(
            done.load(Ordering::SeqCst),
            "taken while it was being copied"
        );
        copying.join().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&exe)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let began = std::time::Instant::now();
        settled(&exe, Duration::from_secs(60));
        assert!(began.elapsed() < SETTLE, "{:?}", began.elapsed());
        std::fs::remove_file(&exe).unwrap();
        settled(&exe, Duration::from_millis(300));
    }

    /// A binary installed behind a symlink (`<prefix>/bin/mmrc` ->
    /// `../Cellar/mmrc/<version>/bin/mmrc`, a Nix profile) is watched by the link the
    /// daemon was started by, so an upgrade that moves the link (and removes the old version)
    /// is noticed. A path that is not a link to this binary, or another tool's link, is not
    /// watched.
    #[test]
    fn exe_watch_follows_a_symlinked_install() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path().canonicalize().unwrap();
        let version = |v: &str| {
            let real = root.join(format!("Cellar/mmrc/{v}/bin/mmrc"));
            std::fs::create_dir_all(real.parent().unwrap()).unwrap();
            std::fs::write(&real, v).unwrap();
            real
        };
        let v1 = version("1.0");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let link = root.join("bin/mmrc");
        crate::sys::fs::symlink("../Cellar/mmrc/1.0/bin/mmrc", &link).unwrap();
        // macOS reports the path exec'd (the link); Linux the resolved one, the link in argv[0].
        assert_eq!(watched_path(link.clone(), None), link);
        assert_eq!(watched_path(v1.clone(), Some(link.clone())), link);
        assert_eq!(watched_path(v1.clone(), Some("mmrc".into())), v1);
        let rustdoc = root.join("bin/mmrc-rustdoc");
        crate::sys::fs::symlink(&v1, &rustdoc).unwrap();
        assert_eq!(watched_path(v1.clone(), Some(rustdoc)), v1);
        let w = ExeWatch::at(watched_path(v1.clone(), Some(link.clone()))).unwrap();
        assert!(!w.replaced());
        // The upgrade: a new version, the link moved over (renamed into place), the old removed.
        version("2.0");
        let tmp = root.join("bin/.mmrc.new");
        crate::sys::fs::symlink("../Cellar/mmrc/2.0/bin/mmrc", &tmp).unwrap();
        std::fs::rename(&tmp, &link).unwrap();
        std::fs::remove_dir_all(root.join("Cellar/mmrc/1.0")).unwrap();
        assert!(w.replaced(), "the upgrade was not noticed");
    }

    /// A replaced daemon answers the connection that showed it, then drains: it stops
    /// accepting and waits for its in-flight connections before `serve` returns.
    #[test]
    fn replaced_exe_ends_serve_after_in_flight_connections() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let exe = td.path().join("mmrc");
        std::fs::write(&exe, b"v1").unwrap();
        let w = ExeWatch::at(exe.clone()).unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let serving = {
            let d = d.clone();
            std::thread::spawn(move || d.serve_watching(listener, Some(w)))
        };
        // In flight before the replacement: still served after it.
        let mut held = UnixStream::connect(&p.socket).unwrap();
        crate::protocol::client_hello(&mut held, crate::protocol::Channel::Local).unwrap();
        std::fs::write(td.path().join("new"), b"v2").unwrap();
        std::fs::rename(td.path().join("new"), &exe).unwrap();
        let v = crate::cli::control(&p.socket, crate::protocol::Control::Stats).unwrap();
        assert!(
            matches!(v, crate::protocol::ControlReply::Stats(_)),
            "{v:?}"
        );
        assert!(
            !serving.is_finished(),
            "returned with a connection in flight"
        );
        crate::protocol::write_frame(
            &mut held,
            &crate::protocol::ClientMsg::Control(crate::protocol::Control::Stats),
        )
        .unwrap();
        let _: crate::protocol::ServerMsg = crate::protocol::read_frame(&mut held).unwrap();
        drop(held);
        assert_eq!(
            serving.join().unwrap().unwrap(),
            End::Drain,
            "ended for the replacement"
        );
        assert!(p.dir.join(DRAIN_UNTIL_FILE).exists());
        // (A concurrent test's child may hold the dropped listener until it execs.)
        assert!(crate::cli::wait_until_gone(&p.socket), "still accepting");
    }

    /// What the farm changed while a new daemon started that never came up is this one's to keep:
    /// it is in the farm's files for the next.
    #[cfg(unix)]
    #[test]
    fn the_farm_is_saved_again_when_no_new_daemon_comes_up() {
        use crate::farm::members::{Body, How, Role};
        use std::os::unix::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let exe = td.path().join("mmrc");
        std::fs::write(&exe, b"v1").unwrap();
        let w = ExeWatch::at(exe.clone()).unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let serving = {
            let d = d.clone();
            std::thread::spawn(move || d.serve_watching(listener, Some(w)))
        };
        // A new binary that starts, waits to be let go and fails.
        let (started, go) = (td.path().join("started"), td.path().join("go"));
        let new = td.path().join("new");
        let script = format!(
            "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexit 1\n",
            started.display(),
            go.display()
        );
        std::fs::write(&new, script).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&new, &exe).unwrap();
        crate::cli::control(&p.socket, crate::protocol::Control::Stats).unwrap();
        let t = std::time::Instant::now();
        while !started.exists() {
            assert!(t.elapsed() < Duration::from_secs(60), "never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let farm = &d.state().membership;
        let key = crate::net::identity::Identity::generate().public();
        let (role, how) = (Role::Worker, How::Code);
        farm.add(Body::Member { key, role, how }).unwrap();
        std::fs::write(&go, "").unwrap();
        assert_eq!(serving.join().unwrap().unwrap(), End::Drain);
        let next = crate::farm::membership::Membership::open(&p.dir, None).unwrap();
        assert!(next.is_member(&key), "lost with this daemon");
    }

    /// A socket path that is gone ends the daemon while it serves, not once it has begun to
    /// end: then it removed the path itself.
    #[test]
    fn a_socket_gone_as_the_drain_begins_is_no_reason_to_exit() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let (_lock, _listener) = bind_single(&p, false).unwrap().unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let (tx, _rx) = std::sync::mpsc::channel();
        *lock(&d.state().ends) = Some(tx);
        let watched = Watched::start(d.state(), true);
        assert!(watched.unwanted(d.state()).is_none());
        std::fs::remove_file(&p.socket).unwrap();
        assert!(matches!(watched.unwanted(d.state()), Some(Gone::Socket(_))));
        *lock(&d.state().ends) = None;
        assert!(!d.state().conns.draining());
        assert!(watched.unwanted(d.state()).is_none());
    }

    /// The drain is bounded: a connection that outlives `drain_max` does not
    /// keep `serve` from returning.
    #[test]
    fn drain_ends_after_drain_max_with_a_connection_open() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let mut opts = Options::for_paths(&p);
        opts.drain_max = Duration::from_millis(200);
        let d = Daemon::new(&p, Config::default(), opts);
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let d = d.clone();
            std::thread::spawn(move || tx.send(d.serve_watching(listener, None).unwrap()));
        }
        // A connection the drain waits for (a hello, its first frame not sent yet: counted
        // from before the hello is answered), which stays open throughout.
        let mut held = UnixStream::connect(&p.socket).unwrap();
        crate::protocol::client_hello(&mut held, crate::protocol::Channel::Local).unwrap();
        let draining = std::time::Instant::now();
        assert!(d.state().end(End::Drain));
        let why = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("serve still draining long after drain_max");
        assert_eq!(why, End::Drain);
        assert!(
            draining.elapsed() >= Duration::from_millis(200),
            "did not wait"
        );
        assert!(
            d.state().conns.len() > 0,
            "the connection was closed, not outlived"
        );
        drop(held);
    }

    /// A daemon that drains because its handoff failed leaves the socket path alone once
    /// another daemon has it, and removes it otherwise.
    #[test]
    fn a_drain_leaves_another_daemons_socket() {
        for superseded in [false, true] {
            let td = tempfile::tempdir().unwrap();
            let p = paths(td.path());
            let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
            let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
            if superseded {
                d.state().handoff.set_superseded();
            }
            std::fs::remove_file(&p.socket).unwrap();
            let _other = UnixListener::bind(&p.socket).unwrap();
            d.drain(listener);
            assert_eq!(UnixStream::connect(&p.socket).is_ok(), superseded);
        }
    }

    /// A connection no thread can serve reads as our hello's acceptance and then
    /// `GiveUp(Overloaded)`, never as a dropped connection.
    #[test]
    fn overloaded_connection_told_to_give_up() {
        use crate::protocol::{HelloReply, read_frame, read_hello_reply};
        // The wrapper's hello may go out after the close (its write fails): the reply is
        // read all the same.
        let (mut c, d) = UnixStream::pair().unwrap();
        overloaded(&d);
        drop(d);
        assert_eq!(
            read_hello_reply(&mut c, Channel::Local).unwrap(),
            HelloReply::Accept
        );
        let m: ServerMsg = read_frame(&mut c).unwrap();
        assert!(
            matches!(m, ServerMsg::GiveUp(GiveUpReason::Overloaded)),
            "{m:?}"
        );
    }

    /// A daemon removes `start.attempt` (a wrapper's on-demand request) only
    /// once it accepts: one that dies earlier in its start, while launchd relaunches it, leaves
    /// the attempt to fail, so compiles cap at once instead of each waiting out a window.
    #[test]
    fn start_attempt_removed_once_accepting() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let attempt = p.dir.join(START_ATTEMPT_FILE);
        std::fs::write(&attempt, "asked 1\n").unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        assert!(attempt.exists(), "removed before accepting");
        let serving = {
            let d = d.clone();
            std::thread::spawn(move || d.serve_watching(listener, None))
        };
        let v = crate::cli::control(&p.socket, crate::protocol::Control::Ping).unwrap();
        assert!(matches!(v, crate::protocol::ControlReply::Pong), "{v:?}");
        assert!(!attempt.exists(), "kept after accepting");
        crate::cli::control(&p.socket, crate::protocol::Control::Shutdown).unwrap();
        serving.join().unwrap().unwrap();
    }

    /// `Control::Shutdown` ends `serve` at once, without a drain; the accept thread lets go of
    /// the listener.
    #[test]
    fn shutdown_ends_serve_without_drain() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let serving = {
            let d = d.clone();
            std::thread::spawn(move || d.serve_watching(listener, None))
        };
        let v = crate::cli::control(&p.socket, crate::protocol::Control::Shutdown).unwrap();
        assert!(matches!(v, crate::protocol::ControlReply::Done), "{v:?}");
        assert_eq!(serving.join().unwrap().unwrap(), End::Shutdown);
        assert!(!p.dir.join(DRAIN_UNTIL_FILE).exists());
        // Nothing to end any more.
        assert!(!d.state().end(End::Drain));
    }

    /// `daemon_lock_free` asks whether a daemon (an exclusive holder) has
    /// `daemon.lock`, by taking it shared for an instant: a probe a starting daemon waits out
    /// ([`lock_exclusive`]), where an exclusive probe made it exit as "already running". A
    /// shared holder (a wrapper clearing a stale socket, another probe) is no daemon.
    #[test]
    fn lock_probe_is_shared() {
        let td = tempfile::tempdir().unwrap();
        assert!(daemon_lock_free(td.path()), "no lock file");
        let held = File::create(td.path().join(DAEMON_LOCK)).unwrap();
        assert!(daemon_lock_free(td.path()));
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(crate::sys::flock_rc(&held, crate::sys::LOCK_SH), 0);
        assert!(
            daemon_lock_free(td.path()),
            "a shared holder read as a daemon"
        );
        // SAFETY: as above.
        assert_eq!(crate::sys::flock_rc(&held, crate::sys::LOCK_EX), 0);
        assert!(!daemon_lock_free(td.path()));
    }

    /// Waiting for a daemon to let go of `daemon.lock` ends when it does, and
    /// after `within` while it holds on.
    #[test]
    fn lock_wait_ends_when_the_daemon_lets_go() {
        let td = tempfile::tempdir().unwrap();
        assert!(
            wait_daemon_lock_free(td.path(), Duration::ZERO),
            "no lock file"
        );
        let held = File::create(td.path().join(DAEMON_LOCK)).unwrap();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(crate::sys::flock_rc(&held, crate::sys::LOCK_EX), 0);
        assert!(!wait_daemon_lock_free(td.path(), Duration::from_millis(50)));
        let dir = td.path().to_path_buf();
        let waiting = std::thread::spawn(move || {
            let t = std::time::Instant::now();
            (
                wait_daemon_lock_free(&dir, Duration::from_secs(60)),
                t.elapsed(),
            )
        });
        drop(held);
        let (free, took) = waiting.join().unwrap();
        assert!(free);
        assert!(took < Duration::from_secs(30), "{took:?}");
    }

    /// Wrappers' probes take `daemon.lock` shared for an instant: a starting daemon's exclusive
    /// lock waits them out, but never takes a lock another daemon holds.
    #[test]
    fn exclusive_lock_tolerates_probes_only() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("daemon.lock");
        let open = || {
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let probe = open();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(
            crate::sys::flock_rc(&probe, crate::sys::LOCK_SH | crate::sys::LOCK_NB),
            0
        );
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(probe);
        });
        let ours = open();
        assert!(lock_exclusive(&ours).unwrap(), "waited out the probe");
        release.join().unwrap();
        let other = open();
        // An error, were it to wait.
        assert!(!lock_exclusive(&other).unwrap(), "another daemon holds it");
    }

    /// A lock still held only shared after the patience is no other daemon: an
    /// error (the daemon exits non-zero), never "another daemon runs".
    #[test]
    fn exclusive_lock_times_out_as_error() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join("daemon.lock");
        let open = || {
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let shared = open();
        // SAFETY: flock on a descriptor this test owns.
        assert_eq!(
            crate::sys::flock_rc(&shared, crate::sys::LOCK_SH | crate::sys::LOCK_NB),
            0
        );
        let ours = open();
        let start = std::time::Instant::now();
        let e = lock_exclusive(&ours).expect_err("timed out");
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert!(start.elapsed() >= Duration::from_secs(2));
        drop(shared);
    }

    #[test]
    fn stale_socket_is_replaced() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        drop(UnixListener::bind(&p.socket).unwrap()); // leaves the socket file, nobody listening
        assert!(p.socket.exists());
        let (_lock, listener) = bind_eventually(&p).expect("took over the stale socket");
        let _c = UnixStream::connect(&p.socket).unwrap();
        listener.accept().unwrap();
    }

    /// A connection from another user is refused; this user's and root's are
    /// served.
    #[test]
    fn foreign_uid_refused() {
        let (a, _b) = UnixStream::pair().unwrap();
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        assert_eq!(peer_uid(&a), Some(me));
        assert_eq!(foreign_peer(&a, me), None);
        if me != 0 {
            // As a daemon run by another user sees this connection.
            assert_eq!(foreign_peer(&a, me + 1), Some(me));
        }
    }

    /// The accept thread closes a foreign connection unanswered, before
    /// anything it sends is read (here: as `overloaded` would have answered it, had no thread
    /// been free).
    #[test]
    fn foreign_connection_closed_unanswered() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let (ours, theirs) = UnixStream::pair().unwrap();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // Without the check, `overloaded` would answer it (no thread for it).
        d.state().opts.fail_spawns.store(1, Ordering::Relaxed);
        // SAFETY: as above.
        serve_one_as(d.state(), ours, unsafe { libc::geteuid() } + 1);
        let mut got = Vec::new();
        io::Read::read_to_end(&mut &theirs, &mut got).unwrap();
        assert!(got.is_empty(), "answered: {got:?}");
    }

    /// A connection whose second handle can't be made (out of descriptors) is told
    /// `GiveUp(Overloaded)`, as one no thread can serve: its wrapper would retry a dropped one.
    #[test]
    fn a_connection_without_a_second_handle_is_told_overloaded() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        d.state().opts.fail_clones.store(1, Ordering::Relaxed);
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        serve_one(d.state(), ours);
        crate::protocol::client_hello(&mut theirs, crate::protocol::Channel::Local).unwrap();
        let m: crate::protocol::ServerMsg = crate::protocol::read_frame(&mut theirs).unwrap();
        assert_eq!(
            m,
            crate::protocol::ServerMsg::GiveUp(crate::protocol::GiveUpReason::Overloaded)
        );
    }

    /// The accept loop leaves the listener non-blocking when it ends: after a handoff the
    /// successor accepts from the same one.
    #[test]
    fn a_listener_stays_nonblocking_for_the_successor() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let (_lock, listener) = bind_single(&p, false).unwrap().unwrap();
        let successors = listener.try_clone().unwrap();
        let d = Daemon::new(&p, Config::default(), Options::for_paths(&p));
        let serving = {
            let d = d.clone();
            std::thread::spawn(move || d.serve(listener))
        };
        crate::cli::control(&p.socket, crate::protocol::Control::Stats).unwrap();
        assert!(d.state().end(End::Shutdown));
        serving.join().unwrap().unwrap();
        // SAFETY: reads the flags of a descriptor we own.
        let flags = unsafe { libc::fcntl(successors.as_raw_fd(), libc::F_GETFL) };
        assert!(flags & libc::O_NONBLOCK != 0, "{flags:#x}");
    }

    /// `stats.json` is written again only when a counter changed.
    #[test]
    fn unchanged_stats_are_not_written_again() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        let file = p.dir.join("stats.json");
        // The log's rate limiter is the process's: a test beside this one may change its counts
        // between two saves, so look for one pair of saves that wrote once.
        let id = || crate::sys::fs::file_id(&file).unwrap();
        persist_stats(&st);
        let kept = (0..20).any(|_| {
            let before = id();
            persist_stats(&st);
            id() == before
        });
        assert!(kept, "written again with nothing changed");
        let before = id();
        st.stats.hits.fetch_add(1, Ordering::Relaxed);
        persist_stats(&st);
        assert_ne!(id(), before);
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(v["hits"], 1);
        // Gone (a purge): written again.
        std::fs::remove_file(&file).unwrap();
        persist_stats(&st);
        assert!(file.exists());
    }

    /// A file at the socket path that is not a socket (`MMRC_SOCKET` set
    /// to the wrong path) is never deleted: binding fails, naming it. (Linux refuses a
    /// connect to a non-socket with ECONNREFUSED, which reads as a stale socket.)
    #[test]
    fn non_socket_at_socket_path_is_left_alone() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        std::fs::write(&p.socket, "notes").unwrap();
        let e = bind_single(&p, false).expect_err("not a socket");
        assert!(
            format!("{e:#}").contains(&p.socket.display().to_string()),
            "{e:#}"
        );
        assert_eq!(std::fs::read_to_string(&p.socket).unwrap(), "notes");
    }

    #[test]
    fn live_socket_is_left_alone() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let live = UnixListener::bind(&p.socket).unwrap();
        assert!(bind_single(&p, false).unwrap().is_none());
        // Still the live daemon's socket.
        let _c = UnixStream::connect(&p.socket).unwrap();
        live.accept().unwrap();
    }

    #[test]
    fn store_override_parsed_and_used() {
        let td = tempfile::tempdir().unwrap();
        let file = td.path().join("c.toml");
        std::fs::write(
            &file,
            "[[store]]\nmount = \"/Volumes/X\"\nroot = \"/Volumes/X/rf\"\n",
        )
        .unwrap();
        let cfg = Config::load(&Paths {
            config_file: file.clone(),
            ..paths(td.path())
        })
        .unwrap();
        let want = vec![(PathBuf::from("/Volumes/X"), PathBuf::from("/Volumes/X/rf"))];
        assert_eq!(cfg.store_overrides(), want);
        let p = paths(td.path());
        let o = Options::from_config(&p, &cfg);
        assert_eq!(o.store_overrides, want);
        // Everything else is `for_paths`.
        assert_eq!(o.store_root, p.dir.join("store"));
        assert_eq!(o.remote_silence, REMOTE_SILENCE);
        assert_eq!(o.hooks.cap_bytes(), None);
        assert!(
            Options::from_config(&p, &Config::default())
                .store_overrides
                .is_empty()
        );
    }

    #[test]
    fn stats_persisted_as_json() {
        let td = tempfile::tempdir().unwrap();
        let p = paths(td.path());
        std::fs::create_dir_all(&p.dir).unwrap();
        let st = State::new(&p, Config::default(), Options::for_paths(&p));
        st.stats.hits.fetch_add(5, Ordering::Relaxed);
        persist_stats(&st);
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(p.dir.join("stats.json")).unwrap()).unwrap();
        assert_eq!(v["hits"], 5);
        // With the wrapper events summed in (every reason, none counted here). Not
        // `log_suppressed`: that is the process's log rate limiter (`crate::log`), which tests
        // running beside this one bump between the two reads. Compare what this daemon owns.
        let mut want = serde_json::to_value(st.stats_snapshot()).unwrap();
        for s in [&mut v, &mut want] {
            let limiter = s.as_object_mut().unwrap().remove("log_suppressed");
            assert!(limiter.is_some_and(|l| l.is_object()), "{s}");
        }
        assert_eq!(v, want);
    }

    #[test]
    fn nofile_limit_raised_within_hard_limit() {
        let get = || {
            let mut l = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit fills the struct we own.
            assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) }, 0);
            l
        };
        let before = get();
        let soft = raise_nofile_limit().unwrap();
        let after = get();
        assert_eq!(after.rlim_cur, soft);
        assert!(soft >= (before.rlim_cur).min(65536));
        assert!(soft <= 65536.max(before.rlim_cur));
        assert_eq!(
            after.rlim_max, before.rlim_max,
            "the hard limit is left alone"
        );
        // Enough is enough: a higher limit stays.
        assert_eq!(raise_nofile_to(soft.min(300)).unwrap(), soft);
        assert_eq!(nofile_soft(), Some(soft));
        assert_eq!(nofile_target(100), 100);
        assert!(nofile_target(u64::MAX) <= 65536);
    }

    #[test]
    fn accept_backoff_grows_resets_and_ignores_fatal_errors() {
        let emfile = io::Error::from_raw_os_error(libc::EMFILE);
        let enfile = io::Error::from_raw_os_error(libc::ENFILE);
        let mut b = AcceptBackoff::default();
        let ms = |d: Option<Duration>| d.map(|d| d.as_millis());
        assert_eq!(ms(b.after_error(&emfile)), Some(10));
        assert_eq!(ms(b.after_error(&enfile)), Some(20));
        assert_eq!(ms(b.after_error(&emfile)), Some(40));
        assert_eq!(ms(b.after_error(&emfile)), Some(50));
        assert_eq!(ms(b.after_error(&emfile)), Some(50));
        b.accepted();
        assert_eq!(ms(b.after_error(&emfile)), Some(10));
        let ebadf = io::Error::from_raw_os_error(libc::EBADF);
        assert_eq!(b.after_error(&ebadf), None);
    }

    #[test]
    fn listen_rejects_overlong_path() {
        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(200)));
        assert!(listen(&long, 8).is_err());
    }

    /// A test daemon uses Bonjour only when its test asks.
    #[test]
    fn bonjour_follows_the_test_opt_in() {
        let asked = |k: &str| (k == "MMRC_TEST_DISCOVERY").then(|| "1".to_string());
        let faked = |k: &str| (k == "MMRC_TEST_BONJOUR").then(|| "/x".to_string());
        let silent = |_: &str| None;
        assert_eq!(bonjour_wanted(&asked), cfg!(feature = "discovery"));
        assert_eq!(bonjour_wanted(&faked), cfg!(feature = "discovery"));
        assert_eq!(
            bonjour_wanted(&silent),
            cfg!(all(feature = "discovery", not(feature = "test-hooks")))
        );
    }
}
