//! The serving side of a peer connection: a client daemon's session, over the farm's TLS, that
//! opened with the byte hello on the peer channel and then `ClientMsg::Peer(hello)`.

use crate::Digest;
use crate::daemon::conn::{Beat, Out};
use crate::daemon::flight::{FlightLease, Outcome, Role};
use crate::daemon::hooks::HookPoint;
use crate::daemon::listen::Arrival;
use crate::daemon::slots::Admission;
use crate::daemon::state::State;
use crate::depinfo::DepInfo;
use crate::key::Srcs;
use crate::net::identity::PublicKey;
use crate::protocol::read_frame_bounded;
use crate::remote::basis::StoreBases;
use crate::remote::detach::Pulls;
use crate::remote::peers::{JITTER_SAMPLES, Owner, effective_stale};
use crate::remote::proto::{
    JoinRole, Load, NodeId, PEER_PROTOCOL, PeerHello, PeerMsg, PeerReply, Purpose, Refusal,
    ToolchainInfo, Welcome, Wire,
};
use crate::remote::xfer::{self, Encoding};
use crate::store::{Entry, Store};
use crate::sys::net::UnixStream;
use crate::toolchain::{Toolchain, ToolchainCache, ToolchainId, ToolchainOrigin};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::Scope;
use std::time::Duration;

impl Beat for PeerReply {
    fn heartbeat() -> Self {
        PeerReply::Heartbeat
    }
}

/// A peer session's connection: blocking reads of [`PeerMsg`] frames on one handle, and
/// serialized [`PeerReply`] writes plus heartbeats on the other (the wrapper connection's
/// `Out`, so the same liveness rule holds: heartbeats stop after `stall` without progress
/// unless the handler is waiting on something that is itself progressing, such as a slot or a
/// running rustc; a stuck handler goes silent and the client falls back).
pub struct PeerConn {
    reader: UnixStream,
    out: Arc<Out<PeerReply>>,
}

impl PeerConn {
    pub fn new(stream: UnixStream, interval: Duration, stall: Duration) -> io::Result<PeerConn> {
        let reader = stream.try_clone()?;
        let out = Out::start(stream, interval, stall)?;
        Ok(PeerConn { reader, out })
    }

    /// Another handle on the session's stream (the farm's `cancel` shuts it down).
    pub fn stream(&self) -> io::Result<UnixStream> {
        self.reader.try_clone()
    }

    /// The next frame from the client; `None` waits as long as it takes. A timeout gives
    /// `WouldBlock` or `TimedOut` (and leaves the stream mid-frame: end the session).
    pub fn recv(&mut self, timeout: Option<Duration>) -> io::Result<PeerMsg> {
        crate::remote::transport::timeout_set(self.reader.set_read_timeout(timeout))?;
        use crate::remote::proto::{PEER_MAX_DECODED, PEER_MAX_FRAME};
        read_frame_bounded(&mut self.reader, PEER_MAX_FRAME, PEER_MAX_DECODED)
    }

    /// Send one frame (heartbeats keep flowing, or not, as [`PeerConn::beating`] last set).
    pub fn send(&self, r: &PeerReply) -> io::Result<()> {
        self.out.send(r)
    }

    /// Whether the client is waiting on us (heartbeats flow) or busy itself (they don't).
    pub fn beating(&self, on: bool) {
        self.out.set_beating(on);
    }

    /// Enter (true) or leave (false) a legitimate wait (a slot, a running rustc).
    pub fn waiting(&self, on: bool) {
        self.out.waiting(on);
    }

    /// The handler got somewhere (heartbeats keep vouching for it).
    pub fn progress(&self) {
        self.out.progress();
    }

    /// From now on a write waits for a client slow to read ([`Out::patient`]).
    pub(crate) fn patient(&self) -> io::Result<()> {
        self.out.patient()
    }

    /// Whether the client is found gone (a write, such as a heartbeat, failed).
    pub(crate) fn dead(&self) -> bool {
        self.out.dead()
    }

    /// Run `hook` once the client is found gone (at once if it already is); `None` clears it.
    pub(crate) fn on_dead(&self, hook: Option<crate::daemon::conn::DeadHook>) {
        self.out.on_dead(hook);
    }
}

impl Drop for PeerConn {
    fn drop(&mut self) {
        self.out.close();
    }
}

/// The host triple this binary runs on (no rustc needed: a peer may have none): the target it
/// was built for, as cargo named it (`x86_64-unknown-linux-musl`,
/// `armv7-unknown-linux-gnueabihf`, `i686-unknown-linux-gnu`, `riscv64gc-unknown-linux-gnu`,
/// `powerpc64le-unknown-linux-gnu` and the like, which `std::env::consts` can't spell).
pub fn host_triple() -> String {
    #[cfg(feature = "test-hooks")]
    {
        // A separately started test daemon that plays a machine of another host.
        static TEST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        let t = TEST.get_or_init(|| {
            std::env::var("MMRC_TEST_HOST_TRIPLE")
                .ok()
                .filter(|t| !t.is_empty())
        });
        if let Some(t) = t {
            return t.clone();
        }
    }
    env!("BUILD_TARGET_TRIPLE").to_string()
}

/// The other hosts whose toolchains this machine runs, emulated, besides its own `host`
/// ([`crate::sys::runs_hosts`]). A separately started test daemon takes them from
/// `MMRC_TEST_RUNS` (comma-separated) when set.
pub fn runs_hosts(host: &str) -> Vec<String> {
    #[cfg(feature = "test-hooks")]
    if let Ok(v) = std::env::var("MMRC_TEST_RUNS") {
        return (v.split(','))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect();
    }
    crate::sys::runs_hosts(host)
}

/// What this daemon tells a client it accepts.
pub fn welcome(state: &State) -> Welcome {
    welcome_for(state, false)
}

/// [`welcome`], saying whether this machine's end of the connection is `metered`.
pub fn welcome_for(state: &State, metered: bool) -> Welcome {
    let (link, peer_link) = match state.opts.hooks.link_identity() {
        // A test's identity: nothing is computed (its developer dir only if it was).
        Some(id) => (Some(id), state.peer_link.last().flatten()),
        None => {
            // Through the platform seam, as the job server checks link facts; current.
            //
            let p = state.peer_link.get(state.cfg().developer_dir.as_deref());
            (p.as_ref().map(|(_, id)| id.clone()), p)
        }
    };
    let host = state.opts.hooks.host_triple().unwrap_or_else(host_triple);
    Welcome {
        protocol: PEER_PROTOCOL,
        version: env!("CARGO_PKG_VERSION").to_string(),
        node: state.node,
        runs: runs_hosts(&host),
        host_triple: host,
        // The cores mmrc may use here: a client weighs the free slots by them.
        cores: std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(state.cfg().cores().max(1)) as u32,
        // What a client can get now: free tokens, at most what is left of the
        // serve slots.
        slots: state.admission.remote_available(),
        link,
        toolchains: crate::setup::local_toolchains()
            .into_iter()
            .map(|(info, _)| info)
            .collect(),
        developer_dir: advertised_developer_dir(peer_link.as_ref().map(|(d, _)| d.as_path())),
        vpn: state.vpn.own(),
        direct: state.direct_listeners.addresses(),
        metered,
        takes_commands: state.cfg().accept_commands(),
    }
}

/// Whether this machine's end of a connection that arrived as `arrival` is metered.
pub fn metered_here(state: &State, arrival: Arrival) -> bool {
    let route = arrival
        .direct
        .then_some(crate::remote::transport::Route::Direct);
    state.opts.metered.here(route, arrival.local, arrival.from)
}

/// The developer dir a `Welcome` names: none where the platform has none (Linux's is empty,
/// and doctor would print `developer dir: ` with nothing after it).
fn advertised_developer_dir(dir: Option<&std::path::Path>) -> Option<String> {
    dir.filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.display().to_string())
}

/// The load a control session reports: this daemon's serve slots (the remote cap and the remote
/// holders, never the local slot count), the peer jobs it runs, and what a client could get
/// now: `free` counts this machine's own compiles and is 0 while `full` ([`store_full`]),
/// `queued` its own compiles waiting, `others` the jobs of the other clients that do, and the
/// memory headroom of its admission (as much as fits in a `u64` of MiB if memory can't be read:
/// that never holds a compile back).
fn load(admission: &Admission, jobs: &AtomicU32, full: bool, others: u32) -> Load {
    let s = admission.summary();
    Load {
        summary: None,
        relayed: None,
        farm: [0; 32],
        pin_needed: false,
        metered: false,
        every_ms: 0,
        seq: 0,
        rtt_us: 0,
        slots_total: s.remote_cap,
        slots_in_use: s.remote_in_use,
        queued: u32::try_from(admission.waiting_local()).unwrap_or(u32::MAX),
        others_waiting: (!full).then_some(others),
        served_jobs_running: jobs.load(Ordering::Relaxed),
        free: if full {
            0
        } else {
            admission.remote_available()
        },
        mem_headroom_mb: admission.mem_for_peers().map_or(u64::MAX, |b| b >> 20),
    }
}

/// Whether this daemon's peer store (where served jobs' outputs go) takes nothing new now:
/// The emergency, or below the free-space floor (being evicted), or not openable. A client
/// must not send it jobs then: the `Load` shows no capacity, and a `Job` is
/// refused `Busy`.
pub(crate) fn store_full(state: &State) -> bool {
    match state.stores.store_at(&state.opts.store_root) {
        Ok(s) => !state.stores.store_has_room(&s),
        Err(_) => true,
    }
}

/// Counts a peer's job in `stats.served_jobs_running` until dropped.
struct Running<'a>(&'a AtomicU32);

impl<'a> Running<'a> {
    fn start(n: &'a AtomicU32) -> Running<'a> {
        n.fetch_add(1, Ordering::Relaxed);
        Running(n)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Serve a peer session of member `key` whose byte hello matched [`PEER_PROTOCOL`], whose
/// first frame was `hello`, arrived as `arrival` says: refuse it (`serve_peers = false`, a
/// PIN not proved), or welcome it and serve its purpose.
pub fn serve_peer(
    state: &State,
    stream: UnixStream,
    hello: PeerHello,
    key: PublicKey,
    arrival: Arrival,
) -> anyhow::Result<()> {
    let mut conn = PeerConn::new(stream, state.opts.peer_heartbeat, state.opts.stall)?;
    let _open = match state.peer_sessions.open(&key) {
        Ok(o) => o,
        Err(r) => {
            crate::log::limited("peer_sessions_cap", |n| {
                tracing::warn!("refused a peer session: {r}{}", crate::log::more(n))
            });
            conn.send(&PeerReply::Refuse(r))?;
            return Ok(());
        }
    };
    if !matches!(hello.purpose, Purpose::Control | Purpose::Probe)
        && state.cfg().serve_peers == Some(false)
    {
        conn.send(&PeerReply::Refuse(Refusal::Disabled))?;
        return Ok(());
    }
    if let Err(why) = crate::farm::pin::gate(state, &key, hello.purpose, arrival) {
        conn.send(&PeerReply::Refuse(Refusal::Farm(why)))?;
        return Ok(());
    }
    // Ended when the member is removed; one removed just before this is seen here.
    let is_control = hello.purpose == Purpose::Control;
    let _served = (state.peers).serving(hello.node, conn.stream()?, is_control);
    let still = || still_allowed(state, &key, hello.purpose, arrival);
    if let Err(r) = still() {
        conn.send(&PeerReply::Refuse(r))?;
        return Ok(());
    }
    let own = metered_here(state, arrival);
    conn.send(&PeerReply::Welcome(welcome_for(state, own)))?;
    // A transfer session's client sends its request right after the Welcome.
    let first = state.opts.remote_silence;
    match hello.purpose {
        Purpose::Control => {
            let metered = Metered {
                own,
                client: Arc::new(std::sync::atomic::AtomicBool::new(hello.metered)),
                idle: Arc::default(),
                echo: Arc::default(),
            };
            control(state, conn, hello.node, key, arrival, metered)
        }
        Purpose::Job => {
            let asked = job_first(&mut conn, first)?;
            // A daemon that is replaced ends its jobs first; one that is already takes no new
            // one ([`crate::remote::job_server::run`] refuses it).
            let _held = state.conns.hold_for_peer();
            match asked {
                PeerMsg::Job(_) | PeerMsg::Reattach { .. } if still().is_err() => {
                    if let Err(r) = still() {
                        conn.send(&PeerReply::Refuse(r))?;
                    }
                    Ok(())
                }
                PeerMsg::Job(spec) => {
                    let _running = Running::start(&state.stats.served_jobs_running);
                    // For the farm's details and `cancel` (once the job is taken): its origin is
                    // the client's name and its checkout folder's (never a path).
                    let machine = state
                        .peers
                        .host_of(&hello.node)
                        .or_else(|| state.farm.name_of(&hello.node))
                        .unwrap_or_else(|| "?".into());
                    let origin = crate::farm::origin(&machine, &spec.cwd);
                    state.opts.hooks.fire(HookPoint::JobStarted);
                    if spec.job != [0; 16]
                        && crate::remote::detach::Kept::find(&spec.job, &hello.node).is_some()
                    {
                        let mut conn = conn;
                        crate::remote::job_server::drain_ahead(&mut conn, &spec, first);
                        return crate::remote::detach::reattach(
                            state, conn, hello.node, spec.job, 0, 0, spec.push,
                        );
                    }
                    crate::remote::job_server::run(state, conn, spec, origin, hello.node)
                }
                PeerMsg::Reattach {
                    job,
                    stdout_from,
                    stderr_from,
                } => {
                    let _running = Running::start(&state.stats.served_jobs_running);
                    crate::remote::detach::reattach(
                        state,
                        conn,
                        hello.node,
                        job,
                        stdout_from,
                        stderr_from,
                        false,
                    )
                }
                other => anyhow::bail!("job session opened with {other:?}"),
            }
        }
        Purpose::Pull => pull(state, conn, &hello.node, &still),
        Purpose::Probe => Ok(()),
        Purpose::Push => crate::remote::job_server::take_offers(state, conn, hello.node, &still),
        Purpose::Install => {
            let first = conn.recv(Some(first))?;
            let _held = state.conns.hold_for_peer();
            if let Err(r) = still() {
                conn.send(&PeerReply::Refuse(r))?;
                return Ok(());
            }
            crate::remote::install::serve(state, conn, first)
        }
        Purpose::Run => {
            // A drain waits for it, as for a request of this machine's own.
            let _held = state.conns.hold_for_peer();
            let first = conn.recv(Some(first))?;
            if let Err(r) = still() {
                conn.send(&PeerReply::Refuse(r))?;
                return Ok(());
            }
            crate::remote::run::serve(state, conn, hello.node, first)
        }
    }
}

/// Whether member `key`, arrived as `arrival` says, may go on with its `purpose` session: it is
/// still a member, and proved the PIN if one is on now. A session may be opened long before it
/// asks for something, and either may have changed since.
fn still_allowed(
    state: &State,
    key: &PublicKey,
    purpose: Purpose,
    arrival: Arrival,
) -> Result<(), Refusal> {
    if !state.membership.is_member(key) {
        return Err(Refusal::Farm(
            "your machine was removed from this farm".into(),
        ));
    }
    crate::farm::pin::gate(state, key, purpose, arrival).map_err(Refusal::Farm)
}

/// A job session's first frame but `Alive`s, each read within `first`: a session opened
/// ahead of its job is kept by them until the job comes.
fn job_first(conn: &mut PeerConn, first: Duration) -> io::Result<PeerMsg> {
    loop {
        match conn.recv(Some(first))? {
            PeerMsg::Alive { .. } => {}
            m => return Ok(m),
        }
    }
}

/// What a control session's pusher sends besides `Load`s.
enum Push {
    /// A frame (a `Finished`, sent from a flight's `on_finish`, which must not block).
    Frame(Box<PeerReply>),
    /// The client starts to build: a `Load` now.
    Now,
    /// The session is over.
    Stop,
}

/// `Load`s over which the test jitter ([`crate::daemon::hooks::Hooks::load_jitter`]) ramps up
/// to its maximum: a session learns it from the gaps it survives.
const JITTER_RAMP: u32 = 60;

/// A random duration of at most `max` (test jitter: no quality needed).
fn random_up_to(max: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(u64::from(std::process::id()));
    let ms = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(h.finish() % ms.saturating_add(1))
}

/// The blobs each client may pull: the outputs of the entries it got here ([`PeerMsg::Get`]).
/// Naming a blob's digest alone gets neither the blob nor whether it is here.
#[derive(Debug, Default)]
pub struct Granted(std::sync::Mutex<HashMap<NodeId, Grants>>);

/// The blobs granted last, and those before them.
#[derive(Debug, Default)]
struct Grants {
    new: HashSet<Digest>,
    old: HashSet<Digest>,
}

/// A client may pull the last so many blobs it was granted, and at most twice as many.
const GRANTS_MAX: usize = 1 << 16;

impl Granted {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, Grants>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `client` may pull `blobs`.
    pub fn add(&self, client: NodeId, blobs: impl IntoIterator<Item = Digest>) {
        let mut g = self.lock();
        let g = g.entry(client).or_default();
        for d in blobs {
            // One granted before counts as new: its pull comes next.
            g.new.insert(d);
            if g.new.len() >= GRANTS_MAX {
                g.old = std::mem::take(&mut g.new);
            }
        }
    }

    /// Those of `blobs` that `client` may pull.
    pub fn of(&self, client: &NodeId, blobs: impl Iterator<Item = Digest>) -> HashSet<Digest> {
        let g = self.lock();
        let Some(g) = g.get(client) else {
            return HashSet::new();
        };
        (blobs.filter(|d| g.new.contains(d) || g.old.contains(d))).collect()
    }
}

/// What sets the pace of a control session's `Load`s: whether it is metered (this machine's
/// end, and the client's as it last said), and whether the client said that it builds nothing.
#[derive(Clone, Default)]
struct Metered {
    own: bool,
    client: Arc<std::sync::atomic::AtomicBool>,
    idle: Arc<std::sync::atomic::AtomicBool>,
    /// The round trips of `Load`s to their `Alive`s.
    echo: Arc<Echo>,
}

impl Metered {
    fn now(&self) -> bool {
        self.own || self.client.load(Ordering::Relaxed)
    }

    /// How long after a `Load` the next one goes.
    fn gap(&self, state: &State) -> Duration {
        let idle = self.idle.load(Ordering::Relaxed);
        let o = &state.opts;
        crate::remote::metered::load_gap(self.now(), idle, o.load_every, o.peer_stale)
    }
}

/// The last `Load` sent (its `seq` and when) and the last round trip to its echo.
#[derive(Default)]
struct Echo {
    sent: std::sync::Mutex<(u32, Option<std::time::Instant>)>,
    rtt_us: AtomicU32,
}

impl Echo {
    /// `Load` `seq` goes now.
    fn sent(&self, seq: u32) {
        *self.sent.lock().unwrap_or_else(|p| p.into_inner()) =
            (seq, Some(std::time::Instant::now()));
    }

    /// The `Alive` echoing `seq` came, the client having held it `held_us`.
    fn answered(&self, seq: u32, held_us: u32) {
        let g = self.sent.lock().unwrap_or_else(|p| p.into_inner());
        if let (s, Some(at)) = *g
            && s == seq
            && seq != 0
        {
            let us = u32::try_from(at.elapsed().as_micros())
                .unwrap_or(u32::MAX)
                .saturating_sub(held_us)
                .max(1);
            self.rtt_us.store(us, Ordering::Relaxed);
        }
    }

    /// The round trip measured since the last ask, once: a `Load` sent while an echo is late
    /// tells none (0), rather than the last one again.
    fn take(&self) -> u32 {
        self.rtt_us.swap(0, Ordering::Relaxed)
    }
}

/// A control session: push [`Load`] every `opts.load_every` ([`Metered::gap`]) and answer requests until the
/// client leaves (or stops reading: then the pusher's write fails and ends the session).
/// `node` is the client's node: what a `Release{stored: true}` names as the result's holder,
/// and how the session is found when our own session to that peer is lost (it ends this one:
/// [`crate::remote::peers::Peers::serving`]).
fn control(
    state: &State,
    mut conn: PeerConn,
    node: NodeId,
    key: PublicKey,
    arrival: Arrival,
    metered: Metered,
) -> anyhow::Result<()> {
    let (push, pushed) = mpsc::channel::<Push>();
    let out = conn.out.clone();
    let reader = conn.reader.try_clone()?;
    let admission = state.admission.clone();
    let jobs = &state.stats.served_jobs_running;
    let jitter = state.opts.hooks.load_jitter();
    let hooks = &state.opts.hooks;
    // Serving off: no capacity, whatever the store says.
    let serving = || state.farm.serving(state);
    let mut relay = crate::farm::book::RelayGate::default();
    let pusher_metered = metered.clone();
    let res = std::thread::scope(|scope| {
        let pusher = std::thread::Builder::new()
            .name("mmrc-peer-load".into())
            .spawn_scoped(scope, move || {
                let mut next = std::time::Instant::now();
                let mut loads: u32 = 0;
                loop {
                    // This daemon ends, its jobs first: the client connects to the next one.
                    if state.conns.draining() {
                        crate::sys::net::end(&reader);
                        return;
                    }
                    // Removed from the farm: told so on the way out, as this may be the only
                    // session between the two, and a new one is refused.
                    if !state.membership.is_member(&key) {
                        let records = state.membership.records().records;
                        let _ = out.send(&PeerReply::Records(records, None));
                        // The client closes once it has read that; closed at once from here,
                        // the connection could drop it.
                        let _ = pushed.recv_timeout(Duration::from_secs(1));
                        crate::sys::net::end(&reader);
                        return;
                    }
                    let now = std::time::Instant::now();
                    let is_load = now >= next;
                    let frame = if is_load {
                        // Test jitter ramps up over the first `JITTER_RAMP` `Load`s; without
                        // it, nothing random is drawn.
                        let extra = jitter.map_or(Duration::ZERO, |j| {
                            random_up_to(j.mul_f64(
                                f64::from(loads.min(JITTER_RAMP)) / f64::from(JITTER_RAMP),
                            ))
                        });
                        loads = loads.saturating_add(1);
                        let is_metered = pusher_metered.now();
                        let gap = pusher_metered.gap(state);
                        next = now + gap + extra;
                        let (store_full, me) = state.farm.for_load(state, || store_full(state));
                        let others = state.peer_waits.others(&node);
                        let mut l = load(&admission, jobs, store_full || !serving(), others);
                        l.farm = state.membership.digest();
                        l.metered = is_metered;
                        l.every_ms = u32::try_from(gap.as_millis()).unwrap_or(u32::MAX);
                        l.seq = loads;
                        l.rtt_us = pusher_metered.echo.take();
                        pusher_metered.echo.sent(loads);
                        l.pin_needed = !crate::farm::pin::allowed(state, &key, arrival);
                        if l.pin_needed {
                            l.free = 0;
                            l.others_waiting = None;
                        }
                        // The farm monitor: this machine's summary on every `Load`, what it
                        // relays at most every 5 s when changed. Not for
                        // a readiness probe.
                        if node != [0; 16] {
                            l.summary = me.map(Box::new);
                            l.relayed = relay.next(&state.farm, node);
                        }
                        PeerReply::Load(l)
                    } else {
                        match pushed.recv_timeout(next - now) {
                            Ok(Push::Frame(f)) => *f,
                            Ok(Push::Now) => {
                                next = std::time::Instant::now();
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Ok(Push::Stop) if !state.membership.is_member(&key) => continue,
                            Ok(Push::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    };
                    if out.send(&frame).is_err() {
                        // The client is gone or stuck: unblock the reader.
                        crate::sys::net::end(&reader);
                        return;
                    }
                    if is_load {
                        // Tests wait on `Load`s pushed, not on time.
                        hooks.count("load_pushed");
                    }
                }
            })?;
        let res = requests(state, &mut conn, scope, node, key, arrival, &metered, &push);
        let _ = push.send(Push::Stop);
        let _ = pusher.join();
        res
    });
    match res {
        Ok(()) => Ok(()),
        // The client closing its session is how a control session normally ends.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Toolchain asks one session has answered at once on threads of their own; past it, on the
/// session's.
const TOOLCHAIN_ASKS_MAX: usize = 16;

/// Takes one off its count when dropped.
struct Countdown(Arc<AtomicUsize>);

impl Drop for Countdown {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Answer a control session's requests until `Done` (or an error, such as the client leaving).
/// `HasToolchain` may fingerprint a toolchain: it is answered from its own thread in `scope`,
/// so other requests are not held up. `Join` and `Release` coordinate flights across machines:
/// every answer is immediate, and `Finished` goes out through the
/// pusher (`push`), so nothing blocks this reader. The stand-in leases `Join`s gave the client
/// (`node`) are held here: when the session ends they drop, publishing `Abandoned`. A frame a
/// control session does not take is answered with [`PeerReply::Unexpected`], never with
/// silence.
///
/// While it holds stand-ins, the session ends once the client sends nothing for its effective
/// `peer_stale`: a client pushes [`PeerMsg::Alive`] for each `Load`, so its silence means its
/// machine or daemon is gone, and nothing here may wait on it (a peer that leaves drops the
/// stand-ins it held). The effective value adapts to the `Alive`s' jitter as the client's
/// adapts to the `Load`s' ([`effective_stale`]).
#[allow(clippy::too_many_arguments)]
fn requests<'scope, 'env>(
    state: &'env State,
    conn: &mut PeerConn,
    scope: &'scope Scope<'scope, 'env>,
    node: NodeId,
    key: PublicKey,
    arrival: Arrival,
    metered: &Metered,
    push: &mpsc::Sender<Push>,
) -> io::Result<()> {
    let mut held: HashMap<u64, FlightLease> = HashMap::new();
    let mut alive = Alive::default();
    // The longest an `Alive` may take after the last: a `Load`'s gap, the one before a change
    // of pace too.
    let mut gap = metered.gap(state);
    // The session's farm requests and toolchain asks under way on threads of their own.
    let farm_busy = Arc::new(AtomicUsize::new(0));
    let toolchain_busy = Arc::new(AtomicUsize::new(0));
    loop {
        let silence = (!held.is_empty()).then(|| alive.stale(state));
        let msg = match conn.recv(silence) {
            Ok(m) => m,
            Err(e)
                if silence.is_some()
                    && matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
            {
                let host = state.peers.host_of(&node);
                tracing::warn!(
                    "peer {}: silent for {:?} while it leads {} unit(s) here; ending its \
                     session, so they are compiled here",
                    host.as_deref().unwrap_or("(not configured here)"),
                    silence.unwrap_or_default(),
                    held.len()
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        if !state.membership.is_member(&key) {
            return Ok(());
        }
        match msg {
            PeerMsg::Alive {
                summary,
                relayed,
                metered: client,
                building,
                seq,
                held_us,
            } => {
                metered.echo.answered(seq, held_us);
                metered.client.store(client, Ordering::Relaxed);
                if building {
                    state.peers.client_builds();
                }
                if metered.idle.swap(!building, Ordering::Relaxed) && building {
                    let _ = push.send(Push::Now);
                }
                let before = std::mem::replace(&mut gap, metered.gap(state));
                alive.beat(before.max(gap));
                // Only the client's own summary, under its own node, and what it relays of
                // the farm's other members.
                if let Some(s) = summary.filter(|s| s.node == node) {
                    let relayed = relayed.map(|r| state.membership.member_relays(&node, r));
                    state.farm.heard_client(*s, relayed);
                }
            }
            PeerMsg::Sums(sums) => {
                conn.send(&PeerReply::Hashes(state.membership.unlike(&sums)))?;
            }
            PeerMsg::Records(..) | PeerMsg::Share { .. } => {
                let (records, secret, want) = match msg {
                    PeerMsg::Records(r, s) => (r, s, None),
                    PeerMsg::Share {
                        records,
                        want,
                        secret,
                    } => (records, secret, Some(want)),
                    _ => unreachable!("the arm's two"),
                };
                let (changed, merged) = state.membership.merge_counted(&records);
                if changed {
                    tracing::info!("the farm changed (records from a member)");
                }
                if merged.forged > 0 {
                    let host = state.peers.host_of(&node);
                    tracing::warn!(
                        "peer {}: sent {} record(s) with signatures not their authors': ending \
                         its session",
                        host.as_deref().unwrap_or("(not configured here)"),
                        merged.forged
                    );
                    return Ok(());
                }
                if let Some(s) = &secret {
                    state.membership.offer_secret(s);
                }
                if let Some(want) = want {
                    conn.out.send(&PeerReply::Records(
                        state.membership.wanted(&want),
                        state.membership.secret_for(&node),
                    ))?;
                    continue;
                }
                let sent = crate::farm::membership::sync_digest(
                    &crate::farm::members::digest_of(&records),
                    secret.as_ref(),
                );
                if sent != state.membership.digest() {
                    conn.out.send(&PeerReply::Records(
                        state.membership.records().records,
                        state.membership.secret_for(&node),
                    ))?;
                }
            }
            // The farm monitor's requests: a doctor run or an action may take a
            // while, so each is answered from a thread of its own in `scope`, at most
            // `SESSION_REQUESTS_MAX` at once.
            PeerMsg::Farm { id, .. }
                if farm_busy.load(Ordering::Acquire)
                    >= crate::farm::serve::SESSION_REQUESTS_MAX =>
            {
                conn.send(&PeerReply::Farm {
                    id,
                    reply: crate::farm::FarmReply::Refused(format!(
                        "{} farm requests of this machine are under way here: ask again when \
                         they end",
                        crate::farm::serve::SESSION_REQUESTS_MAX
                    )),
                })?;
            }
            PeerMsg::Farm { id, req } => {
                let out = conn.out.clone();
                farm_busy.fetch_add(1, Ordering::AcqRel);
                // Counted down when it ends, also where no thread starts.
                let busy = Countdown(farm_busy.clone());
                let answer = move || {
                    let _done = busy;
                    state.opts.hooks.fire(HookPoint::FarmRequest);
                    let reply = match crate::farm::serve::as_member(state, &key, req) {
                        Ok(_) if !crate::farm::pin::allowed(state, &key, arrival) => {
                            crate::farm::FarmReply::Refused(crate::farm::pin::needed(state))
                        }
                        Ok(req) => crate::farm::serve::peer_request(state, req),
                        Err(why) => crate::farm::FarmReply::Refused(why),
                    };
                    let _ = out.send(&PeerReply::Farm { id, reply });
                };
                if let Err(e) = std::thread::Builder::new()
                    .name("mmrc-peer-farm".into())
                    .spawn_scoped(scope, answer)
                {
                    conn.send(&PeerReply::Farm {
                        id,
                        reply: crate::farm::FarmReply::Refused(format!("no thread: {e}")),
                    })?;
                }
            }
            PeerMsg::Done => return Ok(()),
            PeerMsg::Lookup { id, .. }
            | PeerMsg::Get { id, .. }
            | PeerMsg::HasToolchain { id, .. }
            | PeerMsg::HasTarget { id, .. }
                if !crate::farm::pin::allowed(state, &key, arrival) =>
            {
                conn.send(&match msg {
                    PeerMsg::Lookup { .. } => PeerReply::Manifests {
                        id,
                        list: Vec::new(),
                    },
                    PeerMsg::Get { .. } => PeerReply::EntryReply { id, entry: None },
                    _ => PeerReply::ToolchainAnswer {
                        id,
                        have: false,
                        link_tools: Vec::new(),
                    },
                })?;
            }
            PeerMsg::Join { id, .. } if !crate::farm::pin::allowed(state, &key, arrival) => {
                conn.send(&PeerReply::Joined {
                    id,
                    role: JoinRole::NotOwner,
                })?;
            }
            // A machine that serves no peers refuses the pull of a result it would name.
            PeerMsg::Lookup { id, .. } if state.cfg().serve_peers == Some(false) => {
                let list = Vec::new();
                conn.send(&PeerReply::Manifests { id, list })?;
            }
            PeerMsg::Get { id, .. } if state.cfg().serve_peers == Some(false) => {
                conn.send(&PeerReply::EntryReply { id, entry: None })?;
            }
            PeerMsg::Lookup { id, prekey } => {
                state.stats.served_lookups.fetch_add(1, Ordering::Relaxed);
                let list = manifests(state, &prekey);
                conn.send(&PeerReply::Manifests { id, list })?;
            }
            PeerMsg::Get { id, key } => {
                let entry = entry(state, &key);
                if let Some(e) = &entry {
                    state.granted.add(node, e.outputs.iter().map(|o| o.digest));
                    state.stats.served_hits.fetch_add(1, Ordering::Relaxed);
                }
                conn.send(&PeerReply::EntryReply { id, entry })?;
            }
            PeerMsg::HasToolchain { id, .. } | PeerMsg::HasTarget { id, .. } => {
                // One thread per ask, at most `TOOLCHAIN_ASKS_MAX`: a client asks
                // about a fingerprint (or target identity) once (it stays `Checking` there until
                // the answer), and again only after a reload. The work is single-flight already:
                // `ToolchainCache::get` computes one toolchain at a time and memoizes it, and
                // the `-vV` listing is memoized (`toolchain::toolchain_id`), so threads asking
                // about one toolchain wait for a single fingerprinting, then hit the memo.
                let out = conn.out.clone();
                let ask = msg.clone();
                let full = toolchain_busy.load(Ordering::Acquire) >= TOOLCHAIN_ASKS_MAX;
                toolchain_busy.fetch_add(1, Ordering::AcqRel);
                let busy = Countdown(toolchain_busy.clone());
                let answer = move || {
                    let _done = busy;
                    state.opts.hooks.fire(HookPoint::ToolchainAsked);
                    let (have, link_tools) = has(state, &ask);
                    let _ = out.send(&PeerReply::ToolchainAnswer {
                        id,
                        have,
                        link_tools,
                    });
                    if have {
                        warm_target_cfg(state, &ask);
                    }
                };
                let spawned = if answer_thread_fails() {
                    Err(io::Error::other("answer threads disabled (test)"))
                } else if full {
                    Err(io::Error::other("it answers its most at once already"))
                } else {
                    std::thread::Builder::new()
                        .name("mmrc-peer-has-toolchain".into())
                        .spawn_scoped(scope, answer)
                        .map(drop)
                };
                // Without a thread it is answered here (other requests wait for
                // it), never with a reply that names no id: the client's request would wait
                // until the session is lost.
                if let Err(e) = spawned {
                    crate::log::limited("peer_thread", |n| {
                        tracing::warn!(
                            "answering {} on the session's thread: {e}{}",
                            kind(&msg),
                            crate::log::more(n)
                        )
                    });
                    let (have, link_tools) = has(state, &msg);
                    conn.send(&PeerReply::ToolchainAnswer {
                        id,
                        have,
                        link_tools,
                    })?;
                }
            }
            PeerMsg::Join { id, prekey, key } => {
                let role = join(state, node, id, &prekey, key, push, &mut held);
                conn.send(&PeerReply::Joined { id, role })?;
            }
            // Ends a `Lead`: the stand-in is finished as `Held` by the client if it stored the
            // result, else abandoned (its followers here elect a leader). An unknown id (never
            // granted, or this session's earlier life) is ignored. No reply by design.
            PeerMsg::Release { id, stored } => {
                if let Some(lease) = held.remove(&id) {
                    lease.finish(if stored {
                        Outcome::Held { node }
                    } else {
                        Outcome::Abandoned
                    });
                }
            }
            other => conn.send(&PeerReply::Unexpected(kind(&other).into()))?,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: `HasToolchain` answering threads started from this thread fail to start.
    static NO_ANSWER_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether starting a `HasToolchain` answering thread is to fail (tests only).
fn answer_thread_fails() -> bool {
    #[cfg(test)]
    return NO_ANSWER_THREAD.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

/// A served control session's view of its client's liveness: the jitter of its
/// [`PeerMsg::Alive`]s, which come one per `Load` (each `Alive`'s inter-arrival less
/// `load_every`; the last [`JITTER_SAMPLES`]).
#[derive(Default)]
struct Alive {
    last: Option<std::time::Instant>,
    jitters: VecDeque<Duration>,
}

impl Alive {
    /// An `Alive` came.
    fn beat(&mut self, load_every: Duration) {
        let now = std::time::Instant::now();
        if let Some(prev) = self.last.replace(now) {
            if self.jitters.len() >= JITTER_SAMPLES {
                self.jitters.pop_front();
            }
            self.jitters
                .push_back(now.duration_since(prev).saturating_sub(load_every));
        }
    }

    /// How long the client may be silent: this daemon's `peer_stale`, adapted to the jitter
    /// seen, at most `peer_stale_max` ([`crate::daemon::server::PEER_STALE_CEILING`] by
    /// default).
    fn stale(&self, state: &State) -> Duration {
        effective_stale(
            state.opts.peer_stale,
            state.opts.peer_stale_max,
            &self.jitters,
        )
    }
}

/// Answer `Join{id, prekey, key}` from peer `node`: `NotOwner` unless this node owns
/// `prekey` in its own view; else join this node's flight for `key`. Leading, the client gets
/// `Lead` and this session holds a stand-in lease for it (in `held`), which this node's own
/// requests for the unit follow. A flight running already (ours, or another node's stand-in)
/// is boosted, and `Finished{id, holder}` follows when it ends: `holder` is this node for
/// `Success`, the client that stored it for `Held`, else none (a `Stalled` leader too).
/// With `serve_peers = false` nobody waits for a compile of this machine's own, whose result it
/// would not give: `NotOwner`. Who leads among the others it still says.
fn join(
    state: &State,
    node: NodeId,
    id: u64,
    prekey: &Digest,
    key: Digest,
    push: &mpsc::Sender<Push>,
    held: &mut HashMap<u64, FlightLease>,
) -> JoinRole {
    // A probe never joins (it leaves after the `Welcome`), nor does this node itself.
    if node == [0; 16] || node == state.node || !matches!(state.peers.owner(prekey), Owner::Me) {
        return JoinRole::NotOwner;
    }
    match state.flights.join(key, crate::key::Roots::default()) {
        Role::Leader(lease) => {
            // Its followers' notices name the peer that leads it.
            let host = state.peers.host_of(&node);
            lease.flight().set_stand_in(host.as_deref());
            // A repeated id replaces (and so abandons) the lease it had.
            held.insert(id, lease);
            JoinRole::Lead
        }
        Role::Follower(flight)
            if !flight.is_stand_in() && state.cfg().serve_peers == Some(false) =>
        {
            JoinRole::NotOwner
        }
        Role::Follower(flight) => {
            flight.boost();
            let (push, me) = (push.clone(), state.node);
            flight.on_finish(Box::new(move |o| {
                let holder = match o {
                    Outcome::Success { .. } => Some(me),
                    Outcome::Held { node } => Some(*node),
                    _ => None,
                };
                let _ = push.send(Push::Frame(Box::new(PeerReply::Finished { id, holder })));
            }));
            JoinRole::Wait
        }
    }
}

/// The name of a frame's kind, for [`PeerReply::Unexpected`].
fn kind(m: &PeerMsg) -> &'static str {
    match m {
        PeerMsg::Lookup { .. } => "Lookup",
        PeerMsg::Get { .. } => "Get",
        PeerMsg::Join { .. } => "Join",
        PeerMsg::Release { .. } => "Release",
        PeerMsg::Job(_) => "Job",
        PeerMsg::Pull { .. } => "Pull",
        PeerMsg::HasToolchain { .. } => "HasToolchain",
        PeerMsg::Blob { .. } => "Blob",
        PeerMsg::Blobs { .. } => "Blobs",
        PeerMsg::Done => "Done",
        PeerMsg::Cancel => "Cancel",
        PeerMsg::Offer { .. } => "Offer",
        PeerMsg::Reattach { .. } => "Reattach",
        PeerMsg::Alive { .. } => "Alive",
        PeerMsg::Farm { .. } => "Farm",
        PeerMsg::Records(..) => "Records",
        PeerMsg::Sums(_) => "Sums",
        PeerMsg::Share { .. } => "Share",
        PeerMsg::InstallToolchain { .. } => "InstallToolchain",
        PeerMsg::HasTarget { .. } => "HasTarget",
        PeerMsg::InstallTarget { .. } => "InstallTarget",
        PeerMsg::Run(_) => "Run",
        PeerMsg::Stdin(_) => "Stdin",
    }
}

/// The answer to `HasToolchain` or `HasTarget` (`msg`): whether [`find_tools`] or
/// [`find_target_tools`] finds a toolchain here. Any other frame: no.
fn has(state: &State, msg: &PeerMsg) -> (bool, Vec<Digest>) {
    match msg {
        PeerMsg::HasToolchain {
            fingerprint,
            toolchain,
            ..
        } => {
            let list = crate::setup::local_toolchains();
            let all = link_tools_in(&list, &state.tcs, fingerprint, toolchain);
            (!all.is_empty(), all)
        }
        PeerMsg::HasTarget {
            toolchain,
            clippy,
            target,
            identity,
            ..
        } => (
            find_target_tools(state, toolchain, *clippy, target, identity, None).is_some(),
            Vec::new(),
        ),
        _ => (false, Vec::new()),
    }
}

/// Ask the toolchain `msg` (`HasToolchain` or `HasTarget`) found here for the target cfg its
/// jobs need (memoized), so a job finds it ready.
fn warm_target_cfg(state: &State, msg: &PeerMsg) {
    let (found, target) = match msg {
        PeerMsg::HasToolchain {
            fingerprint,
            toolchain,
            ..
        } => (
            find_tools(&state.tcs, fingerprint, toolchain, None, None),
            None,
        ),
        PeerMsg::HasTarget {
            toolchain,
            clippy,
            target,
            identity,
            ..
        } => (
            find_target_tools(state, toolchain, *clippy, target, identity, None),
            Some(target.clone()),
        ),
        _ => return,
    };
    if let Some((_, tc)) = found {
        let target = target.unwrap_or_else(|| tc.host.clone());
        let _ = (state.tcs).target_cfg(&tc, &target, &[], std::path::Path::new("/"));
    }
}

/// The manifests every open store keeps under `prekey`: each store's newest first, without
/// repeats.
fn manifests(state: &State, prekey: &Digest) -> Vec<DepInfo> {
    let mut list: Vec<DepInfo> = Vec::new();
    for store in state.stores.open_stores() {
        for m in store.manifests(prekey) {
            if !list.contains(&m) {
                list.push(m);
            }
        }
    }
    list
}

/// The entry for `key` in an open store, unless it is dir-bound (it would not hold on
/// another machine).
fn entry(state: &State, key: &Digest) -> Option<Entry> {
    state
        .stores
        .open_stores()
        .iter()
        .find_map(|s| s.get(key).filter(|e| !e.dir_bound))
}

/// The tools of a local toolchain whose fingerprint is `fp`, as the client keyed them:
/// `[rustc]`, or `[clippy-driver, rustc]` for a clippy fingerprint, and that
/// toolchain. Only candidates whose `-vV` identity is `id` are fingerprinted, lazily and
/// memoized by `tcs`; the first match in listing order wins, one with the linker pieces `link`
/// and then one with the std sources `like` (a job's client's) before any other.
pub fn find_tools(
    tcs: &ToolchainCache,
    fp: &Digest,
    id: &ToolchainId,
    link: Option<Digest>,
    like: Option<Srcs>,
) -> Option<(Vec<PathBuf>, Arc<Toolchain>)> {
    find_tools_in(&crate::setup::local_toolchains(), tcs, fp, id, link, like)
}

/// [`find_tools`] among the listing `list`. Each candidate runs with only `HOME`, in it. The
/// one matcher: `setup::find_toolchain` uses it too.
pub(crate) fn find_tools_in(
    list: &[(ToolchainInfo, PathBuf)],
    tcs: &ToolchainCache,
    fp: &Digest,
    id: &ToolchainId,
    link: Option<Digest>,
    like: Option<Srcs>,
) -> Option<(Vec<PathBuf>, Arc<Toolchain>)> {
    let mut best: Option<((bool, bool), _)> = None;
    each_match(list, tcs, fp, id, &mut |tools, tc| {
        let fits = (link.is_none_or(|l| l == tc.link_tools), is_like(&tc, like));
        if best.as_ref().is_none_or(|(b, _)| fits > *b) {
            best = Some((fits, (tools, tc)));
        }
        fits == (true, true)
    });
    best.map(|(_, found)| found)
}

/// The linker pieces ([`Toolchain::link_tools`]) of the toolchains in `list` that
/// [`find_tools_in`] may find, each once: none if it finds none.
fn link_tools_in(
    list: &[(ToolchainInfo, PathBuf)],
    tcs: &ToolchainCache,
    fp: &Digest,
    id: &ToolchainId,
) -> Vec<Digest> {
    let mut all = Vec::new();
    each_match(list, tcs, fp, id, &mut |_, tc| {
        if !all.contains(&tc.link_tools) {
            all.push(tc.link_tools);
        }
        false
    });
    all
}

/// Show `f` the tools and the toolchain of each match of [`find_tools_in`], in listing order,
/// until it says it has what it wants.
fn each_match(
    list: &[(ToolchainInfo, PathBuf)],
    tcs: &ToolchainCache,
    fp: &Digest,
    id: &ToolchainId,
    f: &mut dyn FnMut(Vec<PathBuf>, Arc<Toolchain>) -> bool,
) {
    let home = crate::fsutil::home_dir();
    let env = [("HOME".to_string(), home.display().to_string())];
    for (_, rustc) in list.iter().filter(|(info, _)| info.id == *id) {
        let clippy = rustc.with_file_name(crate::sys::fs::exe_name("clippy-driver"));
        let with_clippy = clippy.is_file().then(|| vec![clippy, rustc.clone()]);
        for tools in [Some(vec![rustc.clone()]), with_clippy]
            .into_iter()
            .flatten()
        {
            if let Ok(tc) = tcs.get(&tools, &env, &home)
                && tc.fingerprint == *fp
                && f(tools, tc)
            {
                return;
            }
        }
    }
}

/// Whether `tc` has the std sources `like`, if any are asked for.
fn is_like(tc: &Toolchain, like: Option<Srcs>) -> bool {
    like.is_none_or(|l| crate::key::srcs_at(&tc.sysroot) == l)
}

/// The tools of a local rustup toolchain, of whatever host, that compile for `target` as the
/// client's toolchain `id` does there: the same release and commit (a commit hash), the tools
/// `[clippy-driver, rustc]` if `clippy` (else `[rustc]`), and `identity`
/// ([`crate::toolchain::target_identity`]: the same tools apart from their host, the same std
/// for `target`); and that toolchain. The one lookup for both `HasTarget` and a cross job.
pub fn find_target_tools(
    state: &State,
    id: &ToolchainId,
    clippy: bool,
    target: &str,
    identity: &Digest,
    like: Option<Srcs>,
) -> Option<(Vec<PathBuf>, Arc<Toolchain>)> {
    let mut list = crate::setup::local_toolchains();
    // This machine's own first: it runs without emulation, and loads the macros of a client of
    // the same host.
    let own = (state.opts.hooks.host_triple()).unwrap_or_else(host_triple);
    list.sort_by_key(|(t, _)| t.id.host != own);
    let ids = (target, identity);
    find_target_tools_in(&list, &state.tcs, &state.hc, id, clippy, ids, like)
}

/// [`find_target_tools`] among the listing `list`. Each candidate runs with only `HOME`, in
/// it; the first match in listing order wins, one with the std sources `like` before any other.
/// `(target, identity)` as there.
pub(crate) fn find_target_tools_in(
    list: &[(ToolchainInfo, PathBuf)],
    tcs: &ToolchainCache,
    hc: &crate::hashcache::HashCache,
    id: &ToolchainId,
    clippy: bool,
    (target, identity): (&str, &Digest),
    like: Option<Srcs>,
) -> Option<(Vec<PathBuf>, Arc<Toolchain>)> {
    if !crate::toolchain::is_commit_hash(&id.commit) {
        return None;
    }
    let home = crate::fsutil::home_dir();
    let env = [("HOME".to_string(), home.display().to_string())];
    let same = |info: &ToolchainInfo| {
        info.id.release == id.release
            && info.id.commit == id.commit
            && matches!(info.origin, ToolchainOrigin::Rustup { .. })
    };
    let mut other = None;
    for (_, rustc) in list.iter().filter(|(info, _)| same(info)) {
        let tools = if clippy {
            let driver = rustc.with_file_name(crate::sys::fs::exe_name("clippy-driver"));
            if !driver.is_file() {
                continue;
            }
            vec![driver, rustc.clone()]
        } else {
            vec![rustc.clone()]
        };
        let Ok(tc) = tcs.get(&tools, &env, &home) else {
            continue;
        };
        if crate::toolchain::target_identity(&tc, target, hc)
            .ok()
            .flatten()
            == Some(*identity)
        {
            if is_like(&tc, like) {
                return Some((tools, tc));
            }
            other.get_or_insert((tools, tc));
        }
    }
    other
}

/// A pull session: for each `Pull`, stream the blobs asked for that entries `client` got here
/// name ([`State::granted`]), each from whichever open store has it, any other as missing;
/// until `Done` or the client leaves (or is silent for [`client_busy_max`]).
fn pull(
    state: &State,
    mut conn: PeerConn,
    client: &NodeId,
    still: &dyn Fn() -> Result<(), Refusal>,
) -> anyhow::Result<()> {
    // Opened (if it is not yet), so a pull right after the daemon starts finds its blobs.
    state.stores.store_at(&state.opts.store_root)?;
    conn.patient()?;
    loop {
        match conn.recv(Some(client_busy_max(state))) {
            Ok(PeerMsg::Pull { list, wire }) => {
                // A drain waits for what is being sent, not for a next request.
                let _held = state.conns.hold_for_peer();
                conn.progress();
                if let Err(r) = still() {
                    conn.send(&PeerReply::Refuse(r))?;
                    return Ok(());
                }
                let granted = state.granted.of(client, list.iter().map(|(d, _)| *d));
                let stores = state.stores.open_stores();
                send_blobs_from(state, &conn, &stores, &list, wire, &granted)?;
            }
            Ok(PeerMsg::Done) => return Ok(()),
            Ok(other) => conn.send(&PeerReply::Unexpected(kind(&other).into()))?,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// How long a client that takes a job's results, or sends its inputs, may be silent. It says
/// nothing while its own disk is slow to take or give them, which may be minutes, and giving up
/// on it would throw finished work away. One that is gone is found long before, by the end of
/// its connection.
pub fn client_busy_max(state: &State) -> Duration {
    state.opts.remote_silence * 20
}

/// Threads a peer spends compressing the blobs of one request that asks for `wanted`: at
/// most 1 plus its idle tokens.
pub fn send_threads(state: &State, wanted: u8) -> usize {
    let spare = 1 + state.admission.idle_tokens() as usize;
    usize::from(wanted.max(1)).min(spare)
}

/// Stream `list` (each a digest and the plaintext offset to send it from), blobs of a job's
/// outputs, from `store`, in order: each as [`PeerReply::Blob`] chunks (small whole ones
/// together as [`PeerReply::Blobs`]), or, if the store lacks it or it is not one of
/// `pulls.outputs`, as [`PeerReply::BlobMissing`]; the rest of the request follows either way.
/// Encoded as `wire` asks; parts of the blobs may go as references to the blobs `pulls` says
/// the client holds, and against them ([`crate::remote::basis`]). Returns the plaintext blob
/// bytes sent.
pub fn send_blobs_against(
    state: &State,
    conn: &PeerConn,
    store: &Store,
    list: &[(Digest, u64)],
    wire: Wire,
    pulls: &Pulls,
) -> io::Result<u64> {
    let bases =
        StoreBases::new(vec![store], list, &pulls.held, &pulls.earlier).only(&pulls.outputs);
    send_from(state, conn, list, wire, &bases, &mut |d| {
        Some(store).filter(|s| pulls.outputs.contains(d) && s.has_blob(d))
    })
}

/// [`send_blobs_against`] nothing, the blobs of `granted`, each from the first of `stores` that
/// has it.
fn send_blobs_from(
    state: &State,
    conn: &PeerConn,
    stores: &[Arc<Store>],
    list: &[(Digest, u64)],
    wire: Wire,
    granted: &HashSet<Digest>,
) -> io::Result<u64> {
    let bases = StoreBases::new(stores.iter().map(|s| &**s).collect(), list, &[], &[]);
    send_from(state, conn, list, wire, &bases.only(granted), &mut |d| {
        let mut from = stores.iter().filter(|_| granted.contains(d));
        from.find(|s| s.has_blob(d)).map(|s| &**s)
    })
}

fn send_from<'s>(
    state: &State,
    conn: &PeerConn,
    list: &[(Digest, u64)],
    wire: Wire,
    bases: &StoreBases<'_>,
    store_of: &mut dyn FnMut(&Digest) -> Option<&'s Store>,
) -> io::Result<u64> {
    let level = |_| wire.level.clamp(0, crate::remote::xfer::LEVEL_MAX);
    let enc = Encoding {
        level: &level,
        threads: send_threads(state, wire.threads),
        bases: Some(bases),
    };
    let moved = xfer::send(
        list,
        &mut |i| {
            let d = &list[i].0;
            match store_of(d).map(|s| s.open_blob(d)) {
                Some(Ok(f)) => Ok(Some(Box::new(f) as Box<dyn io::Read>)),
                None => Ok(None),
                Some(Err(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Some(Err(e)) => Err(e),
            }
        },
        false,
        &enc,
        &mut |f| conn.send(&PeerReply::of_frame(f)),
    )?;
    Ok(moved.plain)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::{Config, Paths};
    use crate::daemon::server::Options;
    use crate::protocol::{read_frame, write_frame};

    fn state(tweak: impl FnOnce(&mut Options)) -> (tempfile::TempDir, State) {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("state");
        let paths = Paths {
            socket: dir.join("d.sock"),
            config_file: td.path().join("none.toml"),
            dir,
        };
        let mut opts = Options::for_paths(&paths);
        tweak(&mut opts);
        let cfg = Config {
            cores: Some(5),
            serve_slots: Some(3),
            ..Config::default()
        };
        let st = State::new(&paths, cfg, opts);
        (td, st)
    }

    /// The link identity is the test override if set (see `welcome_link_override`);
    /// otherwise this machine's, as `state.peer_link` computes it.
    #[test]
    fn welcome_link_is_peer_link() {
        let (_td, st) = state(|_| {});
        assert!(st.peer_link.last().is_none());
        let w = welcome(&st);
        assert_eq!(w.slots, 3, "the serve slots free now");
        assert_eq!(w.node, st.node);
        assert_eq!(w.protocol, PEER_PROTOCOL);
        let computed = st.peer_link.last().expect("computed on first use");
        assert_eq!(w.link, computed.as_ref().map(|(_, id)| id.clone()));
        let dev = computed
            .as_ref()
            .map(|(d, _)| d.display().to_string())
            .filter(|d| !d.is_empty());
        assert_eq!(
            w.developer_dir, dev,
            "doctor shows the peer's developer dir"
        );
    }

    /// A platform without developer dirs advertises none, not an empty one.
    #[test]
    fn no_developer_dir_is_none() {
        use std::path::Path;
        assert_eq!(advertised_developer_dir(Some(Path::new(""))), None);
        assert_eq!(advertised_developer_dir(None), None);
        assert_eq!(
            advertised_developer_dir(Some(Path::new("/opt/dev"))),
            Some("/opt/dev".to_string())
        );
    }

    #[cfg(feature = "test-hooks")]
    #[test]
    fn welcome_link_override() {
        let id = crate::remote::linkid::LinkIdentity {
            cc: "clang-0".into(),
            ld: "ld-0".into(),
            sdk_version: "1.0".into(),
            os_build: "X".into(),
        };
        let (_td, st) = state(|o| {
            o.hooks.set_link_identity(id.clone());
        });
        let w = welcome(&st);
        assert_eq!(w.link, Some(id));
        assert!(
            st.peer_link.last().is_none(),
            "the override is not computed"
        );
    }

    /// `Welcome.slots` is what a client can get now: free remote capacity, capped by the
    /// serve slots and by the free tokens.
    #[test]
    fn welcome_slots_are_remote_available() {
        use crate::daemon::slots::Kind;
        let (_td, st) = state(|_| {});
        let _r = st.admission.try_acquire(Kind::Remote).unwrap();
        assert_eq!(welcome(&st).slots, 2);
        let _l: Vec<_> = (0..3)
            .map(|_| st.admission.try_acquire(Kind::Local).unwrap())
            .collect();
        assert_eq!(welcome(&st).slots, 1, "one token left");
    }

    /// A requester that leads a unit here (this node holds a stand-in lease for
    /// it) and then goes silent (its machine asleep, crashed or cut off, or its daemon hung
    /// behind a live ssh) loses its session within its effective `peer_stale`, so the
    /// stand-in drops and this node's followers compile, whether or not this node has a
    /// session of its own to that requester.
    #[test]
    fn silent_requester_loses_its_stand_ins() {
        use crate::daemon::flight::Role;
        use crate::protocol::write_frame;
        use crate::sys::net::UnixStream;
        let (_td, st) = state(|o| o.peer_stale = Duration::from_millis(1000));
        join_farm(&st, [7; 32]);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, st.opts.peer_heartbeat, st.opts.stall).unwrap();
        let (tx, rx) = mpsc::channel();
        let key = [2; 32];
        std::thread::scope(|s| {
            let st = &st;
            s.spawn(move || {
                tx.send(
                    control(
                        st,
                        conn,
                        [7; 16],
                        [7; 32],
                        Arrival::default(),
                        Metered::default(),
                    )
                    .is_ok(),
                )
                .unwrap()
            });
            let join = PeerMsg::Join {
                id: 1,
                prekey: [1; 32],
                key,
            };
            write_frame(&mut &ours, &join).unwrap();
            loop {
                match read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                    PeerReply::Joined { id: 1, role } => {
                        assert_eq!(role, JoinRole::Lead);
                        break;
                    }
                    _ => continue,
                }
            }
            for _ in 0..15 {
                write_frame(
                    &mut &ours,
                    &PeerMsg::Alive {
                        metered: false,
                        building: true,
                        summary: None,
                        relayed: None,
                        seq: 0,
                        held_us: 0,
                    },
                )
                .unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(rx.try_recv().is_err(), "a live requester keeps its session");
            assert!(matches!(
                st.flights.join(key, crate::key::Roots::default()),
                Role::Follower(_)
            ));
            let ended = rx.recv_timeout(Duration::from_secs(15));
            let _ = ours.shutdown(std::net::Shutdown::Both);
            assert_eq!(ended, Ok(true), "the silent requester's session ended");
            assert!(
                matches!(
                    st.flights.join(key, crate::key::Roots::default()),
                    Role::Leader(_)
                ),
                "its stand-in dropped: a follower here leads"
            );
        });
    }

    /// A client that says it builds nothing hears seldom, and each `Load` says when the next one
    /// comes; one that starts to build gets a `Load` at once, however long the wait still was.
    #[test]
    fn loads_come_seldom_until_the_client_builds() {
        use crate::protocol::write_frame;
        use crate::sys::net::UnixStream;
        // So long that only a `Load` out of turn can come after the first.
        let every = Duration::from_secs(600);
        let (_td, st) = state(|o| {
            o.load_every = every;
            o.peer_stale = every * 100;
        });
        join_farm(&st, [7; 32]);
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let conn = PeerConn::new(theirs, st.opts.peer_heartbeat, st.opts.stall).unwrap();
        std::thread::scope(|s| {
            let st = &st;
            s.spawn(move || {
                let (a, m) = (Arrival::default(), Metered::default());
                control(st, conn, [7; 16], [7; 32], a, m)
            });
            let gap = || loop {
                if let PeerReply::Load(l) = read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                    break Duration::from_millis(l.every_ms.into());
                }
            };
            let say = |building: bool| {
                let alive = PeerMsg::Alive {
                    metered: false,
                    building,
                    summary: None,
                    relayed: None,
                    seq: 0,
                    held_us: 0,
                };
                write_frame(&mut &ours, &alive).unwrap();
            };
            assert_eq!(gap(), every, "often until the client has spoken");
            say(false);
            say(true);
            assert_eq!(gap(), every, "at once, and often from here");
            // Told of again, it is no news: no other `Load`.
            say(true);
            say(false);
            say(true);
            assert_eq!(gap(), every);
            assert!(st.peers.anyone_builds());
            let _ = ours.shutdown(std::net::Shutdown::Both);
        });
    }

    /// A `HasToolchain` whose answering thread can't start is still answered with
    /// its id (here, on the session's thread), never with a reply the client can't match to
    /// it, which would leave its request waiting until the session is lost.
    #[test]
    fn has_toolchain_answered_without_a_thread() {
        use crate::protocol::write_frame;
        use crate::toolchain::ToolchainId;
        let (_td, st) = state(|_| {});
        join_farm(&st, [7; 32]);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, st.opts.peer_heartbeat, st.opts.stall).unwrap();
        std::thread::scope(|s| {
            let st = &st;
            let session = s.spawn(move || {
                NO_ANSWER_THREAD.with(|c| c.set(true));
                control(
                    st,
                    conn,
                    [7; 16],
                    [7; 32],
                    Arrival::default(),
                    Metered::default(),
                )
                .is_ok()
            });
            let ask = PeerMsg::HasToolchain {
                id: 41,
                fingerprint: [0; 32],
                toolchain: ToolchainId {
                    release: "0.0.0-none".into(),
                    commit: "0000000".into(),
                    host: "nowhere".into(),
                },
            };
            write_frame(&mut &ours, &ask).unwrap();
            ours.set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let reply = loop {
                match read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                    PeerReply::Load(_) | PeerReply::Heartbeat => continue,
                    r => break r,
                }
            };
            write_frame(&mut &ours, &PeerMsg::Done).unwrap();
            let ended = session.join().unwrap();
            assert_eq!(
                reply,
                PeerReply::ToolchainAnswer {
                    id: 41,
                    have: false,
                    link_tools: Vec::new(),
                }
            );
            assert!(ended, "the session ended cleanly");
        });
    }

    /// A round trip is told in one `Load`, not again in those sent while the next echo is late.
    #[test]
    fn a_round_trip_is_told_once() {
        let echo = Echo::default();
        echo.sent(1);
        echo.answered(1, 0);
        assert!(echo.take() > 0);
        echo.sent(2);
        assert_eq!(echo.take(), 0);
    }

    /// A toolchain ask past the most a session has threads for is answered on the session's
    /// own thread, however long the others take.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn toolchain_asks_take_a_bounded_number_of_threads() {
        use crate::protocol::write_frame;
        use crate::toolchain::ToolchainId;
        use std::sync::{Condvar, Mutex};
        let (_td, st) = state(|_| {});
        join_farm(&st, [7; 32]);
        let go = Arc::new((Mutex::new(false), Condvar::new()));
        let held = go.clone();
        st.opts.hooks.on(
            HookPoint::ToolchainAsked,
            Arc::new(move || {
                let g = held.0.lock().unwrap();
                drop(held.1.wait_while(g, |go| !*go).unwrap());
            }),
        );
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = PeerConn::new(theirs, st.opts.peer_heartbeat, st.opts.stall).unwrap();
        std::thread::scope(|s| {
            let st = &st;
            s.spawn(move || {
                let (at, m) = (Arrival::default(), Metered::default());
                control(st, conn, [7; 16], [7; 32], at, m).unwrap();
            });
            let most = TOOLCHAIN_ASKS_MAX as u64;
            for id in 0..=most {
                let ask = PeerMsg::HasToolchain {
                    id,
                    fingerprint: [id as u8; 32],
                    toolchain: ToolchainId {
                        release: "0.0.0-none".into(),
                        commit: "0000000".into(),
                        host: "nowhere".into(),
                    },
                };
                write_frame(&mut &ours, &ask).unwrap();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let first = loop {
                match read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                    PeerReply::ToolchainAnswer { id, .. } => break Some(id),
                    _ if std::time::Instant::now() >= deadline => break None,
                    _ => {}
                }
            };
            *go.0.lock().unwrap() = true;
            go.1.notify_all();
            write_frame(&mut &ours, &PeerMsg::Done).unwrap();
            assert_eq!(first, Some(most), "answered while the others wait");
        });
    }

    /// A peer session past the cap for its member, or past the cap in all, is refused with
    /// the cap it reached; one that ends makes room.
    #[test]
    fn sessions_past_a_cap_are_refused() {
        use crate::daemon::sessions::Sessions;
        let (_td, mut st) = state(|_| {});
        st.peer_sessions = Sessions::with_caps(1, 2);
        join_farm(&st, [7; 32]);
        join_farm(&st, [8; 32]);
        let hello = |key: PublicKey| PeerHello {
            metered: false,
            version: "test".into(),
            node: crate::net::identity::node_of(&key),
            purpose: Purpose::Pull,
            port: 0,
            vpn: Default::default(),
            direct: Vec::new(),
        };
        let first = |s: &UnixStream| loop {
            // Refused by macOS once the other end is closed: what it wrote is still read.
            let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
            match read_frame::<_, PeerReply>(&mut &*s).unwrap() {
                PeerReply::Heartbeat => continue,
                r => break r,
            }
        };
        std::thread::scope(|sc| {
            let st = &st;
            let open = |key: PublicKey| {
                let (ours, theirs) = UnixStream::pair().unwrap();
                let h = sc.spawn(move || {
                    serve_peer(st, theirs, hello(key), key, Arrival::default()).is_ok()
                });
                let r = first(&ours);
                (ours, h, r)
            };
            let (a, a_done, r) = open([7; 32]);
            assert!(matches!(r, PeerReply::Welcome(_)), "{r:?}");
            let (_, _, r) = open([7; 32]);
            assert_eq!(
                r,
                PeerReply::Refuse(Refusal::Sessions {
                    cap: 1,
                    per_member: true
                })
            );
            assert!(r_text(&r).contains("1 sessions from this machine"), "{r:?}");
            let (_b, _, r) = open([8; 32]);
            assert!(matches!(r, PeerReply::Welcome(_)), "{r:?}");
            let (_, _, r) = open([9; 32]);
            assert_eq!(
                r,
                PeerReply::Refuse(Refusal::Sessions {
                    cap: 2,
                    per_member: false
                })
            );
            assert!(r_text(&r).contains("2 sessions in all"), "{r:?}");
            drop(a);
            assert!(a_done.join().unwrap());
            let (_a, _, r) = open([7; 32]);
            assert!(matches!(r, PeerReply::Welcome(_)), "{r:?}");
            assert_eq!(st.peer_sessions.count(&[7; 32]), (1, 2));
        });
    }

    fn join_farm(st: &State, key: PublicKey) {
        use crate::farm::members::{Body, How, Role};
        let (role, how) = (Role::Worker, How::Code);
        (st.membership.add(Body::Member { key, role, how })).unwrap();
    }

    /// A blob granted again is as new as any: others granted since don't push it out before the
    /// client pulls it, however long ago it was first granted.
    #[test]
    fn a_blob_granted_again_can_be_pulled() {
        let blob = |n: usize| -> Digest { *blake3::hash(&n.to_le_bytes()).as_bytes() };
        let (granted, me) = (Granted::default(), [1; 16]);
        granted.add(me, (0..GRANTS_MAX).map(blob));
        granted.add(me, [blob(0)]);
        granted.add(me, (GRANTS_MAX..2 * GRANTS_MAX - 1).map(blob));
        let has = |who: &NodeId, n: usize| !granted.of(who, [blob(n)].into_iter()).is_empty();
        assert!(has(&me, 0) && has(&me, GRANTS_MAX));
        assert!(!has(&[2; 16], 0), "another client's");
        granted.add(me, (2 * GRANTS_MAX..4 * GRANTS_MAX).map(blob));
        assert!(!has(&me, 0), "the old ones go");
    }

    /// With `serve_peers = false`, whose pulls are refused, no stored result is named: a client
    /// would open a session for each, for nothing.
    #[test]
    fn a_machine_that_serves_none_names_no_results() {
        use crate::sys::net::UnixStream;
        let (_td, st) = state(|_| {});
        join_farm(&st, [7; 32]);
        let store = st.stores.store_at(&st.opts.store_root).unwrap();
        let (prekey, key) = ([1; 32], [2; 32]);
        let found = Entry {
            outputs: Vec::new(),
            stdout: Vec::new(),
            stderr: Vec::new(),
            manifest: DepInfo::default(),
            dir_bound: false,
            compile_ms: 1,
            prekey: Some(prekey),
            unit: None,
            remote: false,
        };
        store.put(&key, &found).unwrap();
        store.add_manifest(&prekey, &found.manifest).unwrap();
        for (serve, some) in [(None, true), (Some(false), false)] {
            let mut cfg = (*st.cfg()).clone();
            cfg.serve_peers = serve;
            st.set_config(cfg, None);
            let (ours, theirs) = UnixStream::pair().unwrap();
            ours.set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let conn = PeerConn::new(theirs, st.opts.peer_heartbeat, st.opts.stall).unwrap();
            std::thread::scope(|s| {
                let st = &st;
                s.spawn(move || {
                    let (a, m) = (Arrival::default(), Metered::default());
                    control(st, conn, [7; 16], [7; 32], a, m)
                });
                write_frame(&mut &ours, &PeerMsg::Lookup { id: 1, prekey }).unwrap();
                write_frame(&mut &ours, &PeerMsg::Get { id: 2, key }).unwrap();
                let (mut listed, mut got) = (None, None);
                while listed.is_none() || got.is_none() {
                    match read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                        PeerReply::Manifests { list, .. } => listed = Some(!list.is_empty()),
                        PeerReply::EntryReply { entry, .. } => got = Some(entry.is_some()),
                        _ => {}
                    }
                }
                let _ = ours.shutdown(std::net::Shutdown::Both);
                assert_eq!((listed, got), (Some(some), Some(some)), "{serve:?}");
            });
        }
    }

    /// With `serve_peers = false` no client waits for this machine's own compile, as it would not
    /// get the result; for another client's it does.
    #[test]
    fn a_machine_that_serves_none_has_nobody_wait_for_it() {
        use crate::daemon::flight::Role;
        let (_td, st) = state(|_| {});
        join_farm(&st, [7; 32]);
        let mut cfg = (*st.cfg()).clone();
        cfg.serve_peers = Some(false);
        st.set_config(cfg, None);
        let (push, _pushed) = mpsc::channel();
        let mut held = HashMap::new();
        let mut ask = |node: NodeId, id: u64, key: Digest| {
            join(&st, node, id, &[1; 32], key, &push, &mut held)
        };
        let own = st.flights.join([2; 32], crate::key::Roots::default());
        assert!(matches!(own, Role::Leader(_)));
        assert_eq!(ask([7; 16], 1, [2; 32]), JoinRole::NotOwner);
        assert_eq!(ask([7; 16], 2, [3; 32]), JoinRole::Lead);
        assert_eq!(ask([8; 16], 3, [3; 32]), JoinRole::Wait);
    }

    /// A session opened by a member that has been removed since does nothing more, even one the
    /// removal did not end (it was not registered yet).
    #[test]
    fn a_removed_members_late_requests_are_refused() {
        let (_td, st) = state(|_| {});
        let key = [7; 32];
        let asks = [
            PeerMsg::Reattach {
                job: [1; 16],
                stdout_from: 0,
                stderr_from: 0,
            },
            PeerMsg::Offer {
                list: vec![([1; 32], 5)],
                proofs: Vec::new(),
            },
            PeerMsg::Pull {
                list: vec![([1; 32], 0)],
                wire: Wire::default(),
            },
        ];
        for (purpose, ask) in [Purpose::Job, Purpose::Push, Purpose::Pull]
            .into_iter()
            .zip(asks)
        {
            join_farm(&st, key);
            let (ours, theirs) = UnixStream::pair().unwrap();
            ours.set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let hello = PeerHello {
                metered: false,
                version: "test".into(),
                node: crate::net::identity::node_of(&key),
                purpose,
                port: 0,
                vpn: Default::default(),
                direct: Vec::new(),
            };
            let next = || loop {
                match read_frame::<_, PeerReply>(&mut &ours).unwrap() {
                    PeerReply::Heartbeat => continue,
                    r => break r,
                }
            };
            std::thread::scope(|sc| {
                sc.spawn(|| serve_peer(&st, theirs, hello, key, Arrival::default()));
                assert!(matches!(next(), PeerReply::Welcome(_)));
                (st.membership)
                    .add(crate::farm::members::Body::Remove { key })
                    .unwrap();
                write_frame(&mut &ours, &ask).unwrap();
                let r = next();
                assert!(
                    matches!(&r, PeerReply::Refuse(Refusal::Farm(_))),
                    "{purpose:?}: {r:?}"
                );
            });
        }
    }

    /// A daemon that is replaced waits for the jobs it has, but not for a session nothing was
    /// asked on, ends the control sessions, and takes no new job.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_daemon_that_is_replaced_ends_its_jobs_first() {
        let (_td, st) = state(|o| o.load_every = Duration::from_millis(50));
        let key = [7; 32];
        join_farm(&st, key);
        let (started, starts) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let gone = std::sync::Mutex::new(gone);
        let park = move || {
            let _ = started.send(());
            let _ = gone.lock().unwrap().recv();
        };
        st.opts.hooks.on(HookPoint::JobStarted, Arc::new(park));
        let hello = |purpose| PeerHello {
            metered: false,
            version: "test".into(),
            node: crate::net::identity::node_of(&key),
            purpose,
            port: 0,
            vpn: Default::default(),
            direct: Vec::new(),
        };
        let spec = crate::remote::proto::JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: vec![],
            cwd: "/w".into(),
            env: vec![],
            inputs: vec![],
            dirs: vec![],
            roots: vec![],
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Wire::default(),
            job: [0; 16],
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        std::thread::scope(|sc| {
            let open = |purpose| {
                let (ours, theirs) = UnixStream::pair().unwrap();
                ours.set_read_timeout(Some(Duration::from_secs(60)))
                    .unwrap();
                let (st, h) = (&st, hello(purpose));
                sc.spawn(move || serve_peer(st, theirs, h, key, Arrival::default()));
                let first = read_frame::<_, PeerReply>(&mut &ours).unwrap();
                assert!(matches!(first, PeerReply::Welcome(_)), "{first:?}");
                ours
            };
            let ctl = open(Purpose::Control);
            let idle = open(Purpose::Job);
            let job = open(Purpose::Job);
            assert_eq!(st.conns.len(), 0, "nothing was asked yet");
            write_frame(&mut &job, &PeerMsg::Job(spec)).unwrap();
            starts.recv_timeout(Duration::from_secs(60)).unwrap();
            st.conns.drain();
            assert!(!st.conns.wait_peers(Duration::from_millis(100)));
            // The client is told by the end of its control session.
            while read_frame::<_, PeerReply>(&mut &ctl).is_ok() {}
            go.send(()).unwrap();
            let answer = loop {
                match read_frame::<_, PeerReply>(&mut &job).unwrap() {
                    PeerReply::Heartbeat => continue,
                    r => break r,
                }
            };
            assert_eq!(answer, PeerReply::Refuse(Refusal::Busy));
            drop(job);
            assert!(st.conns.wait_peers(Duration::from_secs(60)));
            drop(idle);
        });
    }

    fn r_text(r: &PeerReply) -> String {
        match r {
            PeerReply::Refuse(r) => r.to_string(),
            other => format!("{other:?}"),
        }
    }

    /// A candidate whose `-vV` fails is run once, not once per connection.
    #[test]
    fn toolchain_id_failure_memoized() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let log = td.path().join("calls");
        let rustc = td.path().join("rustc");
        std::fs::write(
            &rustc,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(crate::toolchain::toolchain_id(&rustc).is_err());
        assert!(crate::toolchain::toolchain_id(&rustc).is_err());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "-vV\n");
    }

    /// A clippy job's fingerprint covers clippy-driver too: it finds the peer's toolchain as
    /// `[clippy-driver, rustc]`, a plain one as `[rustc]`. On a fake toolchain of
    /// its own, so it never skips (the real one may have no clippy-driver).
    #[test]
    fn clippy_fingerprint_finds_peer_toolchain() {
        use crate::sys::fs::PermissionsExt;
        use crate::toolchain::ToolchainOrigin;
        let fake = tempfile::tempdir().unwrap();
        let sysroot = fake.path().join("sysroot");
        let host_lib = sysroot.join("lib/rustlib/fake-host/lib");
        std::fs::create_dir_all(&host_lib).unwrap();
        std::fs::create_dir_all(sysroot.join("bin")).unwrap();
        std::fs::write(host_lib.join("libstd.rlib"), b"std1").unwrap();
        std::fs::write(sysroot.join("lib/librustc_driver-fake.dylib"), b"drv1").unwrap();
        // Shell builtins only: the tools run with nothing but `HOME`.
        let tool = |name: &str, body: &str| {
            let p = sysroot.join("bin").join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let rustc = tool(
            "rustc",
            "if [ \"$1\" = \"-vV\" ]; then\necho 'rustc 1.0.0 (abc 2020-01-01)'\n\
             echo 'binary: rustc'\necho 'commit-hash: abc'\necho 'host: fake-host'\n\
             echo 'release: 1.0.0'\nelse\necho \"${0%/bin/rustc}\"\nfi\n",
        );
        let driver = tool("clippy-driver", "echo 'clippy 0.1.0 (abc 2020-01-01)'\n");
        let id = crate::toolchain::toolchain_id(&rustc).unwrap();
        let list = vec![(
            ToolchainInfo {
                id: id.clone(),
                origin: ToolchainOrigin::Other,
            },
            rustc.clone(),
        )];
        // The client invokes clippy-driver from elsewhere (cargo's bin dir, say).
        let td = tempfile::tempdir().unwrap();
        let elsewhere = td.path().join("clippy-driver");
        crate::sys::fs::symlink(&driver, &elsewhere).unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        let env = [("HOME".to_string(), home.display().to_string())];
        let client = ToolchainCache::new();
        let plain = client
            .get(std::slice::from_ref(&rustc), &env, &home)
            .unwrap();
        let clippy = client
            .get(&[elsewhere, rustc.clone()], &env, &home)
            .unwrap();
        assert_ne!(plain.fingerprint, clippy.fingerprint);

        let peer = ToolchainCache::new();
        let found = find_tools_in(&list, &peer, &clippy.fingerprint, &id, None, None)
            .expect("the clippy set");
        assert_eq!(found.0, [driver, rustc.clone()]);
        assert_eq!(found.1.fingerprint, clippy.fingerprint);
        assert_eq!(found.1.sysroot, plain.sysroot, "the job's sysroot");
        let found = find_tools_in(&list, &peer, &plain.fingerprint, &id, None, None)
            .expect("the plain set");
        assert_eq!(found.0, [rustc]);
        assert!(find_tools_in(&list, &peer, &[0; 32], &id, None, None).is_none());
        // Without the client's std sources it is still found.
        let like = Some([true, false]);
        assert!(find_tools_in(&list, &peer, &plain.fingerprint, &id, None, like).is_some());
    }

    /// Of two installs of one release that differ in their linker pieces alone (rustup's
    /// llvm-tools brings one), both are told of, and a job gets the one its client links with.
    #[cfg(unix)]
    #[test]
    fn a_job_that_links_gets_the_install_with_its_clients_pieces() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let install = |name: &str, pieces: &str| {
            let sysroot = td.path().join(name);
            let host = sysroot.join("lib/rustlib/fake-host");
            for d in [host.join("lib"), host.join("bin"), sysroot.join("bin")] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(host.join("lib/libstd.rlib"), "std").unwrap();
            std::fs::write(host.join("bin/rust-objcopy"), pieces).unwrap();
            std::fs::write(sysroot.join("lib/librustc_driver-fake.dylib"), "drv").unwrap();
            let rustc = sysroot.join("bin/rustc");
            let text = "#!/bin/sh\nif [ \"$1\" = \"-vV\" ]; then\necho 'rustc 1.0.0'\n\
                        echo 'binary: rustc'\necho 'commit-hash: abc'\necho 'host: fake-host'\n\
                        echo 'release: 1.0.0'\nelse\necho \"${0%/bin/rustc}\"\nfi\n";
            std::fs::write(&rustc, text).unwrap();
            std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            rustc
        };
        let (a, b, c) = (install("a", "1"), install("b", "2"), install("c", "2"));
        let id = crate::toolchain::toolchain_id(&a).unwrap();
        let info = || ToolchainInfo {
            id: id.clone(),
            origin: ToolchainOrigin::Other,
        };
        let list: Vec<_> = [&a, &b, &c].map(|r| (info(), r.clone())).into();
        let tcs = ToolchainCache::new();
        let of = |rustc: &PathBuf| {
            let env = [("HOME".to_string(), td.path().display().to_string())];
            (tcs.get(std::slice::from_ref(rustc), &env, td.path())).unwrap()
        };
        let (ta, tb) = (of(&a), of(&b));
        assert_eq!(ta.fingerprint, tb.fingerprint);
        assert_ne!(ta.link_tools, tb.link_tools);

        let fp = ta.fingerprint;
        let all = [ta.link_tools, tb.link_tools];
        assert_eq!(link_tools_in(&list, &tcs, &fp, &id), all, "each once");
        assert!(link_tools_in(&list, &tcs, &[0; 32], &id).is_empty());
        let found = |link| find_tools_in(&list, &tcs, &fp, &id, link, None).unwrap().0;
        assert_eq!(found(None), std::slice::from_ref(&a));
        assert_eq!(found(Some(ta.link_tools)), std::slice::from_ref(&a));
        assert_eq!(found(Some(tb.link_tools)), [b]);
        assert_eq!(found(Some([7; 32])), [a], "its refusal says why");
    }

    /// A rustup toolchain of another host with the client's release, commit and std for a
    /// target compiles for that target as the client's: its tools are the same apart from
    /// their host, and its std the same. Another std, commit or origin, or no std for the
    /// target: none. On fake toolchains (shell builtins only: the tools run with nothing but
    /// `HOME`).
    #[test]
    fn target_tools_found_on_another_host() {
        use crate::sys::fs::PermissionsExt;
        use crate::toolchain::ToolchainOrigin;
        let fake = tempfile::tempdir().unwrap();
        let make = |name: &str, host: &str, commit: &str, std: Option<&[u8]>| {
            let sysroot = fake.path().join(name);
            std::fs::create_dir_all(sysroot.join("bin")).unwrap();
            let host_lib = sysroot.join("lib/rustlib").join(host).join("lib");
            std::fs::create_dir_all(&host_lib).unwrap();
            std::fs::write(host_lib.join("libstd.rlib"), host).unwrap();
            std::fs::write(sysroot.join("lib/librustc_driver-fake.dylib"), host).unwrap();
            if let Some(std) = std {
                let lib = sysroot.join("lib/rustlib/target-a/lib");
                std::fs::create_dir_all(lib.join("self-contained")).unwrap();
                std::fs::write(lib.join("libstd.rlib"), std).unwrap();
                std::fs::write(lib.join("self-contained/crt1.o"), b"crt").unwrap();
            }
            let rustc = sysroot.join("bin/rustc");
            std::fs::write(
                &rustc,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"-vV\" ]; then\n\
                     echo 'rustc 1.0.0 ({commit} 2020-01-01)'\necho 'binary: rustc'\n\
                     echo 'commit-hash: {commit}'\necho 'host: {host}'\n\
                     echo 'release: 1.0.0'\nelse\necho \"${{0%/bin/rustc}}\"\nfi\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
            rustc
        };
        let client = make("client", "target-a", "abc", Some(b"std1"));
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        let env = [("HOME".to_string(), home.display().to_string())];
        let hc = crate::hashcache::HashCache::new();
        let tc = ToolchainCache::new().get(&[client], &env, &home).unwrap();
        let identity = crate::toolchain::target_identity(&tc, "target-a", &hc)
            .unwrap()
            .expect("the client has the std");
        let rustup = |toolchain: &str| ToolchainOrigin::Rustup {
            toolchain: toolchain.into(),
        };
        let listed = |rustc: PathBuf, origin: ToolchainOrigin| {
            let id = crate::toolchain::toolchain_id(&rustc).unwrap();
            (ToolchainInfo { id, origin }, rustc)
        };
        let peer = ToolchainCache::new();
        let find = |list: &[(ToolchainInfo, PathBuf)]| {
            find_target_tools_in(
                list,
                &peer,
                &hc,
                &tc.id(),
                false,
                ("target-a", &identity),
                None,
            )
        };
        let same = make("same", "host-b", "abc", Some(b"std1"));
        let found = find(&[listed(same.clone(), rustup("1.0.0-host-b"))]).expect("the same tools");
        assert_eq!(found.0, std::slice::from_ref(&same));
        assert_eq!(found.1.host, "host-b");
        assert_eq!(found.1.cross_base, tc.cross_base);
        assert_ne!(found.1.fingerprint, tc.fingerprint);
        assert!(
            find(&[listed(same.clone(), ToolchainOrigin::Other)]).is_none(),
            "not rustup's"
        );
        // Of two, the one with the client's std sources, wherever it is listed.
        let with_src = make("with-src", "host-b", "abc", Some(b"std1"));
        let src = fake.path().join("with-src/lib/rustlib/src/rust");
        std::fs::create_dir_all(src).unwrap();
        let both = [
            listed(same.clone(), rustup("1.0.0-host-b")),
            listed(with_src.clone(), rustup("stable-host-b")),
        ];
        for (like, tool) in [
            (None, &same),
            (Some([false; 2]), &same),
            (Some([true, false]), &with_src),
            (Some([true; 2]), &same),
        ] {
            let ids = ("target-a", &identity);
            let found = find_target_tools_in(&both, &peer, &hc, &tc.id(), false, ids, like);
            assert_eq!(found.unwrap().0, std::slice::from_ref(tool), "{like:?}");
        }
        let other_std = make("other-std", "host-b", "abc", Some(b"std2"));
        assert!(find(&[listed(other_std, rustup("a"))]).is_none());
        let no_std = make("no-std", "host-b", "abc", None);
        assert!(find(&[listed(no_std, rustup("b"))]).is_none());
        let other_commit = make("other-commit", "host-b", "def", Some(b"std1"));
        assert!(find(&[listed(other_commit, rustup("c"))]).is_none());
        // The clippy set only where there is a clippy-driver.
        let clippy = find_target_tools_in(
            &[listed(same, rustup("1.0.0-host-b"))],
            &peer,
            &hc,
            &tc.id(),
            true,
            ("target-a", &identity),
            None,
        );
        assert!(clippy.is_none());
    }

    /// The triple rustc itself names this host by (the toolchain building these
    /// tests targets the host), whatever its libc or ARM float ABI.
    #[test]
    fn host_triple_names_this_machine() {
        let t = host_triple();
        if cfg!(target_os = "macos") {
            assert!(t.ends_with("-apple-darwin"), "{t}");
        }
        if cfg!(target_env = "musl") {
            assert!(t.ends_with("-linux-musl"), "{t}");
        }
        let out = std::process::Command::new("rustc")
            .arg("-vV")
            .output()
            .unwrap();
        let vv = String::from_utf8_lossy(&out.stdout);
        let host = vv
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .expect("rustc -vV names its host");
        assert_eq!(t, host.trim());
    }
}
