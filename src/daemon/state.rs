//! What every connection handler shares.

use crate::Digest;
use crate::config::{Config, ConfigError, Paths};
use crate::daemon::conn::Registry;
use crate::daemon::flight::{Demotion, Flight, Flights, REELECT_MAX, REELECT_WINDOW};
use crate::daemon::janitor::{Janitor, Targets};
use crate::daemon::jobserver::Jobserver;
use crate::daemon::memory::RssHistory;
use crate::daemon::procwatch::{Liveness, StallCause};
use crate::daemon::server::Options;
use crate::daemon::slots::{Admission, WaitOn};
use crate::daemon::stats::{Stats, StatsSnapshot};
use crate::daemon::stores::Stores;
use crate::daemon::tidy::Units;
use crate::hashcache::HashCache;
use crate::key::LinkMemo;
use crate::protocol::{MaintenanceEvent, QueuedStatus, StartedBy};
use crate::remote::peers::Peers;
use crate::remote::platform::PeerLink;
use crate::remote::proto::NodeId;
use crate::toolchain::ToolchainCache;
use crate::wrapper::events::{Tally, WrapperFallback};
use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::SystemTime;

/// Why `serve` ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// `Control::Shutdown`: stop accepting and return.
    Shutdown,
    /// SIGTERM, SIGINT: drain, then return.
    Drain,
    /// A replaced binary (or a restart asked for): hand over to a successor started from the
    /// binary now installed, then drain; a drain alone if no successor comes up.
    Handoff,
}

/// Everything connection handlers share.
#[derive(Debug)]
pub struct State {
    /// The config in force; read it with [`State::cfg`], replace it with [`State::set_config`].
    pub cfg: RwLock<Arc<Config>>,
    /// Why the config file could not be used, if it could not (the config in force is then the
    /// last good one, or the defaults).
    pub config_error: Mutex<Option<ConfigError>>,
    pub paths: Paths,
    pub opts: Options,
    /// The stores, opened lazily.
    pub stores: Stores,
    pub hc: HashCache,
    pub tcs: ToolchainCache,
    /// One pool of `cores` tokens for every compile: its jobserver's FIFO.
    pub admission: Arc<Admission>,
    pub flights: Flights,
    /// Shared with the stores and the janitor, which count in it too.
    pub stats: Arc<Stats>,
    /// The target dirs this daemon served (`<dir>/targets`), for the janitor.
    pub targets: Arc<Targets>,
    /// The janitor (the stores hand over to it), and the tidy pass's watchdog.
    pub janitor: Arc<Janitor>,
    /// The units requests named (`<dir>/units`), for the tidy pass.
    pub units: Arc<Units>,
    /// This machine's link facts for keys, per request environment.
    pub link: LinkMemo,
    /// Why there is no jobserver ([`State::jobserver`]; status says so).
    pub jobserver_off: Mutex<Option<String>>,
    /// Tells the running `serve` to end (set while one runs).
    pub ends: Mutex<Option<Sender<End>>>,
    /// Every wrapper request connection, for a drain.
    pub(crate) conns: Arc<Registry>,
    /// The wrapper events counted into `stats`: those after the previous daemon's last saved
    /// counters (its `stats.json`), or all kept ones if there is none.
    pub wrapper_tally: Mutex<Tally>,
    /// The peers this daemon knows.
    pub peers: Peers,
    /// The cargo commands of this machine that run on others for want of a slot here.
    pub offloaded: crate::offload::Sent,
    /// The mmrc machines on this machine's networks, and its announcement.
    pub nearby: crate::farm::nearby::Nearby,
    /// This machine on its VPN.
    pub vpn: crate::farm::vpn::Vpn,
    /// How this daemon was started (the `run` sets it; the `status` reports it).
    pub started_by: OnceLock<StartedBy>,
    /// This daemon's node id (from its identity's key).
    pub node: NodeId,
    /// The blobs peers' pull sessions may get.
    pub granted: crate::remote::server::Granted,
    /// The farm listener's port (0: not listening).
    pub farm_port: std::sync::Arc<std::sync::atomic::AtomicU16>,
    /// Why the farm listener could not start.
    pub farm_listen_error: Mutex<Option<String>>,
    /// The direct interfaces' listeners.
    pub direct_listeners: crate::daemon::listen::DirectListeners,
    /// The open join code and the join attempts seen.
    pub joins: crate::farm::join::Joins,
    /// This machine's PIN.
    pub pin: crate::farm::pin::Pin,
    /// This machine's farm: its identity, the members, what it keeps about them.
    pub membership: std::sync::Arc<crate::farm::membership::Membership>,
    /// This daemon instance's mark on its grant ids: from its node id and
    /// start time, so a `MMRC_GRANT` of another daemon or an earlier life never matches.
    pub grant_tag: u32,
    /// What the daemon did on its own lately, oldest first (at most [`MAINTENANCE_KEPT`]):
    /// `status` and `doctor` show them. Record with [`State::maintenance_event`] (the janitor
    /// names reclaimed dirs here).
    pub maintenance: Mutex<VecDeque<MaintenanceEvent>>,
    /// Cargos already told of a standing condition (low disk, wrapper drift), by
    /// (pid, its start time, what): each is told once.
    pub told: Mutex<Told>,
    /// The last rustc flag mmrc did not know (doctor's passthrough hint names it).
    pub last_unknown_flag: Mutex<Option<String>>,
    /// Crates whose outputs held their roots' paths, newest first ([`BOUND_CRATES_KEPT`]).
    pub bound_crates: Mutex<Vec<crate::protocol::BoundCrate>>,
    /// The config file's stamp when it was last read ([`crate::daemon::control::config_stamp`]).
    pub config_read: Mutex<crate::daemon::ingest::FileStamp>,
    /// This machine's developer dir and link identity as a peer
    /// (`platform::current().peer_link_identity(cfg.developer_dir.as_deref())`), computed again
    /// when the config's `developer_dir` or the tools change.
    pub peer_link: PeerLink,
    /// Peak RSS of recent compiles per unit class, for admission's memory gate:
    /// `<dir>/rss-history`, saved with the counters.
    pub rss: Arc<RssHistory>,
    /// Per-day counters (`<dir>/daily.json`): today's and this week's figures.
    pub daily: crate::daemon::daily::Daily,
    /// Compile time saved today and in all (`<dir>/saved.json`).
    pub saved: crate::daemon::saved::Saved,
    /// The farm monitor's book: this machine's summary, what its sessions report, served
    /// jobs, the operator's switches and build progress.
    pub farm: std::sync::Arc<crate::farm::book::Farm>,
    /// The placement rules in force (`mmrc send`), and the units waiting for a machine one
    /// chose.
    pub placement: crate::placement::live::Live,
    /// How workspace crates build here and per directory (`mmrc incremental`).
    pub incremental: crate::choices::Live<crate::incremental::Mode>,
    /// How fast development builds compile here and per directory (`mmrc dev`).
    pub dev: crate::choices::Live<crate::dev::Mode>,
    /// The workspace units seen in the `cache-first` mode ([`crate::daemon::cold`]).
    pub cold: crate::daemon::cold::Seen,
    /// Compiles that run outside mmrc on this machine: their load, problem and rows.
    pub unmanaged: crate::daemon::unmanaged::Unmanaged,
    /// The peer sessions served now, capped per member and in all.
    pub peer_sessions: crate::daemon::sessions::Sessions,
    /// The peers' jobs waiting for a slot here.
    pub peer_waits: crate::daemon::sessions::Waits,
    /// Watches every flight leader's rustc for being stopped, for CPU progress and for its
    /// `Exit` once it exited, and demotes a stalled one; reports go to
    /// [`State::leader_liveness`] once `Daemon::new` wires them. For admission, it also watches
    /// every slot's rustc for being stopped.
    pub liveness: Liveness,
    /// Recent compile times per unit class, for the remote planner.
    pub compile_times: Arc<crate::daemon::lead::CompileTimes>,
    /// Recent build-script run times per package: their loans' ranks (kept across restarts).
    pub script_runs: Arc<crate::daemon::handle::ScriptRuns>,
    /// Which packages fast development builds compile a level up.
    pub levels: Arc<crate::daemon::levels::Levels>,
    /// Who runs the build scripts that have no stored run yet.
    pub script_turns: crate::daemon::scripts::Turns,
    /// Which checkouts built in each target dir lately (kept across restarts).
    pub target_users: crate::daemon::handle::TargetUsers,
    /// The builds running, for each unit's slack.
    pub critical: Arc<crate::daemon::critical::Critical>,
    /// The units waiting here that may go to a peer speculatively.
    pub speculation: crate::daemon::speculate::Speculation,
    /// Placement's estimates against what happened, and their corrections.
    pub tuning: crate::daemon::tune::Tuning,
    /// The peers working in each build, which finished units' outputs go ahead to.
    pub prefetch: crate::daemon::prefetch::Prefetch,
    /// The speculative jobs running here for peers.
    pub spec_runs: crate::remote::job_server::SpecRuns,
    /// Per unit class: the newest manifest, and failures without one.
    pub class_notes: crate::daemon::lead::ClassNotes,
    /// Missing tools installed in the background (`auto_install`).
    pub extras: Arc<crate::extras::Background>,
    /// The tools and libraries builds need: what is here, and what comes.
    pub tools: crate::buildtools::Here,
    /// This daemon's part in a handoff: as the predecessor or the successor.
    pub handoff: crate::daemon::handoff::Handoff,
}

/// Cargos remembered by [`State::first_telling`] before those that exited are forgotten.
const TOLD_PRUNE_AT: usize = 256;

/// The cargos [`State::first_telling`] told, by (pid, its start time, what).
#[derive(Debug, Default)]
pub struct Told {
    set: std::collections::HashSet<(u32, u64, String)>,
    /// Size at which the next insert first forgets cargos that exited.
    prune_at: usize,
}

impl Told {
    /// Remember `key`; true if it is new. Cargos that exited (`alive` false) are forgotten on
    /// an insert once the set has reached [`TOLD_PRUNE_AT`], then only once it has doubled
    /// since: with hundreds of live cargos, a check per request would rescan them
    /// all on every request.
    fn first(&mut self, key: (u32, u64, String), alive: impl Fn(u32, u64) -> bool) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.set.len() >= self.prune_at.max(TOLD_PRUNE_AT) {
            self.set.retain(|(p, s, _)| alive(*p, *s));
            self.prune_at = self.set.len() * 2;
        }
        self.set.insert(key)
    }
}

/// The [`QueuedStatus::state`] of the head of the queue while memory holds it back.
pub(crate) const WAITING_ON_MEMORY: &str = "waiting on memory";

impl State {
    /// The port of the listener of direct interface `name`, if it has one.
    pub fn direct_port(&self, name: &str) -> Option<u16> {
        self.direct_listeners.port(name)
    }

    /// True the first time cargo `cargo_pid` is to be told `what`: standing
    /// conditions are said once per build, not on every compile. False without a cargo.
    pub fn first_telling(&self, cargo_pid: u32, what: &str) -> bool {
        let Ok(pid) = crate::sys::Pid::try_from(cargo_pid) else {
            return false;
        };
        let Some(start) = (pid > 1)
            .then(|| crate::daemon::procwatch::start_time(pid))
            .flatten()
        else {
            return false;
        };
        let alive = |p: u32, s: u64| {
            crate::sys::Pid::try_from(p)
                .ok()
                .and_then(crate::daemon::procwatch::start_time)
                == Some(s)
        };
        self.told
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .first((cargo_pid, start, what.to_string()), alive)
    }

    pub fn new(paths: &Paths, cfg: Config, opts: Options) -> State {
        // One pool: the FIFO holds `cores` tokens and every compile's implicit token is one of
        // them. FIFOs of earlier daemons go once a drain could have ended.
        let grace = if crate::daemon::handoff::predecessor().is_some() {
            crate::daemon::server::HANDED_MAX + crate::daemon::handoff::FIFO_GRACE
        } else {
            opts.drain_max
        };
        use crate::daemon::handoff::starting;
        starting("the jobserver");
        let jobserver = Jobserver::start(&paths.dir, cfg.cores(), cfg.jobserver_epoch(), grace);
        starting("the farm's records");
        let membership = std::sync::Arc::new(crate::farm::membership::Membership::open_or_alone(
            &paths.dir,
            crate::farm::membership::name_of_host(&crate::farm::host_name(&opts.hooks)).as_deref(),
        ));
        let node = membership.node();
        let (jobserver, why) = match jobserver {
            Ok(js) => (Some(js), None),
            Err(why) => (None, Some(why)),
        };
        starting("admission");
        let admission = Admission::new(cores(&cfg), cfg.serve_slots(), jobserver);
        // Admission's view: `None` also when admission could not use it.
        let jobserver_off = match (admission.jobserver(), why) {
            (Some(_), _) => None,
            (None, Some(why)) => Some(why),
            (None, None) => Some("admission has no pump to wait on its FIFO".to_string()),
        };
        let liveness = Liveness::new(opts.liveness_every, opts.stopped_for, opts.leader_stall);
        // A slot whose rustc is stopped stops counting against the pool.
        admission.set_liveness(liveness.handle());
        admission.set_timing(opts.mem_resample, opts.kill_grace);
        admission.set_stuck_after(opts.queue_timeout / 5);
        admission.set_swapout_warn(cfg.swapout_warn());
        admission.set_memory_reserve(cfg.memory_reserve());
        admission.set_codegen_loans(!opts.hooks.shared_codegen());
        // The process watcher starts now, not on the first request: if its thread can't be
        // had, slots end with their wrapper and status says so.
        //
        if opts.fail_procwatch {
            crate::daemon::procwatch::fail_thread_start();
        }
        if !crate::daemon::procwatch::ProcWatch::global().running() {
            tracing::warn!("no process watcher: slots end with their wrapper, not their rustc");
        }
        if let Some(m) = opts.test_mem {
            admission.set_memory(std::sync::Arc::new(move || Ok(m)));
        }
        let hc = HashCache::with_cap(cfg.hash_cache_cap());
        let cfg = Arc::new(cfg);
        let stats = Arc::new(Stats::default());
        starting("the janitor's records");
        let targets = Arc::new(Targets::open(
            &paths.dir.join(crate::daemon::janitor::TARGETS_FILE),
        ));
        let janitor = Arc::new(Janitor::new(
            &paths.dir,
            &opts,
            cfg.janitor(),
            targets.clone(),
            stats.clone(),
        ));
        janitor.set_config(&cfg);
        janitor.start();
        let daily =
            crate::daemon::daily::Daily::open(&paths.dir.join(crate::daemon::daily::DAILY_FILE));
        let saved = crate::daemon::saved::Saved::open(&paths.dir);
        saved.seed(&daily.days(), crate::daemon::daily::local_day_now());
        starting("the stores and what earlier builds told");
        State {
            stores: Stores::new(&opts, cfg.clone())
                .with_sealing(crate::seal::Sealing::from_source(
                    cfg.encrypt_cache(),
                    Box::new(crate::cachekey::KeySource::new(
                        &paths.dir,
                        opts.hooks.clone(),
                    )),
                ))
                .with_janitor(janitor.clone()),
            targets,
            units: janitor.units().clone(),
            janitor,
            admission,
            cfg: {
                opts.metered.set(cfg.metered);
                RwLock::new(cfg)
            },
            config_error: Mutex::new(None),
            paths: paths.clone(),
            hc,
            tcs: ToolchainCache::new(),
            flights: Flights::new(),
            stats,
            link: LinkMemo::new(),
            jobserver_off: Mutex::new(jobserver_off),
            ends: Mutex::new(None),
            conns: Arc::default(),
            wrapper_tally: Mutex::new(Tally::new(
                std::fs::metadata(paths.dir.join("stats.json"))
                    .and_then(|m| m.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH),
            )),
            peers: Peers::default(),
            offloaded: Default::default(),
            nearby: Default::default(),
            vpn: Default::default(),
            maintenance: Mutex::new(VecDeque::new()),
            told: Mutex::default(),
            last_unknown_flag: Mutex::new(None),
            bound_crates: Mutex::new(Vec::new()),
            config_read: Mutex::new(crate::daemon::control::config_stamp(&paths.config_file)),
            started_by: OnceLock::new(),
            node,
            granted: Default::default(),
            farm_port: std::sync::Arc::default(),
            farm_listen_error: Mutex::new(None),
            direct_listeners: Default::default(),
            joins: crate::farm::join::Joins::default(),
            pin: crate::farm::pin::Pin::open(&paths.dir),
            membership,
            grant_tag: grant_tag(&node, SystemTime::now()),
            peer_link: PeerLink::default(),
            rss: Arc::new(RssHistory::open(&paths.dir.join("rss-history"))),
            farm: std::sync::Arc::new(crate::farm::book::Farm::open(&paths.dir)),
            placement: crate::placement::live::Live::open(&paths.dir),
            incremental: crate::choices::Live::open(&paths.dir),
            dev: crate::choices::Live::open(&paths.dir),
            cold: crate::daemon::cold::Seen::open(&paths.dir.join(crate::daemon::cold::SEEN_FILE)),
            unmanaged: Default::default(),
            peer_sessions: Default::default(),
            peer_waits: Default::default(),
            daily,
            saved,
            liveness,
            compile_times: Arc::new(crate::daemon::lead::CompileTimes::open(
                &paths.dir.join(crate::daemon::lead::COMPILE_TIMES_FILE),
            )),
            script_runs: Arc::new(crate::daemon::handle::ScriptRuns::open(
                &paths.dir.join(crate::daemon::handle::SCRIPT_RUNS_FILE),
            )),
            levels: crate::daemon::levels::Levels::open(&paths.dir),
            script_turns: Default::default(),
            target_users: crate::daemon::handle::TargetUsers::open(
                &paths.dir.join(crate::daemon::handle::TARGET_USERS_FILE),
            ),
            critical: Default::default(),
            speculation: Default::default(),
            tuning: crate::daemon::tune::Tuning::open(&paths.dir.join(crate::daemon::tune::FILE)),
            prefetch: Default::default(),
            spec_runs: Default::default(),
            extras: Default::default(),
            tools: Default::default(),
            class_notes: crate::daemon::lead::ClassNotes::open(
                &paths.dir.join(crate::daemon::lead::CLASS_NOTES_FILE),
            ),
            handoff: Default::default(),
            opts,
        }
    }

    /// The config in force.
    pub fn cfg(&self) -> Arc<Config> {
        self.cfg.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Put `cfg` in force, and record why the file could not be used (`None`: it could).
    /// The reload calls it.
    pub fn set_config(&self, cfg: Config, error: Option<ConfigError>) {
        let cfg = Arc::new(cfg);
        self.opts.metered.set(cfg.metered);
        self.stores.set_config(cfg.clone());
        *self.cfg.write().unwrap_or_else(|p| p.into_inner()) = cfg;
        *self.config_error.lock().unwrap_or_else(|p| p.into_inner()) = error;
    }

    /// Compile slots: (total, in use). The total is what the config gives the machine, whatever
    /// runs; compiles outside mmrc and those of a daemon that drains are in use. With the
    /// jobserver, in use is also what its current FIFO lacks (implicit and codegen tokens alike:
    /// its real availability); without, the implicit tokens held. Never above the total: slots
    /// of stopped rustc are apart ([`State::slots_stopped`]), and resumed ones may
    /// oversubscribe for a while.
    pub fn slots_summary(&self) -> (u32, u32) {
        let s = self.admission.summary();
        let in_use = match self.admission.tokens_available() {
            Some(free) => s.total.saturating_sub(free),
            None => s.local_in_use + s.remote_in_use,
        };
        let in_use = in_use.min(s.total).saturating_add(s.external);
        (s.cores, in_use.min(s.cores))
    }

    /// The slots in use that compiles outside mmrc take.
    pub fn slots_outside(&self) -> u32 {
        let s = self.admission.summary();
        s.outside.min(s.cores)
    }

    /// Slots held by a rustc stopped for `stopped_for`: not in use, their tokens back in the
    /// pool.
    pub fn slots_stopped(&self) -> u32 {
        self.admission.summary().stopped
    }

    /// The queued compiles in admission order, as `status` shows them.
    pub fn queue_status(&self) -> Vec<QueuedStatus> {
        let q = self.admission.queued();
        let n = q.len();
        q.into_iter()
            .map(|t| QueuedStatus {
                krate: t.label,
                state: match (t.waiting_on, t.position) {
                    (WaitOn::Memory { .. }, _) => WAITING_ON_MEMORY.to_string(),
                    (WaitOn::Drive { .. }, _) => crate::farm::WAITS_FOR_SPACE.to_string(),
                    (WaitOn::Tokens, Some(k)) => format!("queued {k} of {n}"),
                    (WaitOn::Tokens, None) => format!("queued (of {n})"),
                },
            })
            .collect()
    }

    /// The machine-wide jobserver handed to every rustc the wrapper runs itself:
    /// the one `admission` takes its tokens from. `None` if it could not be made (yet:
    /// [`State::retry_jobserver`]).
    pub fn jobserver(&self) -> Option<Arc<Jobserver>> {
        self.admission.jobserver()
    }

    /// Try again to make the jobserver that could not be made at the start (a full disk).
    /// Adopted
    /// only while no slot is held ([`Admission::adopt_jobserver`]). True once there is one, or
    /// once there never can be: nothing to try again.
    pub fn retry_jobserver(&self) -> bool {
        use crate::daemon::slots::Adopt;
        if !self.admission.could_adopt() {
            return true;
        }
        let epoch = self.cfg().jobserver_epoch();
        let made = self.admission.adopt_jobserver(|tokens| {
            Jobserver::start(&self.paths.dir, tokens, epoch, self.opts.drain_max)
        });
        let mut off = self.jobserver_off.lock().unwrap_or_else(|p| p.into_inner());
        match made {
            Adopt::Adopted => {
                tracing::info!("jobserver made after all: rustc get the machine's FIFO again");
                *off = None;
                true
            }
            Adopt::NotNow => false,
            Adopt::Failed(why) => {
                *off = Some(why);
                false
            }
        }
    }

    /// Apply `cfg`'s limits to what is already running: the token pool, the remote cap and the
    /// memory reserve (nothing held is revoked). The reload calls it.
    pub fn apply_limits(&self, cfg: &Config) {
        self.admission.resize(cores(cfg), cfg.serve_slots());
        self.admission.set_swapout_warn(cfg.swapout_warn());
        self.admission.set_memory_reserve(cfg.memory_reserve());
    }

    /// Sample the counters into today's bucket ([`crate::daemon::daily`]); `s` is a snapshot
    /// just taken. Cheap: called at each status, save and load period.
    pub fn sample_daily(&self, s: &StatsSnapshot) {
        let totals = crate::daemon::daily::Counts {
            day: 0,
            requests: s.requests,
            hits: s.hits,
            hit_ms_saved: s.cpu_ms_saved,
            remote_ms_saved: s.remote_ms_saved,
            remote_compiles: s.remote_compiles,
            remote_fallbacks: s.remote_fallbacks,
            wrapper_fallbacks: s.wrapper_fallbacks,
            copied_bytes: self.stores.copied_bytes(),
            served_jobs: s.served_jobs,
            served_ms: s.served_ms,
        };
        self.daily
            .sample(crate::daemon::daily::local_day_now(), totals);
    }

    /// The counters, with the wrapper events (`<dir>/wrapper-events`) summed in.
    pub fn stats_snapshot(&self) -> StatsSnapshot {
        let mut s = self.stats.snapshot();
        let (t, before) = {
            let mut tally = self.wrapper_tally.lock().unwrap_or_else(|p| p.into_inner());
            let before = tally.sum().clone();
            (tally.update(&self.paths.dir).clone(), before)
        };
        if t.fallbacks > before.fallbacks || t.cap_waits > before.cap_waits {
            // Relayed to the log, once a minute at most.
            crate::log::limited("wrapper_fallbacks", |n| {
                tracing::warn!(
                    "wrappers ran {} compiles outside admission through the fallback cap ({:?}) \
                     and waited {} times for a fallback slot{}",
                    t.fallbacks,
                    t.reasons,
                    t.cap_waits,
                    crate::log::more(n)
                )
            });
        }
        s.wrapper_fallbacks = t.fallbacks;
        for r in WrapperFallback::ALL {
            let n = t.reasons.get(r.as_str()).copied().unwrap_or(0);
            s.wrapper_fallback_reasons.insert(r.as_str().to_string(), n);
        }
        s.reconnects = t.reconnects;
        s.fallback_cap_waits = t.cap_waits;
        (s.unadmitted_runs, s.pool_runs) = (t.unadmitted_runs, t.pool_runs);
        (s.memory_waits, s.rotations_on_death, s.cargo_deaths) = self.admission.counters();
        s
    }

    /// Leader liveness says leader `pid` of `flight` (under `key`) stalled (`Some(why)`), or
    /// moves again (`None`). Its slot leaves (or rejoins) the progress floor's count; a stall
    /// demotes its flight if that is still running, and its followers elect a new leader. Its
    /// rustc is left alone.
    pub fn leader_liveness(
        &self,
        pid: crate::sys::Pid,
        flight: &Weak<Flight>,
        key: &Digest,
        why: Option<StallCause>,
    ) {
        self.admission.rustc_stalled(pid, why.is_some());
        let (Some(why), Some(flight)) = (why, flight.upgrade()) else {
            return;
        };
        let what = match why {
            StallCause::Stopped => "is stopped",
            StallCause::NoCpu => "makes no progress",
            StallCause::NoExit => "exited, but its wrapper sent no Exit",
        };
        match self.flights.demote(key, &flight, why) {
            Demotion::Demoted => {
                self.stats.leader_demoted(why);
                tracing::warn!(
                    "flight leader rustc {pid} {what}: demoted, its followers elect a new leader"
                );
            }
            Demotion::Capped => tracing::warn!(
                "flight leader rustc {pid} {what}: not demoted, its unit was re-elected \
                 {REELECT_MAX} times after no-CPU stalls in {} minutes; its followers keep \
                 following it",
                REELECT_WINDOW.as_secs() / 60
            ),
            Demotion::Finished => {}
        }
    }

    /// Record that the daemon did `what` on its own (for `status` and `doctor`; the caller
    /// logs it). The newest [`MAINTENANCE_KEPT`] are kept.
    pub fn maintenance_event(&self, what: impl Into<String>) {
        let unix_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        let mut m = self.maintenance.lock().unwrap_or_else(|p| p.into_inner());
        if m.len() >= MAINTENANCE_KEPT {
            m.pop_front();
        }
        m.push_back(MaintenanceEvent {
            unix_ms,
            what: what.into(),
        });
    }

    /// Record that `unit`'s outputs held its roots' paths, `cause` where its source names one,
    /// if other crates can depend on it (a library or proc-macro, not a test): its package's
    /// earlier record goes, and the newest [`BOUND_CRATES_KEPT`] are kept.
    pub fn bound_crate(&self, unit: &crate::daemon::ingest::Unit, cause: Option<String>) {
        use crate::args::CrateType;
        let depended_on = !unit.args.test
            && unit.args.crate_types.iter().any(|t| {
                matches!(
                    t,
                    CrateType::Lib | CrateType::Rlib | CrateType::Dylib | CrateType::ProcMacro
                )
            });
        if !depended_on {
            return;
        }
        let krate = unit.args.crate_name.clone().unwrap_or_default();
        let package = crate::envutil::lookup(&unit.env, "CARGO_MANIFEST_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| unit.args.cwd.clone());
        let mut b = self.bound_crates.lock().unwrap_or_else(|p| p.into_inner());
        b.retain(|c| !(c.package == package && c.krate == krate));
        b.insert(
            0,
            crate::protocol::BoundCrate {
                krate,
                package,
                cause,
            },
        );
        b.truncate(BOUND_CRATES_KEPT);
    }

    /// The maintenance events kept, oldest first.
    pub fn maintenance_events(&self) -> Vec<MaintenanceEvent> {
        let m = self.maintenance.lock().unwrap_or_else(|p| p.into_inner());
        m.iter().cloned().collect()
    }

    /// Tell the running `serve` to end; false if none runs.
    pub fn end(&self, why: End) -> bool {
        self.ends
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|tx| tx.send(why).is_ok())
    }

    /// The daemon drains: no request is admitted or followed any more.
    pub fn draining(&self) -> bool {
        self.conns.draining()
    }
}

/// Maintenance events kept for `status`.
pub const MAINTENANCE_KEPT: usize = 20;

/// How many crates [`State::bound_crate`] keeps.
pub const BOUND_CRATES_KEPT: usize = 32;

fn cores(cfg: &Config) -> u32 {
    u32::try_from(cfg.cores()).unwrap_or(u32::MAX)
}

/// A daemon instance's grant tag: 32 bits of the hash of its node id and start time, never 0.
pub fn grant_tag(node: &NodeId, started: SystemTime) -> u32 {
    let nanos = started
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut h = blake3::Hasher::new();
    h.update(node);
    h.update(&nanos.to_le_bytes());
    let b = h.finalize();
    u32::from_le_bytes([
        b.as_bytes()[0],
        b.as_bytes()[1],
        b.as_bytes()[2],
        b.as_bytes()[3],
    ])
    .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With hundreds of live cargos, remembering one more checks the others' liveness
    /// only now and then (amortized O(1) per insert), not on every call; exited ones are still
    /// forgotten.
    #[test]
    fn told_prunes_only_when_grown() {
        let checks = std::cell::Cell::new(0usize);
        let alive = |p: u32, _s: u64| {
            checks.set(checks.get() + 1);
            p.is_multiple_of(2) || p < 1000
        };
        let mut told = Told::default();
        let n = 5000u32;
        for p in 1..=n {
            assert!(told.first((p, 7, "x".into()), alive));
            assert!(!told.first((p, 7, "x".into()), alive), "told twice");
        }
        assert!(checks.get() < 4 * n as usize, "{} checks", checks.get());
        // Cargos that exited (odd pids from 1000 on) were forgotten along the way.
        assert!(told.set.len() < n as usize, "{}", told.set.len());
        assert!(told.set.contains(&(n, 7, "x".into())));
    }
    #[cfg(unix)]
    use crate::daemon::slots::Kind;

    /// The accessors: the config in force is replaced as a whole with its error, and
    /// the slot summary reads the slots.
    #[cfg(unix)]
    #[test]
    fn config_replaced_with_its_error_and_slots_summarized() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let cfg = Config {
            cores: Some(3),
            ..Config::default()
        };
        let st = State::new(&paths, cfg, Options::for_paths(&paths));
        assert_eq!(st.cfg().cores(), 3);
        assert_eq!(st.slots_summary(), (3, 0));
        let _g = st.admission.try_acquire(Kind::Local).unwrap();
        assert_eq!(st.slots_summary(), (3, 1));
        // What runs outside mmrc is busy; the machine stays as large as it is.
        st.admission.set_external(1);
        assert_eq!((st.slots_summary(), st.slots_outside()), ((3, 2), 1));
        st.admission.set_external(9);
        assert_eq!((st.slots_summary(), st.slots_outside()), ((3, 3), 3));
        st.admission.set_external(0);
        assert_eq!((st.slots_summary(), st.slots_outside()), ((3, 1), 0));
        let fifo = st.jobserver().expect("jobserver");
        assert_eq!(fifo.tokens(), 3, "one pool: the FIFO holds every token");
        assert!(st.started_by.get().is_none());
        let err = ConfigError {
            path: paths.config_file.clone(),
            message: "bad".into(),
        };
        let next = Config {
            cores: Some(5),
            ..Config::default()
        };
        st.set_config(next.clone(), Some(err.clone()));
        assert_eq!(*st.cfg(), next);
        assert_eq!(*st.config_error.lock().unwrap(), Some(err));
        st.apply_limits(&next);
        assert_eq!(st.slots_summary(), (5, 1), "resized, nothing revoked");
        assert_eq!(fifo.tokens(), 5);
        st.set_config(Config::default(), None);
        assert_eq!(*st.config_error.lock().unwrap(), None);
    }

    /// A daemon started while its state dir's disk is full makes no FIFO ("jobserver
    /// disabled: No space left on device"). Its jobserver is made once it can be, and status
    /// then stops saying it is off.
    #[cfg(unix)]
    #[test]
    fn jobserver_made_once_the_state_dir_takes_it() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("state");
        std::fs::create_dir(&dir).unwrap();
        let paths = Paths {
            dir: dir.clone(),
            socket: dir.join("d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let cfg = Config {
            cores: Some(3),
            ..Config::default()
        };
        // No FIFO can be made in it (as on a full disk).
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o555);
        let st = State::new(&paths, cfg, Options::for_paths(&paths));
        assert!(st.jobserver().is_none());
        assert!(st.jobserver_off.lock().unwrap().is_some());
        assert!(!st.retry_jobserver(), "still cannot");
        assert!(st.jobserver().is_none());
        mode(0o755);
        // Not while a slot is held by count.
        let held = st.admission.try_acquire(Kind::Local).unwrap();
        assert!(!st.retry_jobserver());
        assert!(st.jobserver().is_none());
        drop(held);
        assert!(st.retry_jobserver());
        let js = st.jobserver().expect("made now");
        assert_eq!(js.tokens(), 3);
        assert!(js.path().starts_with(&dir) && js.path().exists());
        assert_eq!(*st.jobserver_off.lock().unwrap(), None);
        let a = st.admission.try_acquire(Kind::Local).unwrap();
        assert_eq!(
            a.jobserver_auth(),
            Some(format!("fifo:{}", js.path().display()))
        );
        assert!(st.retry_jobserver(), "nothing left to retry");
    }

    /// `memory_reserve_mb` replaces the computed reserve at start and on reload.
    #[test]
    fn memory_reserve_follows_config() {
        use crate::daemon::memory::{MemSample, Pressure};
        const GIB: u64 = 1 << 30;
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let reserve = |mb| Config {
            memory_reserve_mb: mb,
            ..Config::default()
        };
        let st = State::new(&paths, reserve(Some(1024)), Options::for_paths(&paths));
        st.admission.set_memory(std::sync::Arc::new(|| {
            Ok(MemSample {
                available: 8 * GIB,
                physical: 64 * GIB,
                pressure: Pressure::Normal,
            })
        }));
        assert_eq!(st.admission.mem_headroom(), Some(7 * GIB));
        // Unset: 12.5% of 64 GiB, at most 4 GiB.
        st.apply_limits(&reserve(None));
        assert_eq!(st.admission.mem_headroom(), Some(4 * GIB));
        st.apply_limits(&reserve(Some(0)));
        assert_eq!(st.admission.mem_headroom(), Some(8 * GIB));
    }

    /// Maintenance events are kept, the newest `MAINTENANCE_KEPT`.
    #[test]
    fn maintenance_events_kept_newest() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        for i in 0..MAINTENANCE_KEPT + 3 {
            st.maintenance_event(format!("event {i}"));
        }
        let events = st.maintenance_events();
        assert_eq!(events.len(), MAINTENANCE_KEPT);
        assert_eq!(events[0].what, "event 3");
        assert_eq!(
            events.last().unwrap().what,
            format!("event {}", MAINTENANCE_KEPT + 2)
        );
    }

    /// New wrapper fallbacks found when the counters are read are relayed to the log,
    /// at most once a minute.
    #[test]
    fn wrapper_fallbacks_relayed_to_the_log_rate_limited() {
        use crate::wrapper::events::{WrapperEvent, record};
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let kind = "wrapper_fallbacks";
        let ev = WrapperEvent::Fallback(WrapperFallback::NoDaemon);
        record(&paths.dir, &ev, 1, "a");
        assert_eq!(st.stats_snapshot().wrapper_fallbacks, 1);
        let before = crate::log::suppressed(kind);
        // Nothing new: nothing to log.
        st.stats_snapshot();
        assert_eq!(crate::log::suppressed(kind), before);
        record(&paths.dir, &ev, 1, "b");
        assert_eq!(st.stats_snapshot().wrapper_fallbacks, 2);
        assert!(
            crate::log::suppressed(kind) > before,
            "within the minute: suppressed"
        );
    }
}
