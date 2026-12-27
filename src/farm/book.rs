//! A daemon's farm book: its own summary (sampled at most once per load period, only when
//! someone asks: a session's `Load` or `Alive`, or a viewer), the summaries its sessions
//! brought (from its peers' `Load`s and its clients' `Alive`s) with what each relayed one hop
//! further, ten minutes of history per machine (in memory only), the jobs it serves for other
//! machines (for `cancel`, and for [`JOB_SHOWN`] once ended), and its upgrades under way. [`Farm::view`] assembles the farm a
//! viewer sees: this machine, its peers and clients, and theirs (one hop, deduplicated by node
//! id, a direct report preferred; relayed rows are view-only).

use super::progress::Progress;
use super::sample::Cpu;
use super::switches::{Switches, Which};
use super::{Ended, JobEnd, Problem, Summary};
use crate::daemon::state::State;
use crate::protocol::PeerStatus;
use crate::remote::proto::NodeId;
use crate::sys::net::UnixStream;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A direct report older than this shows its row as lost.
pub const LIVE: Duration = Duration::from_secs(10);
/// A client silent this long leaves the view.
pub const CLIENT_GONE: Duration = Duration::from_secs(60);
/// Relayed summaries go out at most this often on a session, and only when changed.
pub const RELAY_EVERY: Duration = Duration::from_secs(5);
/// One history point per machine at most this often; [`HISTORY_POINTS`] of them: 10 minutes.
pub const HISTORY_EVERY: Duration = Duration::from_secs(10);
pub const HISTORY_POINTS: usize = 60;
/// A machine's history is dropped once it has had no point for this long (its sparkline's
/// whole span): machines that come and go (CI runners) leave nothing behind.
const HISTORY_KEPT: Duration = Duration::from_secs(600);
/// Down peers named in their problem, at most (a summary rides every `Load`).
const PEERS_NAMED: usize = 5;
/// The slower parts of this machine's summary (counters of the day, problems) are recomputed
/// at most this often; its toolchains at most every [`TOOLCHAINS_EVERY`].
const SLOW_EVERY: Duration = Duration::from_secs(5);
const TOOLCHAINS_EVERY: Duration = Duration::from_secs(300);
/// The cross-drive problem shows from this many bytes copied in the last
/// [`CROSS_DRIVE_SPAN`]; the fallbacks problem while compiles ran without the daemon in the last
/// [`FALLBACKS_SPAN`].
const CROSS_DRIVE: u64 = 256 << 20;
const CROSS_DRIVE_SPAN: Duration = Duration::from_secs(3600);
const FALLBACKS_SPAN: Duration = Duration::from_secs(600);
/// The network interface is looked at again at most this often.
const NET_EVERY: Duration = Duration::from_secs(30);
/// An ended job stays in the details this long, with its outcome and how long it took.
pub const JOB_SHOWN: Duration = Duration::from_secs(5);
/// A failed upgrade's reason stays on its row this long, unless its machine is connected on this
/// build meanwhile ([`Farm::upgrade_settled`]).
pub const UPGRADE_SHOWN: Duration = Duration::from_secs(600);

/// The state of a job row for a compile that runs outside mmrc.
pub const OUTSIDE: &str = "outside mmrc";

/// How a row's state starts once an upgrade of its machine failed.
const UPGRADE_FAILED: &str = "upgrade failed";

/// How long a machine's row says `upgraded` after an upgrade of it succeeded.
pub const UPGRADED_SHOWN: Duration = Duration::from_secs(60);

/// One history point (sparklines).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Point {
    pub cpu: Option<u8>,
    pub slots: u32,
    pub queue: u32,
    pub hit: Option<u8>,
}

/// How the viewer knows a machine.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// The viewer itself.
    Me,
    /// A configured peer (the viewer has its own session to it: it may act on it).
    Peer,
    /// A machine with a session to the viewer.
    Client,
    /// Relayed by this machine (view-only).
    Via(String),
    /// A configured peer with no summary (down, or refused for its protocol).
    Stub,
}

/// One machine in the farm view.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The name the viewer knows it by (a member's name in the farm, else its host name).
    pub name: String,
    pub link: Link,
    /// The network link the viewer's jobs go to it over, while connected: `direct`,
    /// `local`, `vpn` or `routed`.
    pub route: Option<String>,
    /// How long a round trip to it takes now, µs, as this machine measures it on that link
    /// ([`crate::remote::paths::PathStats::rtt_now`]); configured peers only, while connected.
    #[serde(default)]
    pub rtt_us: Option<u64>,
    /// `up`, `serve off`, `via node-s`, `lost 12s`, `upgrading: …`, or a stub's reason.
    pub state: String,
    /// Whether the viewer may act on it.
    pub manageable: bool,
    /// Milliseconds since its summary came.
    pub age_ms: Option<u64>,
    pub summary: Summary,
    pub history: Vec<Point>,
    /// What a job there costs the viewer, as the viewer learned it (configured peers only).
    pub costs: Option<crate::protocol::PeerCosts>,
}

/// The farm a viewer sees.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FarmView {
    /// The viewer's own name.
    pub me: String,
    pub rows: Vec<Row>,
}

impl FarmView {
    /// The row `name` means: `local` or `.` (this machine), a row's name in any case, the
    /// machine's host name, or its code (`ab12cd`, or as shown in `runner (ab12cd)`). An error
    /// names the choices when several fit.
    pub fn find(&self, name: &str) -> Result<&Row, String> {
        let name = name.trim();
        let is_me = |r: &&Row| r.link == Link::Me;
        if name == "local" || name == "." {
            return (self.rows.iter().find(is_me)).ok_or_else(|| "no row of this machine".into());
        }
        let code = code_in(name).to_ascii_lowercase();
        let code_of = |r: &Row| crate::net::identity::hex(&r.summary.node[..3]);
        let same = crate::placement::same_name;
        let forms: [&dyn Fn(&Row) -> bool; 4] = [
            &|r| r.name == name,
            &|r| {
                r.summary.node != NodeId::default()
                    && crate::net::identity::is_code(&r.summary.node, &code)
            },
            &|r| same(&r.name, name),
            &|r| same(&r.summary.host, name),
        ];
        for fits in forms {
            let hits: Vec<&Row> = self.rows.iter().filter(|r| fits(r)).collect();
            match hits.as_slice() {
                [] => {}
                [r] => return Ok(r),
                many => {
                    // Two keys may have the same code, one made so: more of it tells them apart.
                    let short: std::collections::HashSet<String> =
                        many.iter().map(|r| code_of(r)).collect();
                    let n = if short.len() < many.len() { 8 } else { 3 };
                    let code = |r: &Row| crate::net::identity::hex(&r.summary.node[..n]);
                    let codes: Vec<String> = (many.iter())
                        .map(|r| format!("{} ({})", r.summary.host, code(r)))
                        .collect();
                    return Err(format!(
                        "{} machines are called {name}: {}. Use the code in brackets",
                        many.len(),
                        codes.join(", ")
                    ));
                }
            }
        }
        Err(format!(
            "no machine {name} in this farm (see mmrc farm status)"
        ))
    }
}

/// The code in a machine's shown name (`runner (ab12cd)`), else `name`: what a command takes
/// without quotes.
pub fn code_in(name: &str) -> &str {
    name.strip_suffix(')')
        .and_then(|n| n.rsplit_once(" ("))
        .map_or(name, |(_, code)| code)
}

struct Heard {
    summary: Summary,
    at: Instant,
    name: String,
    relayed: Vec<Summary>,
}

/// A job this machine serves for another, until its guard drops.
struct ServedJob {
    krate: String,
    target: String,
    origin: String,
    started: Instant,
    stream: UnixStream,
    /// How it ended, once known (the first word told stays).
    end: Option<JobEnd>,
}

/// A served job that ended, shown for [`JOB_SHOWN`].
struct EndedJob {
    krate: String,
    target: String,
    origin: String,
    took: Duration,
    at: Instant,
    end: JobEnd,
}

#[derive(Default)]
struct Served {
    next: u64,
    jobs: HashMap<u64, ServedJob>,
    /// Ended within [`JOB_SHOWN`], oldest first.
    ended: VecDeque<EndedJob>,
    /// Today's use by origin machine: (day, jobs, wall ms).
    usage: HashMap<String, (i64, u64, u64)>,
}

impl Served {
    fn prune(&mut self, now: Instant) {
        while self
            .ended
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.at) >= JOB_SHOWN)
        {
            self.ended.pop_front();
        }
    }
}

/// Unregisters a served job when dropped.
pub struct ServedGuard {
    farm: Arc<Farm>,
    id: u64,
}

impl ServedGuard {
    /// How the job ended: its rustc's exit (`Done` or `Failed`). A word told before (a
    /// cancel) stays.
    pub fn ended(&self, end: JobEnd) {
        if let Some(j) = lock(&self.farm.served).jobs.get_mut(&self.id) {
            j.end.get_or_insert(end);
        }
    }
}

impl Drop for ServedGuard {
    fn drop(&mut self) {
        let mut s = lock(&self.farm.served);
        if let Some(j) = s.jobs.remove(&self.id) {
            let machine = j.origin.split(':').next().unwrap_or("?").to_string();
            let day = crate::daemon::daily::local_day_now();
            let now = Instant::now();
            let took = now.saturating_duration_since(j.started);
            let ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX);
            let u = s.usage.entry(machine).or_insert((day, 0, 0));
            if u.0 != day {
                *u = (day, 0, 0);
            }
            u.2 = u.2.saturating_add(ms);
            s.prune(now);
            s.ended.push_back(EndedJob {
                krate: j.krate,
                target: j.target,
                origin: j.origin,
                took,
                at: now,
                end: j.end.unwrap_or(JobEnd::Gone),
            });
        }
    }
}

/// The platform this machine's daemon runs on.
pub(crate) fn host_triple(state: &State) -> String {
    (state.opts.hooks.host_triple()).unwrap_or_else(crate::remote::server::host_triple)
}

/// The slower part of this machine's summary.
#[derive(Clone, Default)]
struct Slow {
    hit_percent: Option<u8>,
    hits: u64,
    requests: u64,
    saved_hits_secs: u64,
    saved_remote_secs: u64,
    problems: Vec<Problem>,
    cache_bytes: u64,
    cache_counting: bool,
    cache_budget: Option<u64>,
    storage: Option<crate::protocol::FolderUsage>,
    disk_free: Option<u64>,
    net: Option<crate::net::iface::Iface>,
}

/// A total that only grows, sampled as time goes: how much it grew over a recent span.
#[derive(Debug, Default)]
struct Growth(VecDeque<(Instant, u64)>);

impl Growth {
    /// Take `total` at `now`: how much it grew since the newest sample at least `span` old
    /// (the oldest kept, before there is one).
    fn sample(&mut self, now: Instant, total: u64, span: Duration) -> u64 {
        while self.0.len() >= 2 && self.0[1].0 + span <= now {
            self.0.pop_front();
        }
        self.0.push_back((now, total));
        total.saturating_sub(self.0.front().map_or(total, |s| s.1))
    }
}

/// The totals behind the problems that count recent events.
#[derive(Debug, Default)]
struct Recent {
    fallbacks: Growth,
    copied: Growth,
}

impl Recent {
    /// The problems of compiles run without the daemon (`fallbacks`, a total) and of bytes
    /// copied between drives (`copied`, a total), over their recent spans, as of `now`.
    fn problems(&mut self, now: Instant, fallbacks: u64, copied: u64) -> Vec<Problem> {
        let mut out = Vec::new();
        let n = self.fallbacks.sample(now, fallbacks, FALLBACKS_SPAN);
        if n > 0 {
            out.push(Problem {
                code: "fallbacks".into(),
                text: format!(
                    "{n} compile{} ran without the daemon in the last 10 minutes",
                    if n == 1 { "" } else { "s" }
                ),
                fix: "mmrc doctor says why".into(),
            });
        }
        let b = self.copied.sample(now, copied, CROSS_DRIVE_SPAN);
        if b >= CROSS_DRIVE {
            out.push(Problem {
                code: "cross_drive".into(),
                text: format!(
                    "{} copied between drives in the last hour instead of cloned",
                    super::bytes(b)
                ),
                fix: "mmrc setup --build-dir, or see mmrc doctor".into(),
            });
        }
        out
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The installed toolchains, and the rustup targets (`None`: no rustup).
type Toolchains = (Vec<String>, Option<Vec<String>>);

/// A machine's history: when its last point was taken (`None`: due), and its points.
type History = (Option<Instant>, VecDeque<Point>);

/// A daemon's farm book.
pub struct Farm {
    pub switches: Switches,
    pub progress: Arc<Progress>,
    started: Instant,
    cpu: Mutex<Cpu>,
    me: Mutex<Option<(Summary, Instant)>>,
    slow: Mutex<Option<(Slow, Instant)>>,
    toolchains: Mutex<Option<(Toolchains, Instant)>>,
    recent: Mutex<Recent>,
    net: Mutex<Option<(Option<crate::net::iface::Iface>, Instant)>>,
    peers: Mutex<HashMap<NodeId, Heard>>,
    clients: Mutex<HashMap<NodeId, Heard>>,
    history: Mutex<HashMap<NodeId, History>>,
    served: Mutex<Served>,
    /// Upgrades this daemon runs, by target name: their progress, and when they ended.
    /// Each upgrade's text and, once it ended, until when it is shown.
    upgrades: Mutex<HashMap<String, (String, Option<Instant>)>>,
    /// Held while this machine is upgraded: one upgrade at a time.
    pub upgrading: Mutex<()>,
    /// What a `Load` and an `Alive` carry that touches the disk, from the sampler thread
    /// ([`Farm::publish`]): whether the store takes nothing new, and this machine's summary.
    /// Sessions read it and never wait on a disk (a drive macOS holds behind a permission
    /// prompt blocks every call into it).
    pushed: Mutex<Option<(bool, Summary)>>,
    /// The sampler thread runs: sessions read [`Farm::pushed`] instead of sampling.
    sampler: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for Farm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Farm").finish_non_exhaustive()
    }
}

/// Per session: when relayed summaries last went out, and a digest of them.
#[derive(Default)]
pub struct RelayGate {
    last: Option<Instant>,
    digest: Option<[u8; 32]>,
}

impl RelayGate {
    /// The relayed summaries to send now on a session to `to` (`None`: not due, or unchanged).
    pub fn next(&mut self, farm: &Farm, to: NodeId) -> Option<Vec<Summary>> {
        if self.last.is_some_and(|t| t.elapsed() < RELAY_EVERY) {
            return None;
        }
        self.last = Some(Instant::now());
        let list = farm.relay_for(to);
        // Uptime and small moves of CPU and memory are not news: only the
        // steady form of the list is compared.
        let steady: Vec<Summary> = list.iter().map(steady).collect();
        let bytes = postcard::to_stdvec(&steady).ok()?;
        let d = *blake3::hash(&bytes).as_bytes();
        if self.digest == Some(d) {
            return None;
        }
        self.digest = Some(d);
        Some(list)
    }
}

impl Farm {
    /// The book of a daemon with state dir `dir`.
    pub fn open(dir: &std::path::Path) -> Farm {
        Farm {
            switches: Switches::open(dir),
            progress: Arc::new(Progress::open(dir)),
            started: Instant::now(),
            cpu: Mutex::new(Cpu::default()),
            me: Mutex::new(None),
            slow: Mutex::new(None),
            toolchains: Mutex::new(None),
            recent: Mutex::new(Recent::default()),
            net: Mutex::new(None),
            peers: Mutex::new(HashMap::new()),
            clients: Mutex::new(HashMap::new()),
            history: Mutex::new(HashMap::new()),
            served: Mutex::new(Served::default()),
            upgrades: Mutex::new(HashMap::new()),
            upgrading: Mutex::new(()),
            pushed: Mutex::new(None),
            sampler: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The sampler thread is about to start: from now on sessions read what it publishes.
    pub fn sampler_started(&self) {
        self.sampler
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// The sampler's latest: whether the store is full, and this machine's summary.
    pub fn publish(&self, full: bool, me: Summary) {
        *lock(&self.pushed) = Some((full, me));
    }

    /// For a `Load`: whether the store takes nothing new, and this machine's summary. With
    /// the sampler running, its latest (none yet: full, no summary), never waiting on a disk;
    /// without it (tests), sampled here.
    pub fn for_load(
        &self,
        state: &State,
        full_now: impl FnOnce() -> bool,
    ) -> (bool, Option<Summary>) {
        if self.sampler.load(std::sync::atomic::Ordering::Relaxed) {
            return match &*lock(&self.pushed) {
                Some((full, me)) => (*full, Some(me.clone())),
                None => (true, None),
            };
        }
        (full_now(), Some(self.me(state)))
    }

    /// This machine's summary for an `Alive`, by the same rule as [`Farm::for_load`].
    pub fn summary_now(&self, state: &State) -> Option<Summary> {
        if self.sampler.load(std::sync::atomic::Ordering::Relaxed) {
            return lock(&self.pushed).as_ref().map(|(_, me)| me.clone());
        }
        Some(self.me(state))
    }

    /// Whether this machine serves peers' jobs now (the config's `serve_peers` and the serve
    /// switch).
    pub fn serving(&self, state: &State) -> bool {
        state.cfg().serve_peers()
            && self.switches.on(Which::Serve)
            && state.placement.holds_serving().is_none()
    }

    /// This machine's summary: sampled at most once per `load_every`.
    pub fn me(&self, state: &State) -> Summary {
        let every = state.opts.load_every;
        let mut me = lock(&self.me);
        if let Some((s, at)) = me.as_ref()
            && at.elapsed() < every
        {
            return s.clone();
        }
        let s = self.sample(state);
        self.remember(&s);
        *me = Some((s.clone(), Instant::now()));
        s
    }

    fn sample(&self, state: &State) -> Summary {
        let cfg = state.cfg();
        let board = state.conns.board();
        let mut pids: Vec<u32> = vec![std::process::id()];
        pids.extend(
            board
                .iter()
                .map(|(id, _)| id.wrapper_pid)
                .filter(|&p| p != 0),
        );
        let cpu = lock(&self.cpu).sample(&pids);
        let mem = state.admission.memory();
        let swap = crate::daemon::memory::inputs().ok();
        let (slots_total, slots_in_use) = state.slots_summary();
        let mut cargos: Vec<u32> = board.iter().map(|(id, _)| id.cargo_pid).collect();
        cargos.sort_unstable();
        cargos.dedup();
        let slow = self.slow(state);
        let saved = state.saved.figures();
        let (toolchains, rustup_targets) = self.toolchains();
        let core_kinds = crate::power::core_kinds();
        let low_power = crate::power::low_power();
        let dev = state.dev.book();
        state.admission.set_power_cap(
            low_power.then(|| crate::power::low_power_slots(cfg.serve_slots(), &core_kinds)),
        );
        Summary {
            node: state.node,
            host: super::host_name(&state.opts.hooks),
            labels: cfg.labels().to_vec(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            build: crate::build().to_string(),
            host_triple: host_triple(state),
            toolchains,
            rustup_targets,
            serve: if let Some(until) = state.placement.holds_serving()
                && self.switches.on(Which::Serve)
                && cfg.serve_peers()
            {
                super::Switch {
                    on: false,
                    by: Some("a placement rule".into()),
                    ago_secs: None,
                    held: true,
                    until,
                }
            } else if cfg.serve_peers() {
                self.switches.get(Which::Serve)
            } else {
                super::Switch {
                    on: false,
                    by: Some("config (serve_peers = false)".into()),
                    ago_secs: None,
                    held: false,
                    until: None,
                }
            },
            send: self.switches.get(Which::Send),
            remote_admin: cfg.remote_admin(),
            cpu: cpu.total,
            cpu_cores: cpu.cores,
            cpu_mmrc: cpu.mmrc,
            gpu: super::gpu::busy(),
            mem_used: mem.map(|m| m.physical.saturating_sub(m.available)),
            mem_total: mem.map(|m| m.physical),
            swap_used: swap.map(|s| s.swap_used),
            swap_total: swap.map(|s| s.swap_total),
            disk_free: slow.disk_free,
            slots_total,
            slots_in_use,
            slots_stopped: state.slots_stopped(),
            outside_jobs: u32::try_from(state.unmanaged.running().len()).unwrap_or(u32::MAX),
            slots_outside: state.slots_outside(),
            queued: u32::try_from(state.admission.waiting()).unwrap_or(u32::MAX),
            local_jobs: u32::try_from(board.iter().filter(|(_, w)| w.is_none()).count())
                .unwrap_or(u32::MAX),
            served_jobs: state
                .stats
                .served_jobs_running
                .load(std::sync::atomic::Ordering::Relaxed),
            builds: u32::try_from(cargos.len()).unwrap_or(u32::MAX),
            cache_bytes: slow.cache_bytes,
            cache_counting: slow.cache_counting,
            cache_budget: slow.cache_budget,
            storage: slow.storage,
            hit_percent: slow.hit_percent,
            hits: slow.hits,
            requests: slow.requests,
            saved_hits_secs: slow.saved_hits_secs,
            saved_remote_secs: slow.saved_remote_secs,
            saved_today_secs: saved.today_ms.div_ceil(1000),
            saved_total_secs: saved.total_ms.div_ceil(1000),
            saved_since: saved.since,
            problems: slow.problems,
            uptime_secs: self.started.elapsed().as_secs(),
            core_kinds,
            low_power,
            net: slow.net,
            placement: crate::placement::live::summary_line(state),
            estimates: crate::protocol::accuracy_line(&state.tuning.report()),
            dev: dev.machine.clone().unwrap_or_default().to_string(),
            tools: state.tools.report(&cfg.skip_tools),
        }
    }

    /// The network interface farm traffic goes through, looked at again at most every
    /// [`NET_EVERY`] (toward the connected peers of `statuses`).
    fn net(&self, statuses: &[PeerStatus]) -> Option<crate::net::iface::Iface> {
        let mut n = lock(&self.net);
        if let Some((v, at)) = n.as_ref()
            && at.elapsed() < NET_EVERY
        {
            return v.clone();
        }
        let peers: Vec<std::net::IpAddr> = statuses
            .iter()
            .filter(|p| p.state == "connected")
            .filter_map(|p| link_addr(&p.connection))
            .collect();
        let v = crate::net::iface::detect(&peers);
        *n = Some((v.clone(), Instant::now()));
        v
    }

    /// What peer `node` last said it has of the tools builds need.
    pub fn tools_of(&self, node: &NodeId) -> Option<Box<crate::buildtools::Tools>> {
        lock(&self.peers).get(node)?.summary.tools.clone()
    }

    fn toolchains(&self) -> Toolchains {
        let mut t = lock(&self.toolchains);
        if let Some((v, at)) = t.as_ref()
            && at.elapsed() < TOOLCHAINS_EVERY
        {
            return v.clone();
        }
        let mut names: Vec<String> = crate::setup::local_toolchains()
            .into_iter()
            .map(|(i, _)| format!("{} {}", i.id.release, origin_word(&i.origin)))
            .collect();
        names.sort();
        names.dedup();
        let rustup_home = std::env::var_os("RUSTUP_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                (crate::fsutil::cargos_home(|k| std::env::var_os(k)))
                    .unwrap_or_else(crate::fsutil::home_dir)
                    .join(".rustup")
            });
        let v = (names, super::sample::rustup_targets(&rustup_home));
        *t = Some((v.clone(), Instant::now()));
        v
    }

    fn slow(&self, state: &State) -> Slow {
        let mut slow = lock(&self.slow);
        if let Some((s, at)) = slow.as_ref()
            && at.elapsed() < SLOW_EVERY
        {
            return s.clone();
        }
        let snap = state.stats_snapshot();
        state.sample_daily(&snap);
        let day = crate::daemon::daily::local_day_now();
        let today = state.daily.today(day);
        let stores = state.stores.open_stores();
        let cfg = state.cfg();
        let root = &state.opts.store_root;
        let hung = state.stores.drive_hung();
        let free_at = |p: &std::path::Path| hung.is_none().then(|| crate::store::free_bytes(p))?;
        let disk_free = free_at(root).or_else(|| root.parent().and_then(free_at));
        let mut problems = Vec::new();
        let p = |code: &str, text: String, fix: &str| Problem {
            code: code.into(),
            text,
            fix: fix.into(),
        };
        if let Some(free) = disk_free
            && free < cfg.min_free()
        {
            problems.push(p(
                "disk_low",
                format!("{} free on the storage drive", super::bytes(free)),
                "free space, or lower cache_size_gb (mmrc clean empties the cache)",
            ));
        }
        if let Some(low) = state.admission.lowest_drive() {
            // Says more than that nothing new is cached.
            problems.retain(|q: &Problem| q.code != "disk_low");
            problems.push(p(
                "disk_low",
                crate::daemon::room::said(&low),
                crate::daemon::room::FIX,
            ));
        }
        if let Some(m) = state.admission.memory()
            && m.pressure != crate::daemon::memory::Pressure::Normal
        {
            problems.push(p(
                "swap",
                "memory is short: fewer compiles start there".into(),
                "fewer cores or serve_slots (mmrc farm slots)",
            ));
        }
        problems.extend(lock(&self.recent).problems(
            Instant::now(),
            snap.wrapper_fallbacks,
            state.stores.copied_bytes(),
        ));
        problems.extend(state.unmanaged.problem(Instant::now()));
        if let Some(e) = lock(&state.config_error).as_ref() {
            problems.push(p("config", e.to_string(), "fix the config file"));
        }
        if let Some(t) = hung {
            problems.push(p(
                "storage_hung",
                format!(
                    "the storage's drive has not answered for {} s: compiles run uncached",
                    t.as_secs()
                ),
                crate::daemon::drive::hint(),
            ));
        } else if let Some(dir) = state.stores.storage_missing() {
            problems.push(p(
                "storage_missing",
                format!("the storage folder {} is missing", dir.display()),
                "plug its drive back in",
            ));
        }
        let started_by = state.started_by.get().copied();
        if started_by.is_some_and(|b| b != crate::protocol::StartedBy::InProcess)
            && crate::daemon::control::this_wrapper_drift(&|k| std::env::var_os(k)).is_some()
        {
            problems.push(p(
                "wrapper_drift",
                "cargo's rustc-wrapper is another mmrc than this daemon".into(),
                "mmrc setup",
            ));
        }
        // A short-lived machine that is gone is as expected.
        let view = state.membership.view();
        let brief: std::collections::HashSet<String> = (state.membership.peers().into_iter())
            .filter(|p| view.members.get(&p.key).is_some_and(|m| m.ephemeral))
            .map(|p| p.host)
            .collect();
        let mut statuses = state.peers.status();
        statuses.retain(|ps| ps.state == "connected" || !brief.contains(&ps.host));
        problems.extend(peer_problems(
            &super::host_name(&state.opts.hooks),
            &statuses,
        ));
        // The privacy rule: no user name, no full path leaves the machine.
        for p in &mut problems {
            p.text = super::scrub(&p.text);
        }
        let s = Slow {
            hit_percent: today.hit_percent(),
            hits: today.hits,
            requests: today.requests,
            saved_hits_secs: today.hit_ms_saved / 1000,
            saved_remote_secs: today.remote_ms_saved / 1000,
            problems,
            cache_bytes: stores.iter().map(|s| s.bytes()).sum(),
            cache_counting: stores.iter().any(|s| !s.indexed()),
            cache_budget: stores
                .iter()
                .find(|s| s.root() == root.as_path())
                .map(|_| state.stores.room()),
            storage: state
                .janitor
                .folder_usage()
                .map(|u| crate::protocol::FolderUsage {
                    store: state.stores.folder_store_bytes(),
                    ..u
                }),
            disk_free,
            net: self.net(&statuses),
        };
        *slow = Some((s.clone(), Instant::now()));
        s
    }

    /// A history point for `s`, at most every [`HISTORY_EVERY`].
    fn remember(&self, s: &Summary) {
        let mut h = lock(&self.history);
        // No `Instant` arithmetic: the monotonic clock may be under 10 s just after boot.
        let e = h.entry(s.node).or_insert_with(|| (None, VecDeque::new()));
        if e.0.is_some_and(|t| t.elapsed() < HISTORY_EVERY) {
            return;
        }
        e.0 = Some(Instant::now());
        if e.1.len() >= HISTORY_POINTS {
            e.1.pop_front();
        }
        e.1.push_back(Point {
            cpu: s.cpu,
            slots: s.slots_in_use,
            queue: s.queued,
            hit: s.hit_percent,
        });
    }

    fn history_of(&self, node: &NodeId) -> Vec<Point> {
        lock(&self.history)
            .get(node)
            .map(|(_, v)| v.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Peer `host` (a configured one: this daemon's own session) reported `s`, relaying
    /// `relayed` (`None`: unchanged).
    pub fn heard_peer(&self, host: &str, s: Summary, relayed: Option<Vec<Summary>>) {
        // Another node under this name is the machine before a reinstall, or the box it
        // replaced: its summary and relays go.
        let node = s.node;
        lock(&self.peers).retain(|n, h| *n == node || h.name != host);
        self.heard(&self.peers, host.to_string(), s, relayed);
        self.prune();
    }

    /// What configured peer `host` calls itself and its labels, from its last summary (none
    /// before its first): the names placement's `send_to` matches besides `host`.
    pub fn peer_names(&self, host: &str) -> Vec<String> {
        lock(&self.peers)
            .values()
            .find(|h| h.name == host)
            .map(|h| {
                let mut names = vec![h.summary.host.clone()];
                names.extend(h.summary.labels.iter().cloned());
                names
            })
            .unwrap_or_default()
    }

    /// A client's `Alive` carried `s`, relaying `relayed`.
    pub fn heard_client(&self, s: Summary, relayed: Option<Vec<Summary>>) {
        let name = s.host.clone();
        self.heard(&self.clients, name, s, relayed);
        self.prune();
    }

    /// Drop what machines that `member` says are gone from the farm reported.
    pub fn forget_unless(&self, member: impl Fn(&NodeId) -> bool) {
        for map in [&self.peers, &self.clients] {
            lock(map).retain(|n, _| member(n));
        }
    }

    /// Drop what no view would show: clients silent for [`CLIENT_GONE`] with
    /// what they relayed, and the history of machines with no point for [`HISTORY_KEPT`].
    /// Run as reports come, so a daemon nobody views stays bounded.
    fn prune(&self) {
        lock(&self.clients).retain(|_, h| h.at.elapsed() < CLIENT_GONE);
        lock(&self.history).retain(|_, (last, _)| last.is_some_and(|t| t.elapsed() < HISTORY_KEPT));
    }

    fn heard(
        &self,
        map: &Mutex<HashMap<NodeId, Heard>>,
        name: String,
        s: Summary,
        relayed: Option<Vec<Summary>>,
    ) {
        self.remember(&s);
        if let Some(r) = &relayed {
            for x in r {
                self.remember(x);
            }
        }
        let mut m = lock(map);
        let node = s.node;
        match m.get_mut(&node) {
            Some(h) => {
                h.summary = s;
                h.at = Instant::now();
                h.name = name;
                if let Some(r) = relayed {
                    h.relayed = r;
                }
            }
            None => {
                m.insert(
                    node,
                    Heard {
                        summary: s,
                        at: Instant::now(),
                        name,
                        relayed: relayed.unwrap_or_default(),
                    },
                );
            }
        }
    }

    /// The direct summaries this machine passes on to `to` (not `to`'s own), stripped for
    /// relaying: its own and those its live sessions brought.
    pub fn relay_for(&self, to: NodeId) -> Vec<Summary> {
        let mut out: Vec<Summary> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        seen.insert(to);
        lock(&self.clients).retain(|_, h| h.at.elapsed() < CLIENT_GONE);
        for map in [&self.peers, &self.clients] {
            for (node, h) in lock(map).iter() {
                if h.at.elapsed() < LIVE && seen.insert(*node) {
                    out.push(h.summary.relayed());
                }
            }
        }
        out.sort_by_key(|s| s.node);
        out
    }

    /// Whether machine `node` was heard from lately: by a session of this machine, or relayed
    /// by one (its sender has a session with it).
    pub fn sighted(&self, node: &NodeId) -> bool {
        [&self.peers, &self.clients].iter().any(|map| {
            lock(map).iter().any(|(n, h)| {
                h.at.elapsed() < LIVE && (n == node || h.relayed.iter().any(|s| s.node == *node))
            })
        })
    }

    /// The name of the machine with node `node`, as the sessions know it.
    pub fn name_of(&self, node: &NodeId) -> Option<String> {
        for map in [&self.peers, &self.clients] {
            if let Some(h) = lock(map).get(node) {
                return Some(h.name.clone());
            }
        }
        None
    }

    /// The build peer `node` says it runs, in a summary heard after `since`.
    pub fn build_of(&self, node: &NodeId, since: Instant) -> Option<String> {
        lock(&self.peers)
            .get(node)
            .filter(|h| h.at > since)
            .map(|h| h.summary.build.clone())
    }

    /// Register a job served for machine `machine` (`machine:folder` origin) on `stream`, for
    /// platform `target`.
    pub fn served(
        self: &Arc<Self>,
        krate: &str,
        target: String,
        origin: String,
        stream: UnixStream,
    ) -> ServedGuard {
        let mut s = lock(&self.served);
        s.next += 1;
        let id = s.next;
        let machine = origin.split(':').next().unwrap_or("?").to_string();
        let day = crate::daemon::daily::local_day_now();
        // Only today's usage is shown: other days' go.
        s.usage.retain(|_, u| u.0 == day);
        let u = s.usage.entry(machine).or_insert((day, 0, 0));
        u.1 += 1;
        s.jobs.insert(
            id,
            ServedJob {
                krate: krate.to_string(),
                target,
                origin,
                started: Instant::now(),
                stream,
                end: None,
            },
        );
        ServedGuard {
            farm: self.clone(),
            id,
        }
    }

    /// End served job `id`: its machine reruns it locally. `false` if there is none.
    pub fn cancel(&self, id: u64) -> bool {
        match lock(&self.served).jobs.get_mut(&id) {
            Some(j) => {
                j.end.get_or_insert(JobEnd::Cancelled);
                crate::sys::net::end(&j.stream);
                true
            }
            None => false,
        }
    }

    /// Record an upgrade's progress for target `name`.
    pub fn upgrade_progress(&self, name: &str, text: Option<String>) {
        let mut u = lock(&self.upgrades);
        match text {
            Some(t) => {
                u.insert(name.to_string(), (t, None));
            }
            None => {
                u.remove(name);
            }
        }
    }

    /// Start showing an upgrade of `name` (`text`), unless one is under way already: `false` then.
    pub fn upgrade_begin(&self, name: &str, text: String) -> bool {
        let mut u = lock(&self.upgrades);
        if u.get(name).is_some_and(|(_, end)| end.is_none()) {
            return false;
        }
        u.insert(name.to_string(), (text, None));
        true
    }

    /// An upgrade of `name` ended: its row says `upgraded` for [`UPGRADED_SHOWN`], or why it
    /// failed for [`UPGRADE_SHOWN`].
    pub fn upgrade_done(&self, name: &str, res: Result<String, String>) {
        let (t, shown) = match res {
            Ok(_) => ("upgraded".to_string(), UPGRADED_SHOWN),
            Err(e) => (format!("{UPGRADE_FAILED}: {e}"), UPGRADE_SHOWN),
        };
        lock(&self.upgrades).insert(name.to_string(), (t, Some(Instant::now() + shown)));
    }

    /// Forget, at `now`, why the last upgrade of `name` failed: it is connected on this build.
    /// The reason is shown as long as a success is first ([`UPGRADED_SHOWN`]). Whether it went.
    fn upgrade_settled(&self, name: &str, now: Instant) -> bool {
        let mut u = lock(&self.upgrades);
        let early = UPGRADE_SHOWN.saturating_sub(UPGRADED_SHOWN);
        let settled = u.get(name).is_some_and(|(text, end)| {
            text.starts_with(UPGRADE_FAILED) && end.is_some_and(|t| t <= now + early)
        });
        if settled {
            u.remove(name);
        }
        settled
    }

    /// The upgrades to show: under way, or ended and still shown.
    pub fn upgrades(&self) -> HashMap<String, String> {
        let mut u = lock(&self.upgrades);
        let now = Instant::now();
        u.retain(|_, (_, until)| until.is_none_or(|t| now < t));
        u.iter().map(|(k, (t, _))| (k.clone(), t.clone())).collect()
    }

    /// This machine's details (its own jobs, the jobs it serves with their origin, its
    /// builds, usage by origin, its peer sessions).
    pub fn details(&self, state: &State) -> super::Details {
        let me = super::host_name(&state.opts.hooks);
        let now = Instant::now();
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let host = host_triple(state);
        let or_host = |t: &Option<String>| super::scrub(t.as_ref().unwrap_or(&host));
        let mut jobs = Vec::new();
        let mut builds: HashMap<u32, super::BuildRow> = HashMap::new();
        let (board, ended) = state.conns.board_and_ended();
        let on_memory = (state.admission.queued().iter())
            .any(|t| matches!(t.waiting_on, crate::daemon::slots::WaitOn::Memory { .. }));
        for (id, wait) in board {
            let origin = super::origin(&me, &id.dir.to_string_lossy());
            let st = match &wait {
                None => "running".to_string(),
                Some((w, _)) => match w() {
                    Some(crate::notice::WaitState::Following { leader_dir, .. }) => {
                        format!(
                            "following {}",
                            super::origin("", &leader_dir.to_string_lossy())
                                .trim_start_matches(':')
                        )
                    }
                    Some(crate::notice::WaitState::Remote { peer, .. }) => format!("remote {peer}"),
                    w => {
                        let here = held_here(w.as_ref(), on_memory);
                        match &id.kept {
                            Some(k) => format!("{here}{}{}", super::NOT_SENT, k.word),
                            None => here,
                        }
                    }
                },
            };
            let b = builds
                .entry(id.cargo_pid)
                .or_insert_with(|| super::BuildRow {
                    origin: origin.clone(),
                    dir: super::scrub(&super::progress::dir_text(&id.target_dir)),
                    ..super::BuildRow::default()
                });
            match st.split(' ').next() {
                Some("running") => b.running += 1,
                Some("remote") => b.remote += 1,
                _ => b.queued += 1,
            }
            jobs.push(super::JobRow {
                id: 0,
                krate: id.krate.clone(),
                target: or_host(&id.target),
                origin,
                runs_on: me.clone(),
                state: super::scrub(&st),
                elapsed_ms: ms(now.saturating_duration_since(id.since)),
                ended: None,
                cancellable: false,
            });
        }
        for e in ended {
            let end = e.end.unwrap_or(JobEnd::Gone);
            jobs.push(super::JobRow {
                id: 0,
                krate: e.id.krate.clone(),
                target: or_host(&e.id.target),
                origin: super::origin(&me, &e.id.dir.to_string_lossy()),
                runs_on: me.clone(),
                state: super::scrub(&end.word()),
                elapsed_ms: ms(e.at.saturating_duration_since(e.id.since)),
                ended: Some(Ended {
                    end,
                    ago_ms: ms(now.saturating_duration_since(e.at)),
                }),
                cancellable: false,
            });
        }
        // Compiles outside mmrc: rustc no mmrc ran, as a process list shows them.
        for c in state.unmanaged.running() {
            jobs.push(super::JobRow {
                id: 0,
                target: or_host(&c.target),
                krate: c.krate,
                origin: super::origin(&me, &c.dir.to_string_lossy()),
                runs_on: me.clone(),
                state: OUTSIDE.into(),
                elapsed_ms: ms(now.saturating_duration_since(c.since)),
                ended: None,
                cancellable: false,
            });
        }
        for (pid, b) in builds.iter_mut() {
            if let Some(p) = self.progress.shown(*pid) {
                let active = b.running + b.queued + b.remote;
                b.done = p.seen.saturating_sub(active);
                b.percent = p.percent;
                b.elapsed_ms = p.elapsed_ms;
                b.command = super::scrub(&p.command);
                b.targets = p.targets.iter().map(|t| super::scrub(t)).collect();
            }
            if b.targets.is_empty() {
                b.targets.push(host.clone());
            }
        }
        // Cargos that wait for another's build dir have no unit yet.
        let at_lock = state.unmanaged.at_lock();
        let seen = |pid| self.progress.shown(pid).is_some();
        for c in crate::daemon::dirlock::waiting(&at_lock, seen) {
            let mut targets = crate::args::targets_of(&c.args);
            if targets.is_empty() {
                targets.push(host.clone());
            }
            builds.insert(
                c.pid,
                super::BuildRow {
                    origin: super::origin(&me, &c.dir.to_string_lossy()),
                    command: super::scrub(&super::progress::command_text(&c.args)),
                    dir: super::scrub(&super::progress::dir_text(&c.target)),
                    targets: targets.iter().map(|t| super::scrub(t)).collect(),
                    waits: true,
                    elapsed_ms: ms(now.saturating_duration_since(c.since)),
                    ..super::BuildRow::default()
                },
            );
        }
        let mut served = lock(&self.served);
        served.prune(now);
        for (id, j) in &served.jobs {
            jobs.push(super::JobRow {
                id: *id,
                krate: j.krate.clone(),
                target: j.target.clone(),
                origin: j.origin.clone(),
                runs_on: me.clone(),
                state: "served".into(),
                elapsed_ms: ms(now.saturating_duration_since(j.started)),
                ended: None,
                cancellable: true,
            });
        }
        for e in &served.ended {
            jobs.push(super::JobRow {
                id: 0,
                krate: e.krate.clone(),
                target: e.target.clone(),
                origin: e.origin.clone(),
                runs_on: me.clone(),
                state: e.end.word(),
                elapsed_ms: ms(e.took),
                ended: Some(Ended {
                    end: e.end.clone(),
                    ago_ms: ms(now.saturating_duration_since(e.at)),
                }),
                cancellable: false,
            });
        }
        let day = crate::daemon::daily::local_day_now();
        let mut usage: HashMap<String, super::UsageRow> = served
            .usage
            .iter()
            .filter(|(_, u)| u.0 == day)
            .map(|(m, u)| {
                (
                    m.clone(),
                    super::UsageRow {
                        machine: m.clone(),
                        jobs_received: u.1,
                        busy_ms: u.2,
                        ..super::UsageRow::default()
                    },
                )
            })
            .collect();
        drop(served);
        let mut network = Vec::new();
        for p in state.peers.status() {
            let u = usage
                .entry(p.host.clone())
                .or_insert_with(|| super::UsageRow {
                    machine: p.host.clone(),
                    ..super::UsageRow::default()
                });
            u.jobs_sent = p.compiles;
            u.bytes_sent = p.bytes_sent;
            u.bytes_received = p.bytes_received;
            network.push(super::NetRow {
                machine: p.host.clone(),
                state: super::scrub(first_line(&p.state)),
                load_age_ms: p.load_age_ms,
                session_drops: p.session_losses,
                bytes_sent: p.bytes_sent,
                bytes_received: p.bytes_received,
                plain_sent: p.plain_sent,
                plain_received: p.plain_received,
                level: p.level,
                compiles: p.compiles,
                fallbacks: p.fallbacks,
            });
        }
        sort_jobs(&mut jobs);
        let mut builds: Vec<_> = builds.into_values().collect();
        // One checkout's together, in it one build dir's, those that wait for it last.
        builds.sort_by(|a, b| {
            (&a.origin, &a.dir, a.waits, &a.command)
                .cmp(&(&b.origin, &b.dir, b.waits, &b.command))
                .then(b.elapsed_ms.cmp(&a.elapsed_ms))
        });
        let mut usage: Vec<_> = usage.into_values().collect();
        usage.sort_by(|a, b| a.machine.cmp(&b.machine));
        super::Details {
            jobs,
            builds,
            usage,
            network,
        }
    }

    /// The farm this daemon's viewer sees.
    pub fn view(&self, state: &State) -> FarmView {
        let mut me = self.me(state);
        // What keeps the others from reaching it: they would never hear of it.
        for mut p in crate::daemon::control::farm_problems(state) {
            p.text = super::scrub(&p.text);
            me.problems.push(p);
        }
        let me_name = me.host.clone();
        let mut rows: Vec<Row> = Vec::new();
        let mut seen: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        seen.insert(me.node);
        let upgrades = self.upgrades();
        rows.push(Row {
            name: me_name.clone(),
            link: Link::Me,
            route: None,
            rtt_us: None,
            state: state_word(&me),
            manageable: true,
            age_ms: Some(0),
            history: self.history_of(&me.node),
            summary: me,
            costs: None,
        });
        // Members linked to: a live summary, else a stub from the peer's status. A stub of a
        // member that is merely unreachable gives way to a relayed summary of it.
        let statuses = state.peers.status();
        let nodes: HashMap<String, NodeId> = state
            .membership
            .peers()
            .into_iter()
            .map(|p| (p.host, crate::net::identity::node_of(&p.key)))
            .collect();
        let peers = lock(&self.peers);
        let mut relays: Vec<(String, Vec<Summary>)> = Vec::new();
        let mut unreachable: Vec<Row> = Vec::new();
        for ps in &statuses {
            let heard = heard_for(&peers, ps);
            let live = ps.state == "connected";
            match heard {
                Some(h) if live || h.at.elapsed() < LIVE => {
                    if !seen.insert(h.summary.node) {
                        continue;
                    }
                    relays.push((ps.host.clone(), h.relayed.clone()));
                    let mut st = state_word(&h.summary);
                    let over_vpn =
                        ps.connection.ends_with(", vpn)") || ps.connection.contains(", vpn: ");
                    if live && over_vpn {
                        st.push_str(" (vpn)");
                    }
                    if h.at.elapsed() >= LIVE {
                        st = format!("lost {}", super::ago(h.at.elapsed().as_secs()));
                    }
                    let settled = live
                        && h.summary.build == crate::build()
                        && self.upgrade_settled(&ps.host, Instant::now());
                    if let Some(u) = upgrades.get(&ps.host).filter(|_| !settled) {
                        st = u.clone();
                    }
                    rows.push(Row {
                        name: ps.host.clone(),
                        link: Link::Peer,
                        route: ps.link.clone(),
                        rtt_us: ps.rtt_us.filter(|_| live),
                        state: st,
                        manageable: h.summary.remote_admin,
                        age_ms: Some(ms(h.at.elapsed())),
                        history: self.history_of(&h.summary.node),
                        summary: h.summary.clone(),
                        costs: Some(ps.costs.clone()),
                    });
                }
                _ => {
                    let mut r = stub_row(ps, heard, &upgrades);
                    if r.summary.node == NodeId::default()
                        && let Some(n) = nodes.get(&ps.host)
                    {
                        r.summary.node = *n;
                    }
                    let protocol = r
                        .summary
                        .problems
                        .iter()
                        .any(|p| p.code.ends_with("_protocol"));
                    if heard.is_none() && !protocol {
                        unreachable.push(r);
                        continue;
                    }
                    seen.insert(r.summary.node);
                    rows.push(r);
                }
            }
        }
        drop(peers);
        // Clients: machines with a session to this one.
        let mut clients = lock(&self.clients);
        clients.retain(|_, h| h.at.elapsed() < CLIENT_GONE);
        let mut cl: Vec<&Heard> = clients.values().collect();
        cl.sort_by(|a, b| a.name.cmp(&b.name));
        for h in cl {
            if !seen.insert(h.summary.node) {
                continue;
            }
            relays.push((h.name.clone(), h.relayed.clone()));
            let mut st = state_word(&h.summary);
            if h.at.elapsed() >= LIVE {
                st = format!("lost {}", super::ago(h.at.elapsed().as_secs()));
            }
            rows.push(Row {
                name: h.name.clone(),
                link: Link::Client,
                route: None,
                rtt_us: None,
                state: st,
                manageable: false,
                age_ms: Some(ms(h.at.elapsed())),
                history: self.history_of(&h.summary.node),
                summary: h.summary.clone(),
                costs: None,
            });
        }
        drop(clients);
        // One hop further: deduplicated, the first relay wins (sorted by relay name).
        relays.sort_by(|a, b| a.0.cmp(&b.0));
        for (via, list) in relays {
            for s in list {
                if !seen.insert(s.node) {
                    continue;
                }
                rows.push(Row {
                    name: s.host.clone(),
                    link: Link::Via(via.clone()),
                    route: None,
                    rtt_us: None,
                    state: format!("via {via}"),
                    manageable: false,
                    age_ms: None,
                    history: self.history_of(&s.node),
                    summary: s,
                    costs: None,
                });
            }
        }
        for r in unreachable {
            if seen.insert(r.summary.node) {
                rows.push(r);
            }
        }
        unique_names(&mut rows);
        version_problems(&mut rows);
        crate::buildtools::notices(&|| crate::offload::Notes::load(&state.paths.dir), &mut rows);
        FarmView { me: me_name, rows }
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The jobs' order: oldest first, so a new one comes in at the bottom and the others keep their
/// place (a job keeps its start when it ends); a tie by origin, crate and id.
pub fn sort_jobs(jobs: &mut [super::JobRow]) {
    jobs.sort_by(|a, b| {
        b.started_ago_ms()
            .cmp(&a.started_ago_ms())
            .then_with(|| (&a.origin, &a.krate, a.id).cmp(&(&b.origin, &b.krate, b.id)))
    });
}

/// The address of a peer's link, from its status's `connection` (`up (<address>, <route>)`).
fn link_addr(connection: &str) -> Option<std::net::IpAddr> {
    let a = connection.strip_prefix("up (")?.split([',', ')']).next()?;
    a.parse::<std::net::SocketAddr>()
        .map(|s| s.ip())
        .ok()
        .or_else(|| a.parse().ok())
}

/// A summary's state word: `up`, `serve off`, `send off`, `serve+send off`.
fn state_word(s: &Summary) -> String {
    if s.serve.held {
        return match s.serve.until {
            Some(t) => format!("not taking work until {}", super::view::clock(t)),
            None => "not taking work".into(),
        };
    }
    match (s.serve.on, s.send.on) {
        (true, true) => "up".into(),
        (false, true) => "serve off".into(),
        (true, false) => "send off".into(),
        (false, false) => "serve+send off".into(),
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("")
}

fn origin_word(o: &crate::toolchain::ToolchainOrigin) -> &'static str {
    match o {
        crate::toolchain::ToolchainOrigin::Homebrew { .. } => "homebrew",
        crate::toolchain::ToolchainOrigin::Rustup { .. } => "rustup",
        crate::toolchain::ToolchainOrigin::Other => "other",
    }
}

/// A node id from its hex (status's form).
pub fn node_of_hex(h: &str) -> Option<NodeId> {
    if h.len() != 32 {
        return None;
    }
    let mut n = [0u8; 16];
    for (i, b) in n.iter_mut().enumerate() {
        *b = u8::from_str_radix(h.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(n)
}

/// Give every row a name of its own (host names repeat, `ubuntu`, `localhost`, or a
/// client named as the viewer). The first row of a name keeps it (this machine, then its
/// peers, which go by their names in the farm); a later one gets its node id's
/// first hex digits, `ubuntu~3fa2`, so selections, requests and metrics never mix machines.
pub fn unique_names(rows: &mut [Row]) {
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (i, r) in rows.iter_mut().enumerate() {
        if taken.insert(r.name.clone()) {
            continue;
        }
        let hex: String = r.summary.node.iter().map(|b| format!("{b:02x}")).collect();
        let name = (2..=hex.len())
            .step_by(2)
            .map(|n| format!("{}~{}", r.name, &hex[..n]))
            .chain(std::iter::once(format!("{}~{i}", r.name)))
            .find(|n| !taken.contains(n))
            .unwrap_or_else(|| format!("{}~{i}", r.name));
        r.name = name.clone();
        taken.insert(name);
    }
}

/// A mmrc version older than the farm's newest is a problem on its row, with the fix
/// (the newest is the target, never the most common, so a newer machine is never
/// told to change and a tie still names the older one).
pub fn version_problems(rows: &mut [Row]) {
    let counted = |r: &Row| !r.summary.version.is_empty() && r.link != Link::Stub;
    let Some(newest) = rows
        .iter()
        .filter(|r| counted(r))
        .map(|r| r.summary.version.clone())
        .max_by(|a, b| super::upgrade::compare(a, b))
    else {
        return;
    };
    for r in rows.iter_mut() {
        if counted(r)
            && super::upgrade::compare(&r.summary.version, &newest) == std::cmp::Ordering::Less
        {
            r.summary.problems.push(Problem {
                code: "version".into(),
                text: format!("mmrc {}, newest {newest}", r.summary.version),
                fix: match r.link {
                    Link::Me => "upgrade mmrc on this machine (cargo install --locked mmrc)".into(),
                    Link::Peer if r.manageable => format!("mmrc farm upgrade {}", code_in(&r.name)),
                    _ => "cargo install --locked mmrc, on that machine".into(),
                },
            });
        }
    }
}

/// The summary as the relay's digest sees it: no uptime, estimates, savings or ages, CPU to 10
/// points, memory, swap and disk to GiB.
fn steady(s: &Summary) -> Summary {
    let gib = |b: Option<u64>| b.map(|b| b >> 30);
    Summary {
        uptime_secs: 0,
        estimates: None,
        cpu: s.cpu.map(|c| c / 10),
        cpu_mmrc: s.cpu_mmrc.map(|c| c / 10),
        gpu: s.gpu.map(|c| c / 10),
        mem_used: gib(s.mem_used),
        swap_used: gib(s.swap_used),
        disk_free: gib(s.disk_free),
        cache_bytes: s.cache_bytes >> 30,
        saved_hits_secs: 0,
        saved_remote_secs: 0,
        saved_today_secs: 0,
        saved_total_secs: 0,
        serve: ageless(&s.serve),
        send: ageless(&s.send),
        storage: s.storage.map(|u| crate::protocol::FolderUsage {
            budget: u.budget >> 30,
            store: u.store >> 30,
            store_cap: u.store_cap.map(|c| c >> 30),
            pools: u.pools >> 30,
            build: u.build >> 30,
            outside: u.outside >> 30,
            measured_unix_ms: 0,
            ..u
        }),
        ..s.clone()
    }
}

/// `s` without how long ago it was set.
fn ageless(s: &super::Switch) -> super::Switch {
    super::Switch {
        ago_secs: None,
        ..s.clone()
    }
}

/// The summary configured peer `ps` reported: by its node when its status knows it (a
/// reinstalled machine under the same name is another node), else by name.
fn heard_for<'a>(peers: &'a HashMap<NodeId, Heard>, ps: &PeerStatus) -> Option<&'a Heard> {
    match ps.node.as_deref().and_then(node_of_hex) {
        Some(n) => peers.get(&n),
        None => peers.values().find(|h| h.name == ps.host),
    }
}

/// The problems this machine (named `me`) and its configured peers make (one per kind however
/// many peers, so the summary every `Load` and `Alive` carries stays small). A toolchain of
/// this machine's that no peer can install is this machine's problem, once per toolchain,
/// whichever peers found it. A peer refused for its protocol is no unreachable one (its stub
/// says so).
fn peer_problems(me: &str, statuses: &[PeerStatus]) -> Vec<Problem> {
    let settled = ["ready", "checking", "syncing", "not checked yet"];
    let toolchain: Vec<&PeerStatus> = statuses
        .iter()
        .filter(|ps| {
            ps.state == "connected"
                && ps.local_only.is_none()
                && !settled.iter().any(|w| ps.toolchain.starts_with(w))
        })
        .collect();
    let down: Vec<&PeerStatus> = statuses
        .iter()
        .filter(|ps| ps.state != "connected" && ps.refused.is_none())
        .collect();
    let mut local: Vec<&crate::toolchain::LocalOnly> = Vec::new();
    for l in statuses.iter().filter_map(|ps| ps.local_only.as_ref()) {
        if !local.contains(&l) {
            local.push(l);
        }
    }
    local
        .into_iter()
        .map(|l| Problem {
            code: "local_toolchain".into(),
            text: l.text(me),
            fix: l.fix(me),
        })
        .chain(
            [
                grouped(
                    "toolchain",
                    "lack the toolchain",
                    &toolchain,
                    |ps| &ps.toolchain,
                    "mmrc doctor (says why for each machine)",
                ),
                grouped(
                    UNREACHABLE,
                    "unreachable",
                    &down,
                    |ps| &ps.state,
                    "mmrc doctor",
                ),
            ]
            .into_iter()
            .flatten(),
        )
        .collect()
}

/// The code of the problem that says which peers a machine can't reach.
pub const UNREACHABLE: &str = "unreachable";

/// How many machines the unreachable problems among `problems` are about, each counted once.
pub fn unreachable<'a>(problems: impl Iterator<Item = &'a Problem>) -> usize {
    let mut names: std::collections::BTreeSet<&str> = Default::default();
    let mut most = 0;
    for p in problems.filter(|p| p.code == UNREACHABLE) {
        // As [`grouped`] words them: `peer a: why`, or `3 peers unreachable: a, b, …`.
        let (head, rest) = p.text.split_once(": ").unwrap_or((&p.text, ""));
        if let Some(one) = head.strip_prefix("peer ") {
            names.insert(one);
        } else {
            names.extend(rest.split(", ").filter(|n| *n != "…"));
            let n = head.split(' ').next().and_then(|n| n.parse().ok());
            most = most.max(n.unwrap_or(1));
        }
    }
    names.len().max(most)
}

/// One problem `code` for the peers in `list`: one peer's own reason (`why`), or how many
/// are `kind` with the first [`PEERS_NAMED`] names.
fn grouped(
    code: &str,
    kind: &str,
    list: &[&PeerStatus],
    why: impl Fn(&PeerStatus) -> &String,
    fix: &str,
) -> Option<Problem> {
    let text = match list {
        [] => return None,
        [ps] => format!("peer {}: {}", ps.host, first_line(why(ps))),
        _ => {
            let mut names: Vec<&str> = list
                .iter()
                .take(PEERS_NAMED)
                .map(|p| p.host.as_str())
                .collect();
            if list.len() > PEERS_NAMED {
                names.push("…");
            }
            format!("{} peers {kind}: {}", list.len(), names.join(", "))
        }
    };
    Some(Problem {
        code: code.into(),
        text,
        fix: fix.into(),
    })
}

/// The row of configured peer `ps` with no live summary: down (with how long ago it was
/// `heard` from), or refused at the hello for its protocol, structured. An older peer, or
/// another build of the same age, is told to be upgraded from here, a newer one never (this
/// machine is older). A peer with no session can still be upgraded (an exchange of its own),
/// unless it is newer or last said `remote_admin = false`. Its texts are scrubbed.
fn stub_row(ps: &PeerStatus, heard: Option<&Heard>, upgrades: &HashMap<String, String>) -> Row {
    let older = ps.refused == Some(crate::protocol::Age::Older);
    let newer = ps.refused == Some(crate::protocol::Age::Newer);
    let same = ps.refused == Some(crate::protocol::Age::Same);
    let mut s = Summary {
        host: ps.host.clone(),
        version: ps.build.clone().unwrap_or_default(),
        ..Summary::default()
    };
    let why = super::scrub(first_line(&ps.state));
    let mut text = why.clone();
    if older && why.contains(crate::remote::peers::UPGRADING) {
        // It goes by itself: nothing to be done, so no problem.
        text = "upgrading".into();
    } else if older {
        s.problems.push(Problem {
            code: "old_protocol".into(),
            text: why.clone(),
            fix: format!("mmrc farm upgrade {}", code_in(&ps.host)),
        });
        text = "older mmrc".into();
    } else if newer {
        s.problems.push(Problem {
            code: "new_protocol".into(),
            text: format!("{why}: its mmrc is newer than this machine's"),
            fix: "upgrade mmrc on this machine (cargo install --locked mmrc)".into(),
        });
        text = "newer mmrc".into();
    } else if same {
        s.problems.push(Problem {
            code: "other_build".into(),
            text: why.clone(),
            fix: format!("mmrc farm upgrade {}", code_in(&ps.host)),
        });
        text = "other mmrc".into();
    } else if let Some(h) = heard {
        text = format!("lost {}: {text}", super::ago(h.at.elapsed().as_secs()));
    }
    if let Some(u) = upgrades.get(&ps.host) {
        text = u.clone();
    }
    if let Some(n) = ps.node.as_deref().and_then(node_of_hex) {
        s.node = n;
    }
    Row {
        name: ps.host.clone(),
        link: Link::Stub,
        route: ps.link.clone(),
        rtt_us: None,
        state: text,
        manageable: !newer && heard.is_none_or(|h| h.summary.remote_admin),
        age_ms: None,
        history: Vec::new(),
        summary: s,
        costs: Some(ps.costs.clone()),
    }
}

/// What holds a unit waiting here as `wait` says: memory, if that holds the head of the queue
/// (`on_memory`), as every unit behind it waits for the same; else its place in the queue.
fn held_here(wait: Option<&crate::notice::WaitState>, on_memory: bool) -> String {
    use crate::notice::WaitState;
    match wait {
        Some(WaitState::Memory { .. }) => super::WAITS_FOR_MEMORY.into(),
        Some(WaitState::DriveFull { .. }) => super::WAITS_FOR_SPACE.into(),
        // `None`: the queue was busy when asked.
        None | Some(WaitState::Queued { .. }) if on_memory => super::WAITS_FOR_MEMORY.into(),
        Some(WaitState::Queued { position, of, .. }) => format!("queued {position} of {of}"),
        _ => "queued".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine is sighted when a live session reports it, or relays it.
    #[test]
    fn machines_are_sighted_directly_or_through_a_relay() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        let s = |n: u8| Summary {
            node: [n; 16],
            ..Summary::default()
        };
        assert!(!f.sighted(&[1; 16]));
        f.heard_peer("one", s(1), Some(vec![s(2)]));
        f.heard_client(s(3), None);
        assert!(f.sighted(&[1; 16]) && f.sighted(&[2; 16]) && f.sighted(&[3; 16]));
        assert!(!f.sighted(&[4; 16]));
    }

    /// A waiting unit says what holds it here: its place while slots are short; memory, for the
    /// head and for all behind it, while memory holds the queue.
    #[test]
    fn a_waiting_unit_says_what_holds_it_here() {
        use crate::notice::WaitState;
        let third = WaitState::Queued {
            position: 3,
            of: 25,
            eta_secs: None,
            busy: 16,
            total: 32,
            builds: 2,
        };
        let head = WaitState::Memory {
            need_mb: 1536,
            headroom_mb: 900,
        };
        assert_eq!(held_here(Some(&third), false), "queued 3 of 25");
        assert_eq!(held_here(None, false), "queued");
        for w in [Some(&head), Some(&third), None] {
            assert_eq!(held_here(w, true), "waiting for memory");
        }
        let job = |state: &str| super::super::JobRow {
            state: state.into(),
            ..Default::default()
        };
        let j = job("waiting for memory; not sent: other platform");
        assert_eq!(j.state_here(), "waiting for memory");
        assert_eq!(j.not_sent(), Some("other platform"));
        assert!(j.waits_here());
        // As older daemons say it.
        let j = job("queued: other platform");
        assert_eq!(
            (j.state_here(), j.not_sent()),
            ("queued", Some("other platform"))
        );
        let j = job("following box:api");
        assert_eq!((j.state_here(), j.not_sent()), ("following box:api", None));
        assert!(!j.waits_here());
    }

    /// What keeps others from reaching this machine shows on its own row, and goes with its
    /// cause.
    #[test]
    fn this_machines_row_has_the_farm_problems() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let codes = || -> Vec<String> {
            (st.farm.view(&st).rows[0].summary.problems.iter())
                .map(|p| p.code.clone())
                .collect()
        };
        assert!(!codes().contains(&"farm_port".to_string()));
        *lock(&st.farm_listen_error) = Some("address in use".into());
        assert!(codes().contains(&"farm_port".to_string()), "{:?}", codes());
        *lock(&st.farm_listen_error) = None;
        assert!(!codes().contains(&"farm_port".to_string()));
    }

    /// A session never samples once the sampler thread runs (a drive held behind a macOS
    /// permission prompt blocks every call into it): before its first sample a `Load` says
    /// full with no summary, then carries what it published. Without the sampler, sampled.
    #[test]
    fn sessions_read_the_sampler_never_the_disk() {
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        let st = State::new(&paths, crate::config::Config::default(), opts);
        let farm = Farm::open(td.path());
        let (full, me) = farm.for_load(&st, || false);
        assert!(!full);
        assert!(me.is_some());
        farm.sampler_started();
        let (full, me) = farm.for_load(&st, || panic!("sampled in a session"));
        assert!(full);
        assert!(me.is_none());
        assert!(farm.summary_now(&st).is_none());
        farm.publish(false, summary(3, "here"));
        let (full, me) = farm.for_load(&st, || panic!("sampled in a session"));
        assert!(!full);
        assert_eq!(me.map(|m| m.host), Some("here".to_string()));
        assert_eq!(
            farm.summary_now(&st).map(|m| m.host),
            Some("here".to_string())
        );
    }

    fn summary(node: u8, host: &str) -> Summary {
        Summary {
            node: [node; 16],
            host: host.into(),
            version: "1.0.0".into(),
            ..Summary::default()
        }
    }

    /// Relayed summaries at most every 5 s, only when changed, never the
    /// receiver's own.
    #[test]
    fn relay_gate_sends_changes_at_most_every_5s() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        f.heard_peer("a", summary(1, "a"), None);
        f.heard_client(summary(2, "b"), None);
        let mut g = RelayGate::default();
        let first = g.next(&f, [2; 16]).unwrap();
        assert_eq!(first.len(), 1, "not b's own");
        assert_eq!(first[0].host, "a");
        assert_eq!(g.next(&f, [2; 16]), None, "not due");
        g.last = Some(Instant::now() - RELAY_EVERY);
        assert_eq!(g.next(&f, [2; 16]), None, "unchanged");
        f.heard_peer("c", summary(3, "c"), None);
        g.last = Some(Instant::now() - RELAY_EVERY);
        assert_eq!(g.next(&f, [2; 16]).unwrap().len(), 2);
    }

    /// What always moves on a machine in use is no news: a farm of 50 where only that changes
    /// relays nothing.
    #[test]
    fn a_busy_disk_and_the_clock_are_not_relayed() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        let at = |i: u8, t: u64| Summary {
            disk_free: Some((900 << 30) + (500 << 20) - t * 4096),
            cache_bytes: (40 << 30) + (500 << 20) + t * 8192,
            saved_hits_secs: t,
            saved_remote_secs: t,
            saved_today_secs: t,
            saved_total_secs: 9_000 + t,
            uptime_secs: t,
            serve: super::super::Switch {
                by: Some("desk".into()),
                ago_secs: Some(t),
                ..Default::default()
            },
            ..summary(i, &format!("node-{i}"))
        };
        let hear = |t| (1..50).for_each(|i| f.heard_peer(&format!("node-{i}"), at(i, t), None));
        let mut g = RelayGate::default();
        let mut sent = 0;
        for t in 0..60 {
            hear(t);
            g.last = Some(Instant::now() - RELAY_EVERY);
            let list = g.next(&f, [99; 16]);
            sent += list.map_or(0, |l| postcard::to_stdvec(&l).unwrap().len());
            if t == 0 {
                eprintln!("one relay of 49 machines: {sent} bytes");
                assert!(sent > 0);
                sent = 0;
            }
        }
        assert_eq!(sent, 0, "bytes relayed in 59 rounds");
    }

    fn vrow(name: &str, v: &str, link: Link) -> Row {
        Row {
            name: name.into(),
            route: None,
            rtt_us: None,
            manageable: !matches!(link, Link::Via(_)),
            link,
            state: "up".into(),
            age_ms: None,
            summary: Summary {
                version: v.into(),
                ..Summary::default()
            },
            history: vec![],
            costs: None,
        }
    }

    #[test]
    fn version_mismatch_names_the_odd_one() {
        let mut rows = vec![
            vrow("me", "1.0.0", Link::Me),
            vrow("a", "1.0.0", Link::Peer),
            vrow("old", "0.9.2", Link::Peer),
            vrow("relayed", "0.9.2", Link::Via("a".into())),
            vrow("x", "1.0.0", Link::Client),
        ];
        version_problems(&mut rows);
        assert!(rows[0].summary.problems.is_empty());
        assert_eq!(rows[2].summary.problems[0].text, "mmrc 0.9.2, newest 1.0.0");
        assert_eq!(rows[2].summary.problems[0].fix, "mmrc farm upgrade old");
        assert!(rows[3].summary.problems[0].fix.starts_with("cargo install"));
    }

    /// A machine is found by every name it is shown or known by, and an ambiguous one is not.
    #[test]
    fn a_machine_is_found_by_any_of_its_names() {
        let node = |a: u8, b: u8| {
            let mut n = [0x12; 16];
            (n[0], n[1]) = (a, b);
            n
        };
        let mk = |name: &str, host: &str, node, link| Row {
            summary: Summary {
                host: host.into(),
                node,
                ..Summary::default()
            },
            ..vrow(name, "1.0.0", link)
        };
        let v = FarmView {
            me: "desk".into(),
            rows: vec![
                mk("desk", "desk", node(1, 1), Link::Me),
                mk("Node-S", "Node-S", node(2, 2), Link::Peer),
                mk("runner (0a0b12)", "runner", node(10, 11), Link::Peer),
                mk("runner (0c0d12)", "runner", node(12, 13), Link::Peer),
                mk("Attic", "box", node(3, 3), Link::Peer),
            ],
        };
        for (said, at) in [
            ("local", 0),
            (".", 0),
            ("DESK", 0),
            ("010112", 0),
            ("node-s", 1),
            ("node-s.local", 1),
            ("020212", 1),
            ("runner (0a0b12)", 2),
            ("0A0B12", 2),
            ("0c0d12", 3),
            ("attic", 4),
            ("box", 4),
        ] {
            assert_eq!(v.find(said).unwrap().name, v.rows[at].name, "{said}");
        }
        let e = v.find("runner").unwrap_err();
        assert!(e.contains("runner (0a0b12), runner (0c0d12)"), "{e}");
        // One made its key to have another's code and took its name: more digits tell them apart.
        let mut twins = v.clone();
        twins.rows[3].name = "runner (0a0b12)".into();
        twins.rows[3].summary.node = [0x0a, 0x0b, 0x12, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9];
        let e = twins.find("0a0b12").unwrap_err();
        assert!(
            e.contains("(0a0b121212121212), runner (0a0b120909090909)"),
            "{e}"
        );
        assert_eq!(twins.find("0a0b120909090909").unwrap(), &twins.rows[3]);
        assert!(v.find("other").unwrap_err().contains("no machine other"));
        assert_eq!(code_in("runner (0a0b12)"), "0a0b12");
        assert_eq!(code_in("node-s"), "node-s");
    }

    /// The reference is the newest version (compared as versions, not text), and
    /// only older rows are told to upgrade: never a downgrade.
    #[test]
    fn version_problem_points_at_the_newest() {
        let row = |name: &str, v: &str| Row {
            name: name.into(),
            route: None,
            rtt_us: None,
            manageable: true,
            link: Link::Peer,
            state: "up".into(),
            age_ms: None,
            summary: Summary {
                version: v.into(),
                ..Summary::default()
            },
            history: vec![],
            costs: None,
        };
        let mut rows = vec![row("a", "1.0.0"), row("b", "1.0.1")];
        version_problems(&mut rows);
        assert_eq!(rows[0].summary.problems[0].text, "mmrc 1.0.0, newest 1.0.1");
        assert!(rows[1].summary.problems.is_empty(), "the newer one is fine");
        let mut rows = vec![row("a", "1.9.0"), row("b", "1.10.0"), row("c", "1.9.0")];
        version_problems(&mut rows);
        assert!(rows[1].summary.problems.is_empty());
        assert_eq!(rows[0].summary.problems[0].fix, "mmrc farm upgrade a");
        assert_eq!(rows[2].summary.problems.len(), 1);
    }

    fn status(host: &str, state: &str) -> PeerStatus {
        PeerStatus {
            host: host.into(),
            state: state.into(),
            ..PeerStatus::default()
        }
    }

    /// A stub is offered an upgrade only when the peer was refused for an
    /// OLDER protocol (a structured fact, not words in the state); a newer peer says to upgrade
    /// this machine, and an ssh error that mentions "protocol" is just unreachable.
    #[test]
    fn stub_rows_follow_the_refusal_direction() {
        use crate::remote::proto::PEER_PROTOCOL;
        let up = HashMap::new();
        let theirs = PEER_PROTOCOL - 1;
        let mut older = status(
            "old",
            &format!("incompatible: protocol {theirs} vs {PEER_PROTOCOL}: run mmrc setup"),
        );
        older.refused = Some(crate::protocol::Age::Older);
        let r = stub_row(&older, None, &up);
        assert!(r.manageable);
        assert_eq!(r.state, "older mmrc");
        assert_eq!(r.summary.problems[0].code, "old_protocol");
        assert_eq!(r.summary.problems[0].fix, "mmrc farm upgrade old");
        // While this machine upgrades it, that is all there is to say.
        let mut under_way = older.clone();
        under_way.state = "incompatible: mmrc b vs a: upgrading mmrc on old".into();
        let r = stub_row(&under_way, None, &up);
        assert_eq!(r.state, "upgrading");
        assert!(r.summary.problems.is_empty(), "{:?}", r.summary.problems);
        let theirs = PEER_PROTOCOL + 1;
        let mut newer = status(
            "new",
            &format!("incompatible: protocol {theirs} vs {PEER_PROTOCOL}: this machine's ..."),
        );
        newer.refused = Some(crate::protocol::Age::Newer);
        newer.build = Some("1.0.0".into());
        let r = stub_row(&newer, None, &up);
        assert!(!r.manageable, "never a downgrade");
        assert_eq!(r.summary.problems[0].code, "new_protocol");
        assert!(!r.summary.problems[0].fix.contains("farm upgrade"));
        assert!(r.state.contains("newer"), "{}", r.state);
        // Another build of the same age: neither upgrades the other by itself, so the row
        // says so and how to put this machine's mmrc there.
        let mut twin = status(
            "twin",
            "incompatible: mmrc b vs a: neither is newer: install the same mmrc on both",
        );
        twin.refused = Some(crate::protocol::Age::Same);
        let heard = Heard {
            at: Instant::now(),
            summary: Summary {
                remote_admin: true,
                ..Summary::default()
            },
            name: "twin".into(),
            relayed: Vec::new(),
        };
        for r in [
            stub_row(&twin, None, &up),
            stub_row(&twin, Some(&heard), &up),
        ] {
            assert!(r.manageable);
            assert_eq!(r.state, "other mmrc");
            assert_eq!(r.summary.problems.len(), 1, "{:?}", r.summary.problems);
            assert_eq!(r.summary.problems[0].code, "other_build");
            assert_eq!(r.summary.problems[0].fix, "mmrc farm upgrade twin");
        }
        let ssh = status(
            "ssh",
            "unreachable: kex_exchange_identification: Protocol mismatch.",
        );
        let r = stub_row(&ssh, None, &up);
        assert!(r.manageable, "a down peer can still be upgraded");
        assert!(r.summary.problems.is_empty(), "no protocol problem");
        assert!(r.state.starts_with("unreachable"), "{}", r.state);
        // The summary's problems: a protocol-refused peer is no unreachable one, an ssh error
        // naming a protocol is.
        let p = peer_problems("me", &[older, ssh]);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].code, "unreachable");
        assert!(p[0].text.starts_with("peer ssh:"), "{}", p[0].text);
    }

    /// Down peers make one problem however many there are, so the summary every
    /// `Load` and `Alive` carries stays small.
    #[test]
    fn many_down_peers_make_one_short_problem() {
        let long = format!("unreachable: {}", "x".repeat(400));
        let list: Vec<PeerStatus> = (0..25)
            .map(|i| status(&format!("box-{i:02}.local"), &long))
            .chain((0..25).map(|i| {
                let mut s = status(&format!("ok-{i:02}.local"), "connected");
                s.toolchain = "ready".into();
                s
            }))
            .collect();
        let p = peer_problems("me", &list);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0].code, "unreachable");
        assert!(
            p[0].text.starts_with("25 peers unreachable: box-00.local"),
            "{}",
            p[0].text
        );
        assert!(p[0].text.len() < 200, "{}", p[0].text);
        // One down peer keeps its reason.
        let p = peer_problems("me", &list[..1]);
        assert!(p[0].text.starts_with("peer box-00.local: unreachable: x"));
    }

    /// A toolchain of this machine's that no peer can install is one problem of this
    /// machine's, naming it, however many peers found it; the peers are not listed as lacking
    /// the toolchain, and another peer's own reason still is.
    #[test]
    fn local_only_toolchain_is_one_problem_naming_the_machine() {
        use crate::toolchain::LocalOnly;
        let brew = LocalOnly {
            what: "Homebrew rust 1.100.1".into(),
            release: "1.100.1".into(),
            homebrew: true,
        };
        let peer = |host: &str, l: Option<&LocalOnly>| {
            let mut s = status(host, "connected");
            s.toolchain = match l {
                Some(l) => format!("local only: this machine's {} cannot be installed", l.what),
                None => "ready".into(),
            };
            s.local_only = l.cloned();
            s
        };
        let list = [
            peer("a", Some(&brew)),
            peer("b", Some(&brew)),
            peer("c", Some(&brew)),
        ];
        let p = peer_problems("studio", &list);
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(p[0].code, "local_toolchain");
        assert_eq!(
            p[0].text,
            "studio builds with Homebrew rust 1.100.1, which other machines cannot install"
        );
        assert_eq!(
            p[0].fix,
            "run `mmrc setup` on studio to switch it to rustup's 1.100.1"
        );
        let mut lacking = status("d", "connected");
        lacking.toolchain = "rust 1.100.1 on d lacks rust-src: run rustup component add".into();
        let nix = LocalOnly {
            what: "nix's rust 1.99.0".into(),
            release: "1.99.0".into(),
            homebrew: false,
        };
        let p = peer_problems("studio", &[list[0].clone(), lacking, peer("e", Some(&nix))]);
        let codes: Vec<&str> = p.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(
            codes,
            ["local_toolchain", "local_toolchain", "toolchain"],
            "{p:?}"
        );
        assert!(
            p[1].text
                .contains("compiles its own work and still serves others")
        );
        assert!(
            p[1].fix
                .starts_with("on studio, install rustup with 1.99.0")
        );
        assert!(p[2].text.starts_with("peer d: "), "{}", p[2].text);
    }

    /// A relayed list that changed only in its moving figures (uptime, a point of
    /// CPU or memory) is not news: the 5 s relay sends nothing.
    #[test]
    fn relay_gate_ignores_moving_figures() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        let mut a = summary(1, "a");
        a.cpu = Some(40);
        a.mem_used = Some(10 << 30);
        f.heard_peer("a", a.clone(), None);
        let mut g = RelayGate::default();
        assert!(g.next(&f, [2; 16]).is_some());
        a.uptime_secs += 5;
        a.cpu = Some(42);
        a.mem_used = Some((10 << 30) + (1 << 20));
        f.heard_peer("a", a.clone(), None);
        g.last = None;
        assert_eq!(g.next(&f, [2; 16]), None, "only moving figures changed");
        a.cpu = Some(90);
        f.heard_peer("a", a, None);
        g.last = None;
        assert!(g.next(&f, [2; 16]).is_some(), "a real change");
    }

    /// A configured peer's row is found by its node; another node under the same
    /// name (a reinstall) replaces the old one, whose relays go with it.
    #[test]
    fn a_peer_whose_node_changed_shows_its_new_summary() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        f.heard_peer("box", summary(1, "box"), Some(vec![summary(9, "x")]));
        let mut new = summary(2, "box");
        new.version = "1.0.1".into();
        f.heard_peer("box", new, None);
        let peers = lock(&f.peers);
        assert_eq!(peers.len(), 1, "the old node is dropped");
        let mut ps = status("box", "connected");
        ps.node = Some([2u8; 16].iter().map(|b| format!("{b:02x}")).collect());
        assert_eq!(heard_for(&peers, &ps).unwrap().summary.version, "1.0.1");
        drop(peers);
        // By node first, by name only without one.
        let mut m = HashMap::new();
        for (n, v) in [(1u8, "old"), (2, "new")] {
            let mut s = summary(n, "box");
            s.version = v.into();
            m.insert(
                [n; 16],
                Heard {
                    summary: s,
                    at: Instant::now(),
                    name: "box".into(),
                    relayed: vec![],
                },
            );
        }
        assert_eq!(heard_for(&m, &ps).unwrap().summary.version, "new");
        ps.node = Some([1u8; 16].iter().map(|b| format!("{b:02x}")).collect());
        assert_eq!(heard_for(&m, &ps).unwrap().summary.version, "old");
        ps.node = Some([3u8; 16].iter().map(|b| format!("{b:02x}")).collect());
        assert!(heard_for(&m, &ps).is_none(), "a node not heard yet");
    }

    /// Gone clients, their relays, old history and other days' usage are dropped
    /// as new reports come, with no viewer.
    #[test]
    fn the_book_is_pruned_without_a_viewer() {
        let Some(long_ago) = Instant::now().checked_sub(HISTORY_KEPT + Duration::from_secs(1))
        else {
            return;
        };
        let td = tempfile::tempdir().unwrap();
        let f = Arc::new(Farm::open(td.path()));
        f.heard_client(summary(1, "ci-1"), Some(vec![summary(7, "far")]));
        lock(&f.clients).get_mut(&[1; 16]).unwrap().at = long_ago;
        for e in lock(&f.history).values_mut() {
            e.0 = Some(long_ago);
        }
        lock(&f.served).usage.insert(
            "yesterday".into(),
            (crate::daemon::daily::local_day_now() - 1, 3, 9),
        );
        f.heard_client(summary(2, "ci-2"), None);
        assert!(!lock(&f.clients).contains_key(&[1; 16]), "the gone client");
        let h = lock(&f.history);
        assert!(
            !h.contains_key(&[1; 16]) && !h.contains_key(&[7; 16]),
            "old history"
        );
        assert!(h.contains_key(&[2; 16]));
        drop(h);
        let (a, _b) = UnixStream::pair().unwrap();
        drop(f.served("core", "t".into(), "mac:core".into(), a));
        assert!(!lock(&f.served).usage.contains_key("yesterday"));
    }

    fn test_state(td: &std::path::Path) -> State {
        let paths = crate::config::Paths {
            dir: td.join("state"),
            socket: td.join("state/d.sock"),
            config_file: td.join("none.toml"),
        };
        let opts = crate::daemon::server::Options::for_paths(&paths);
        State::new(&paths, crate::config::Config::default(), opts)
    }

    /// A served job that ended stays in the details for [`JOB_SHOWN`] with its outcome and
    /// how long it took, then goes; a cancel's word stays over the exit that follows it.
    #[test]
    fn ended_served_jobs_stay_a_few_seconds() {
        let td = tempfile::tempdir().unwrap();
        let st = test_state(td.path());
        let f = Arc::new(Farm::open(td.path()));
        let (a, _a) = UnixStream::pair().unwrap();
        let (b, _b) = UnixStream::pair().unwrap();
        let ok = f.served("syn", "t".into(), "mac:core".into(), a);
        let cancelled = f.served("ring", "t".into(), "mac:core".into(), b);
        let ids: Vec<u64> = f.details(&st).jobs.iter().map(|j| j.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(
            f.details(&st)
                .jobs
                .iter()
                .all(|j| j.ended.is_none() && j.cancellable)
        );
        ok.ended(JobEnd::Done);
        drop(ok);
        assert!(f.cancel(ids.iter().copied().max().unwrap()));
        cancelled.ended(JobEnd::Failed);
        drop(cancelled);
        let d = f.details(&st);
        let word = |k: &str| {
            let j = d.jobs.iter().find(|j| j.krate == k).unwrap();
            assert!(!j.cancellable && j.id == 0, "{j:?}");
            (j.state.clone(), j.ended.as_ref().map(|e| e.end.clone()))
        };
        assert_eq!(word("syn"), ("done".into(), Some(JobEnd::Done)));
        assert_eq!(word("ring"), ("cancelled".into(), Some(JobEnd::Cancelled)));
        // Past the span: gone.
        for e in &mut lock(&f.served).ended {
            e.at = Instant::now().checked_sub(JOB_SHOWN).unwrap_or(e.at);
        }
        assert!(f.details(&st).jobs.is_empty());
    }

    /// Jobs come oldest first, an ended one by its start; the order holds a second later and
    /// a new job comes in at the bottom.
    #[test]
    fn jobs_are_oldest_first_and_stay_so() {
        let job = |k: &str, elapsed_ms: u64, ago: Option<u64>| super::super::JobRow {
            krate: k.into(),
            target: String::new(),
            elapsed_ms,
            ended: ago.map(|ago_ms| Ended {
                end: JobEnd::Done,
                ago_ms,
            }),
            ..Default::default()
        };
        let mut jobs = vec![
            job("b", 2000, None),
            job("a", 3000, Some(1500)),
            job("c", 100, None),
        ];
        sort_jobs(&mut jobs);
        let names = |j: &[super::super::JobRow]| -> Vec<String> {
            j.iter().map(|j| j.krate.clone()).collect()
        };
        assert_eq!(names(&jobs), ["a", "b", "c"]);
        for j in &mut jobs {
            match &mut j.ended {
                Some(e) => e.ago_ms += 1000,
                None => j.elapsed_ms += 1000,
            }
        }
        jobs.push(job("new", 0, None));
        sort_jobs(&mut jobs);
        assert_eq!(names(&jobs), ["a", "b", "c", "new"]);
    }

    /// The problems that count recent events say what happens now: compiles without the
    /// daemon show while some ran in the last ten minutes and go ten minutes after the last
    /// one; bytes copied between drives over the last hour, from 256 MiB.
    #[test]
    fn recent_problems_go_once_the_events_stop() {
        let t0 = Instant::now();
        let at = |m: u64| t0 + Duration::from_secs(m * 60);
        let mut r = Recent::default();
        let codes = |p: Vec<Problem>| -> Vec<String> { p.into_iter().map(|p| p.code).collect() };
        // Totals from before the daemon looked count as old.
        assert!(r.problems(at(0), 40, 5 << 30).is_empty());
        let p = r.problems(at(1), 43, 5 << 30);
        assert_eq!(
            p[0].text,
            "3 compiles ran without the daemon in the last 10 minutes"
        );
        assert_eq!(codes(r.problems(at(5), 43, 5 << 30)), ["fallbacks"]);
        assert_eq!(codes(r.problems(at(10), 43, 5 << 30)), ["fallbacks"]);
        assert!(r.problems(at(12), 43, 5 << 30).is_empty(), "fixed: gone");
        let p = r.problems(at(13), 44, (5 << 30) + (300 << 20));
        assert_eq!(codes(p.clone()), ["fallbacks", "cross_drive"]);
        assert_eq!(
            p[1].text,
            "300M copied between drives in the last hour instead of cloned"
        );
        assert_eq!(
            codes(r.problems(at(30), 44, (5 << 30) + (300 << 20))),
            ["cross_drive"]
        );
        assert!(r.problems(at(75), 44, (5 << 30) + (300 << 20)).is_empty());
    }

    #[test]
    fn a_peers_link_address_is_read_from_its_status() {
        assert_eq!(
            link_addr("up (192.168.1.5:47811, local network)"),
            Some("192.168.1.5".parse().unwrap())
        );
        assert_eq!(
            link_addr("up ([fd7a:115c:a1e0::7]:47811, vpn)"),
            Some("fd7a:115c:a1e0::7".parse().unwrap())
        );
        assert_eq!(
            link_addr("up (100.80.1.3:47811, vpn: Tailscale, relayed by DERP)"),
            Some("100.80.1.3".parse().unwrap())
        );
        assert_eq!(link_addr("down: refused"), None);
        assert_eq!(link_addr("up"), None);
    }

    /// One upgrade of a machine at a time.
    #[test]
    fn one_upgrade_per_machine_at_a_time() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        assert!(f.upgrade_begin("box", "upgrading".into()));
        assert!(!f.upgrade_begin("box", "upgrading".into()), "under way");
        assert!(f.upgrade_begin("other", "upgrading".into()));
        f.upgrade_done("box", Ok("upgraded".into()));
        assert!(
            f.upgrade_begin("box", "upgrading".into()),
            "the last one ended"
        );
    }

    /// A done upgrade's row says `upgraded`, not the long text, and a failed one its reason.
    #[test]
    fn an_ended_upgrade_says_it_briefly() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        f.upgrade_begin("box", "upgrading".into());
        f.upgrade_done(
            "box",
            Ok("upgraded box to 0123456789ab (copying this machine's binary)".into()),
        );
        assert_eq!(f.upgrades()["box"], "upgraded");
        f.upgrade_begin("bad", "upgrading".into());
        f.upgrade_done("bad", Err("no space".into()));
        assert_eq!(f.upgrades()["bad"], "upgrade failed: no space");
        assert!(UPGRADED_SHOWN < UPGRADE_SHOWN);
    }

    /// A failure goes before its time once the machine is connected on this build, shown for a
    /// minute all the same; an upgrade under way stays.
    #[test]
    fn a_failed_upgrade_goes_once_the_machine_runs_this_build() {
        let td = tempfile::tempdir().unwrap();
        let f = Farm::open(td.path());
        let later = || Instant::now() + UPGRADED_SHOWN;
        f.upgrade_begin("box", "upgrading".into());
        assert!(!f.upgrade_settled("box", later()));
        assert_eq!(f.upgrades()["box"], "upgrading");
        f.upgrade_done("box", Err("no space".into()));
        assert!(!f.upgrade_settled("box", Instant::now()));
        assert_eq!(f.upgrades()["box"], "upgrade failed: no space");
        assert!(f.upgrade_settled("box", later()));
        assert!(f.upgrades().is_empty());
    }

    /// Repeated host names get names of their own; the first (this machine)
    /// keeps its own.
    #[test]
    fn repeated_names_are_made_unique() {
        let mut rows = vec![
            vrow("ops", "1.0.0", Link::Me),
            vrow("ubuntu", "1.0.0", Link::Client),
            vrow("ubuntu", "1.0.0", Link::Via("hub".into())),
            vrow("ops", "1.0.0", Link::Client),
        ];
        rows[1].summary.node = [0x11; 16];
        rows[2].summary.node = [0x3f; 16];
        rows[3].summary.node = [0x3f; 16];
        unique_names(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["ops", "ubuntu", "ubuntu~3f", "ops~3f"]);
    }

    /// One machine each (a tie), or more machines on the older version: the newest
    /// is the target. The viewer just upgraded is never told to reinstall; the older peer gets
    /// the upgrade fix; `1.10.0` is newer than `1.9.0`.
    #[test]
    fn version_problems_target_the_newest() {
        let mut rows = vec![
            vrow("laptop", "1.1.0", Link::Me),
            vrow("peer", "1.0.0", Link::Peer),
        ];
        version_problems(&mut rows);
        assert!(rows[0].summary.problems.is_empty(), "{:?}", rows[0]);
        assert_eq!(rows[1].summary.problems[0].fix, "mmrc farm upgrade peer");
        let mut rows = vec![
            vrow("laptop", "1.9.0", Link::Me),
            vrow("a", "1.10.0", Link::Peer),
            vrow("b", "1.9.0", Link::Peer),
        ];
        version_problems(&mut rows);
        assert!(rows[1].summary.problems.is_empty());
        assert!(
            rows[0].summary.problems[0]
                .fix
                .starts_with("upgrade mmrc on this machine")
        );
        assert_eq!(rows[2].summary.problems[0].fix, "mmrc farm upgrade b");
    }

    #[test]
    fn node_hex_round_trips() {
        let n = [0xab; 16];
        let h: String = n.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(node_of_hex(&h), Some(n));
        assert_eq!(node_of_hex("zz"), None);
    }
}
