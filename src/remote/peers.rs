//! The peers this daemon knows: one supervised link and one control session per member of
//! its farm, each peer's load and toolchain state, and the ownership view cross-machine
//! flights coordinate by.
//!
//! Nothing here polls. A peer's control session pushes `Load` every `load_every`; each
//! frame refreshes the peer and may wake a waiting compile. Config changes arrive through
//! [`Peers::reload`]. Requests on the control session are answered, or fail with [`Lost`] when
//! the session ends: EOF (the peer left or its connection closed), a read error, or no frame
//! for `peer_stale`.

use crate::Digest;
use crate::config::Config;
use crate::daemon::server::Options;
use crate::daemon::slots::Waker;
use crate::daemon::state::State;
use crate::depinfo::DepInfo;
use crate::farm::membership::PeerSpec;
use crate::hashcache::hex;
use crate::protocol::{Age, PeerStatus};
use crate::remote::basis::{Proof, Prover, StoreBases, marks_of};
use crate::remote::job_client::{EARLIER_MIN, held_rmeta};
use crate::remote::leaf::{self, Leaf};
use crate::remote::linkid::LinkIdentity;
use crate::remote::paths;
use crate::remote::proto::{
    Load, NodeId, PeerMsg, PeerReply, Purpose, Refusal, ToolchainInfo, Welcome, node_hex,
};
use crate::remote::transport::{
    self, AHEAD_FOR, AHEAD_MAX_SESSIONS, AHEAD_SESSIONS, ConnectError, Link, LinkOpts, LinkState,
    LinkTarget, PullError, Route, Session,
};
use crate::remote::xfer;
use crate::store::{Entry, Store};
use crate::toolchain::{LocalOnly, Toolchain};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak, mpsc};
use std::time::{Duration, Instant};

/// The node id a session that joins no flight says hello with. No peer has it: a
/// `Welcome` carrying it is not a peer's, and it never takes part in ownership.
const NO_NODE: NodeId = [0; 16];

/// The control session ended before the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lost;

/// Whether a peer can run a toolchain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolchainState {
    /// The peer has it, with this exact fingerprint: the only state `pick` accepts.
    Ready,
    /// `HasToolchain` is asked; no answer yet.
    Checking,
    /// The peer lacked it; the consented sync runs.
    Syncing,
    /// The peer can't run it; the text says why, with its fix.
    Unavailable(String),
    /// No peer can install it: this machine's toolchain is not a rustup one.
    LocalOnly(LocalOnly),
}

impl ToolchainState {
    /// As `status` shows it.
    fn text(&self) -> String {
        match self {
            ToolchainState::Ready => "ready".into(),
            ToolchainState::Checking => "checking".into(),
            ToolchainState::Syncing => "syncing".into(),
            ToolchainState::Unavailable(why) => why.clone(),
            ToolchainState::LocalOnly(l) => {
                format!(
                    "local only: this machine's {} cannot be installed there",
                    l.what
                )
            }
        }
    }
}

/// Why a toolchain sync did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncFail {
    /// The peer did not install it; the text says why, with its fix.
    Fix(String),
    /// No peer can install it: this machine's toolchain is not a rustup one.
    LocalOnly(LocalOnly),
}

impl From<String> for SyncFail {
    fn from(fix: String) -> SyncFail {
        SyncFail::Fix(fix)
    }
}

impl SyncFail {
    /// The peer's toolchain state after this failure.
    fn state(&self) -> ToolchainState {
        match self {
            SyncFail::Fix(fix) => ToolchainState::Unavailable(fix.clone()),
            SyncFail::LocalOnly(l) => ToolchainState::LocalOnly(l.clone()),
        }
    }
}

/// Asks a peer, as node `NodeId`, to install a local toolchain
/// (`remote::install::request`; tests inject a fake).
pub type Syncer = fn(&Link, NodeId, &Toolchain) -> Result<(), SyncFail>;

/// Asks a peer, as node `NodeId`, to install a local toolchain's release and add the std of
/// the target named (`remote::install::request_target`; tests inject a fake).
pub type TargetSyncer = fn(&Link, NodeId, &Toolchain, &str) -> Result<(), SyncFail>;

/// A toolchain of the same tools as a local one ([`Toolchain::cross_base`]) on a peer of any
/// host, with the same std for `target`: what a unit that links nothing needs there.
#[derive(Debug, PartialEq, Eq)]
pub struct Cross {
    pub tc: Arc<Toolchain>,
    /// The tools are `[clippy-driver, rustc]` (else `[rustc]`).
    pub clippy: bool,
    pub target: String,
    /// [`crate::toolchain::target_identity`] of `tc` and `target`.
    pub identity: Digest,
    /// The unit may also go to a peer that writes paths otherwise
    /// ([`crate::remote::crossing::PathFit::UnixOnWindows`]): its source paths are absolute and
    /// it has no code with debuginfo ([`crate::remote::job_client::crosses_path_style`]).
    pub any_style: bool,
    /// The unit may load proc-macros, which are built for this machine's host: only a peer of
    /// that host takes it.
    pub macros: bool,
}

/// What a peer must have to compile a unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Want {
    /// This machine's toolchain itself (its fingerprint): a peer of this machine's host.
    Toolchain(Arc<Toolchain>),
    /// The same tools with the same std for a target, on a peer of any host.
    Target(Arc<Cross>),
}

impl Want {
    /// What the peer's answer is kept by: the fingerprint, or the target identity.
    pub fn key(&self) -> Digest {
        match self {
            Want::Toolchain(tc) => tc.fingerprint,
            Want::Target(c) => c.identity,
        }
    }

    /// The local toolchain.
    pub fn tc(&self) -> &Arc<Toolchain> {
        match self {
            Want::Toolchain(tc) => tc,
            Want::Target(c) => &c.tc,
        }
    }

    /// A job's [`crate::remote::proto::JobSpec::cross`] for this want.
    pub fn cross_job(&self) -> Option<crate::remote::proto::CrossJob> {
        match self {
            Want::Toolchain(_) => None,
            Want::Target(c) => Some(crate::remote::proto::CrossJob {
                target: c.target.clone(),
                identity: c.identity,
            }),
        }
    }

    /// As logs and texts name it.
    fn label(&self) -> String {
        match self {
            Want::Toolchain(tc) => format!("toolchain {}", &hex(&tc.fingerprint)[..12]),
            Want::Target(c) => format!(
                "toolchain {} for {}",
                &hex(&c.tc.fingerprint)[..12],
                c.target
            ),
        }
    }
}

/// What a unit needs of each peer, by the peer's host: this machine's toolchain on a peer of
/// its host (`native`: the unit targets the host), else the target's ([`Cross`]: the unit may
/// go to a peer of any host). Neither: no peer takes it. A unit that `links` with the
/// toolchain's own linker pieces ([`crate::key::runs_link_tools`]) needs of a peer taking it
/// with `native` the same pieces too ([`PeerHandle::links_alike`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wants {
    pub native: Option<Arc<Toolchain>>,
    pub cross: Option<Arc<Cross>>,
    pub links: bool,
    /// Its outputs are bitcode, which only a peer from [`SCANS_BITCODE`] on checks for its own
    /// paths.
    pub bitcode: bool,
}

/// The first mmrc whose peers look for their own paths in bitcode ([`crate::bitscan`]).
const SCANS_BITCODE: &str = "1.2.0";

impl Wants {
    /// This machine's toolchain `tc` only.
    pub fn native(tc: Arc<Toolchain>) -> Wants {
        Wants {
            native: Some(tc),
            cross: None,
            links: false,
            bitcode: false,
        }
    }

    /// What the peer that sent `w` must have: `native` if it runs this toolchain's host's
    /// programs (natively, or emulated: [`Welcome::runs`]) or lists a toolchain of its
    /// identity, else `cross` if the peer writes paths as this machine does, or is a Windows
    /// peer and the unit may go to one ([`Cross::any_style`]); only one of this machine's host
    /// for a unit that may load macros ([`Cross::macros`]).
    pub fn for_peer(&self, w: &Welcome) -> Option<Want> {
        use crate::remote::crossing::{PathFit, path_fit};
        if self.bitcode && crate::farm::upgrade::compare(&w.version, SCANS_BITCODE).is_lt() {
            return None;
        }
        match &self.native {
            Some(tc)
                if w.host_triple == tc.host
                    || w.runs.contains(&tc.host)
                    || w.toolchains.iter().any(|t| t.id == tc.id()) =>
            {
                Some(Want::Toolchain(tc.clone()))
            }
            _ => (self.cross.clone())
                .filter(|c| !c.macros || w.host_triple == c.tc.host)
                .filter(|c| match path_fit(&c.tc.host, &w.host_triple) {
                    PathFit::Same => true,
                    PathFit::UnixOnWindows => c.any_style,
                    PathFit::Never => false,
                })
                .map(Want::Target),
        }
    }
}

/// The longest wait between connects to a peer refused at the hello for another protocol or
/// wire: one of the two may be upgraded at any time.
pub const REFUSED_RETRY: Duration = Duration::from_secs(15);

/// Upgrades the mmrc of a peer that speaks the older peer protocol given
/// (`farm::upgrade_exchange::over_link`; tests inject a fake).
pub type Upgrader = fn(&Link, u32) -> Result<(), String>;

/// What happened to one of our compiles on a peer, for its `status` counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerEvent {
    Compiled,
    Fallback,
    /// A session's bytes: on the wire, the plaintext of the blobs it moved, and the level
    /// the peer was asked to send at.
    Bytes {
        sent: u64,
        received: u64,
        plain_sent: u64,
        plain_received: u64,
        level: Option<i8>,
    },
}

/// Who owns a pre-key among this node and the member peers ([`Peers::owner`]).
#[derive(Debug)]
pub enum Owner {
    Me,
    Peer(PeerHandle),
    /// A member whose control session is down (it went down less than `member_grace` ago): a
    /// request to it fails at once, and the unit is placed here.
    Down(String),
}

/// The one thing that keeps a peer from taking a unit now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRoom {
    /// It is of another platform, and the unit links or loads a proc macro.
    OtherHost,
    /// No report of its load, or none for this long.
    Silent(Option<Duration>),
    /// The toolchain isn't ready there: its state.
    Toolchain(String),
    /// It links differently.
    Links,
    /// Compiles wait there for a slot.
    Queue(u32),
    /// Its slots are taken: in use, all, and jobs of ours it hasn't started.
    Slots { used: u32, total: u32, coming: u32 },
    /// Less memory free than the unit is predicted to need.
    Memory { needs_mb: u64, free_mb: u64 },
}

impl NoRoom {
    /// The word `mmrc top` shows.
    pub fn word(&self) -> &'static str {
        match self {
            NoRoom::OtherHost => "other platform",
            NoRoom::Toolchain(_) => "no toolchain",
            NoRoom::Links => "links here",
            _ => "no room",
        }
    }
}

impl std::fmt::Display for NoRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoRoom::OtherHost => write!(f, "another platform, and it links or loads a proc macro"),
            NoRoom::Silent(None) => write!(f, "has not said how busy it is yet"),
            NoRoom::Silent(Some(d)) => write!(f, "last said {} s ago how busy it is", d.as_secs()),
            NoRoom::Toolchain(s) => write!(f, "its toolchain there: {s}"),
            NoRoom::Links => write!(f, "links differently"),
            NoRoom::Queue(n) => write!(f, "{n} compiles wait there for a slot"),
            NoRoom::Slots {
                used,
                total,
                coming: 0,
            } => write!(f, "{used} of its {total} slots in use"),
            NoRoom::Slots {
                used,
                total,
                coming,
            } => write!(
                f,
                "{used} of its {total} slots in use, {coming} jobs on their way"
            ),
            NoRoom::Memory { needs_mb, free_mb } => {
                write!(f, "needs {needs_mb} MB of memory, {free_mb} MB free there")
            }
        }
    }
}

/// How attractive a peer is for a unit predicted to need `predicted` bytes: 0 while it has
/// compiles of its own queued, no token it could give us (`free`, which counts its own
/// compiles, less our `reserved` jobs it has not reported yet), or less memory headroom than
/// `predicted`; otherwise free × its `cores` / its serve slots in total, at least 1.
pub fn score(load: &Load, cores: u32, reserved: u32, predicted: u64) -> u32 {
    let free = load.free.saturating_sub(reserved);
    if load.queued > 0 || free == 0 || !roomy(load, predicted) {
        return 0;
    }
    let s = u64::from(free) * u64::from(cores) / u64::from(load.slots_total.max(1));
    u32::try_from(s).unwrap_or(u32::MAX).max(1)
}

/// Whether the peer has the memory for a unit predicted to need `predicted` bytes.
fn roomy(load: &Load, predicted: u64) -> bool {
    load.mem_headroom_mb.saturating_mul(1 << 20) >= predicted
}

/// Two machines finish a unit at about the same time when the later one takes at most this part
/// (an eighth) longer: less than the estimates are off by.
const SAME_TIME: u32 = 8;

/// What [`keep_big_free`] goes by of one machine.
#[derive(Clone, Copy, Debug)]
struct Size {
    /// Its RAM in bytes, once it said.
    ram: Option<u64>,
    slots: u32,
    /// Its slots that are free, less our jobs on their way.
    free: u32,
}

/// Which of the machines `near`, best first, that finish a unit at about the same time takes it.
/// The first, unless their RAM differs by half or more: then the first of the smallest ones the
/// unit is small enough for (it needs at most twice the RAM there is per slot) that have over a
/// quarter of their slots free. So a big machine keeps its memory for the units only it can take,
/// and a big unit doesn't fill a small machine.
fn keep_big_free(near: &[Size], predicted: u64) -> usize {
    let differ = |small: u64, big: u64| big / 3 >= small / 2;
    let rams = || near.iter().filter_map(|s| s.ram);
    let (Some(least), Some(most)) = (rams().min(), rams().max()) else {
        return 0;
    };
    if !differ(least, most) {
        return 0;
    }
    let takes = |s: &Size| {
        s.ram
            .is_some_and(|ram| predicted <= ram / u64::from(s.slots.max(1)) * 2)
            && u64::from(s.free) * 4 > u64::from(s.slots)
    };
    let Some(least) = (near.iter().filter(|s| takes(s)).filter_map(|s| s.ram)).min() else {
        return 0;
    };
    (near.iter())
        .position(|s| takes(s) && s.ram.is_some_and(|ram| !differ(least, ram)))
        .unwrap_or(0)
}

/// Highest score wins: the first 8 bytes (big-endian) of blake3(node ‖ prekey); equal scores go
/// to the smaller node id. Any order of `nodes` gives the same answer. No nodes: `[0; 16]`.
pub fn rendezvous(prekey: &Digest, nodes: &[NodeId]) -> NodeId {
    let score = |n: &NodeId| {
        let mut h = blake3::Hasher::new();
        h.update(n);
        h.update(prekey);
        let mut first = [0u8; 8];
        first.copy_from_slice(&h.finalize().as_bytes()[..8]);
        u64::from_be_bytes(first)
    };
    nodes
        .iter()
        .copied()
        .max_by(|a, b| score(a).cmp(&score(b)).then_with(|| b.cmp(a)))
        .unwrap_or(NO_NODE)
}

/// `"same"` if a unit linked here links the same under `peer`, else `"local: <local cc> vs
/// <peer cc>"` (`"local: peer has no link identity"`).
fn linking_text(local: &LinkIdentity, peer: Option<&LinkIdentity>) -> String {
    match peer {
        None => "local: peer has no link identity".into(),
        Some(p) if local.compatible(p).is_ok() => "same".into(),
        Some(p) => format!("local: {} vs {}", local.cc, p.cc),
    }
}

/// The control session as doctor shows it: the peer's `Welcome`, its refusal, or why there is
/// none.
fn session_text(st: &PeerState) -> String {
    match (&st.welcome, st.up, &st.error) {
        // The serve slots as the peer's last `Load` has them (what `status` shows); the
        // `Welcome`'s count until one came.
        (Some(w), true, _) => format!(
            "welcome: mmrc {} (peer protocol {}), {} cores, {} serve slots",
            w.version,
            w.protocol,
            w.cores,
            st.load.as_ref().map_or(w.slots, |(l, _)| l.slots_total)
        ),
        (_, _, Some(Failure::Incompatible(why))) => format!("refused: {why}"),
        (_, _, Some(Failure::Other(why))) => format!("none: {why}"),
        (Some(_), false, None) => "lost; reconnecting".into(),
        (None, _, None) => "none yet".into(),
    }
}

/// A unit is placed on a peer only by a `Load` at most this many `load_every` periods old (3 s
/// by default).
const PLACE_LOADS: u32 = 6;

/// A peer's timeouts, from the daemon's `Options`.
#[derive(Clone, Copy, Debug)]
struct Timeouts {
    /// Opening a session over the link.
    connect: Duration,
    /// The floor of a control session's effective `peer_stale` ([`effective_stale`]): with
    /// no frame for that long it is lost, and a `Load` that old is stale.
    stale: Duration,
    /// Its ceiling (`Options::peer_stale_max`).
    stale_max: Duration,
    /// How often the peer pushes `Load`.
    load_every: Duration,
    /// How often the peer's other paths are probed.
    probe_every: Duration,
    /// A peer whose session is down stays in the ownership set this long.
    member_grace: Duration,
    /// A pull with no frame this long fails.
    silence: Duration,
    /// Reconnecting a control session: first wait, doubling up to `backoff_max`.
    backoff: Duration,
    backoff_max: Duration,
    /// A consented upgrade of one peer runs at most this often.
    upgrade_every: Duration,
    /// The longest wait between connects while the peer refuses this mmrc at the hello
    /// ([`REFUSED_RETRY`]).
    refused_retry: Duration,
}

impl Timeouts {
    fn from_options(o: &Options) -> Timeouts {
        Timeouts {
            connect: o.peer_connect,
            stale: o.peer_stale,
            stale_max: o.peer_stale_max,
            load_every: o.load_every,
            probe_every: o.path_probe_every,
            member_grace: o.member_grace,
            silence: o.remote_silence,
            backoff: o.peer_backoff,
            backoff_max: o.peer_backoff_max,
            upgrade_every: o.peer_upgrade_every,
            refused_retry: REFUSED_RETRY,
        }
    }
}

/// `Load` jitters kept per control session for its effective `peer_stale`.
pub const JITTER_SAMPLES: usize = 200;

/// A control session's effective `peer_stale`: 6 × the p99 of the `Load` jitters seen (each
/// `Load`'s inter-arrival less `load_every`; the last [`JITTER_SAMPLES`]), clamped to
/// [`floor`, `ceiling`] (a hiccup never makes a hung peer take minutes to notice). A spike
/// ages out: past 100 samples one is above the p99, and after [`JITTER_SAMPLES`] more it
/// has left the window. A `ceiling` below `floor` is `floor`.
pub fn effective_stale(
    floor: Duration,
    ceiling: Duration,
    jitters: &std::collections::VecDeque<Duration>,
) -> Duration {
    if jitters.is_empty() {
        return floor;
    }
    let mut v: Vec<Duration> = jitters.iter().copied().collect();
    v.sort_unstable();
    // The nearest-rank p99.
    let rank = (v.len() * 99).div_ceil(100).max(1);
    v[rank - 1].saturating_mul(6).min(ceiling).max(floor)
}

/// What every peer shares: the capacity wakers, the syncer and the upgrader, the upgrades so
/// far (by host: they outlive a reload that restarts the peer), and the control sessions
/// peers opened to us.
struct Shared {
    wakers: Mutex<Wakers>,
    /// How often a peer connected so far, and the wakers of the compiles waiting for the next
    /// one that does ([`Peers::on_connect`]).
    came_up: AtomicU64,
    comers: Mutex<Wakers>,
    syncer: Mutex<Syncer>,
    target_syncer: Mutex<TargetSyncer>,
    upgrader: Mutex<Upgrader>,
    upgrades: Mutex<HashMap<String, UpgradeRec>>,
    served: Mutex<Served>,
    /// The daemon (its farm book: summaries go both ways on each control session).
    state: Mutex<Option<Weak<State>>>,
    /// Each peer node's toolchains last found `Ready` under its build (a leaf lock).
    ready: Mutex<ReadyBook>,
    hosts: Mutex<HostBook>,
    /// When job sessions were last opened ahead for a build ([`Peers::building`]).
    build: Mutex<Option<Instant>>,
    /// When a build here last asked for a unit, and when a client last said that it builds.
    asked: Mutex<Option<Instant>>,
    client_built: Mutex<Option<Instant>>,
    /// The ways out to the peers, with their uploads.
    uplinks: crate::remote::uplink::Uplinks,
}

/// A build goes on for this long after its last request: no other came sooner, so the next one
/// starts it again.
const BUILD_QUIET: Duration = Duration::from_secs(10);

/// Whether `at` is within [`BUILD_QUIET`].
fn lately(at: &Mutex<Option<Instant>>) -> bool {
    let at = *at.lock().unwrap_or_else(|p| p.into_inner());
    at.is_some_and(|t| t.elapsed() < BUILD_QUIET)
}

/// How long after `l` the peer's next `Load` comes; `own`: this machine's `load_every`.
fn gap_after(l: &Load, own: Duration) -> Duration {
    match l.every_ms {
        0 => own,
        ms => Duration::from_millis(ms.into()),
    }
}

/// `<state dir>/<READY_FILE>`: each peer node's toolchains last found `Ready`, and the mmrc
/// build the node ran then, so a first session to that node running that build after a
/// restart uses them at once and asks about them again.
pub const READY_FILE: &str = "peer-toolchains";

/// [`READY_FILE`]'s kind ([`crate::daemon::keep`]); a toolchain not found `Ready` again
/// within its `max_age` is dropped.
const READY_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 5,
    format: 2,
    max_age: Duration::from_secs(30 * 86_400),
};

/// Toolchains the book keeps per peer node at most.
const READY_PER_NODE: usize = 256;

/// A `Ready` already in the book is written again only once it is this old.
const READY_REFRESH: u64 = 86_400;

/// Each peer node's toolchains last found `Ready`, and when (seconds since the epoch), under
/// the mmrc build it ran then: in memory, read from [`READY_FILE`] once the daemon's state dir
/// is known.
#[derive(Debug, Default)]
struct ReadyBook {
    loaded: bool,
    nodes: HashMap<NodeId, NodeReady>,
    dirty: bool,
}

/// One peer node's toolchains found `Ready` while it ran mmrc `build` (`""` not known).
#[derive(Debug, Default)]
struct NodeReady {
    build: String,
    fps: HashMap<Digest, u64>,
}

/// `<state dir>/<HOSTS_FILE>`: what each peer node said it is and runs, so a machine that is
/// away after a restart is still known for one of its platform.
pub const HOSTS_FILE: &str = "peer-hosts";

/// [`HOSTS_FILE`]'s kind; a node not connected for its `max_age` is dropped.
const HOSTS_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 12,
    format: 1,
    max_age: Duration::from_secs(30 * 86_400),
};

/// A peer whose session was lost no longer ago is taken to connect again: its daemon restarts,
/// or the network blinked.
const BACK_WITHIN: Duration = Duration::from_secs(60);
/// So is one never connected since this daemon started, for this long: less, as it may be off.
const FIRST_WITHIN: Duration = Duration::from_secs(30);

/// What a peer node said of itself in its last `Welcome`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct NodeHost {
    host: String,
    runs: Vec<String>,
    takes_commands: bool,
    /// When (seconds since the epoch).
    at: u64,
}

/// [`NodeHost`]s by node: in memory, read from [`HOSTS_FILE`] once the daemon's state dir is
/// known, and written there as they change.
#[derive(Debug, Default)]
struct HostBook {
    loaded: bool,
    nodes: HashMap<NodeId, NodeHost>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How a refused peer's state says that this machine is upgrading it now.
pub const UPGRADING: &str = "upgrading mmrc on";

/// The length of the waker list at which [`Peers::on_capacity`] first drops the wakers whose
/// ticket no longer waits.
const WAKERS_PRUNE_AT: usize = 64;

/// The compiles waiting for a peer's capacity ([`Peers::on_capacity`]), and the length at
/// which the next registration drops those no longer waiting: twice the waiting ones after
/// each prune (at least [`WAKERS_PRUNE_AT`]), so a prune costs O(1) per registration however
/// many wait, not the whole list each time, and the list stays under
/// twice the waiting compiles plus [`WAKERS_PRUNE_AT`].
struct Wakers {
    list: Vec<Waker>,
    prune_at: usize,
}

impl Wakers {
    fn new() -> Wakers {
        Wakers {
            list: Vec::new(),
            prune_at: WAKERS_PRUNE_AT,
        }
    }

    /// Register `w`, dropping first the wakers no longer waiting if the list is due.
    fn push(&mut self, w: Waker) {
        if self.list.len() >= self.prune_at {
            self.list.retain(Waker::pending);
            self.prune_at = WAKERS_PRUNE_AT.max(2 * self.list.len());
        }
        self.list.push(w);
    }

    /// Every waker registered, leaving none.
    fn take(&mut self) -> Vec<Waker> {
        self.prune_at = WAKERS_PRUNE_AT;
        std::mem::take(&mut self.list)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.list.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

/// The sessions peers opened to this daemon, by the peer's node: each one's stream, to end it
/// when the peer is removed from the farm, and a control session when our own session to that
/// peer is lost.
#[derive(Default)]
struct Served {
    next: u64,
    by_node: HashMap<NodeId, Vec<ServedSession>>,
}

struct ServedSession {
    id: u64,
    control: bool,
    stream: crate::sys::net::UnixStream,
}

/// Registers a session a peer opened to us ([`Peers::serving`]) until dropped.
pub struct ServedGuard {
    shared: Arc<Shared>,
    node: NodeId,
    id: u64,
}

impl Drop for ServedGuard {
    fn drop(&mut self) {
        let mut g = self.shared.served.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(v) = g.by_node.get_mut(&self.node) {
            v.retain(|s| s.id != self.id);
            if v.is_empty() {
                g.by_node.remove(&self.node);
            }
        }
    }
}

impl Shared {
    /// The daemon, while it runs.
    fn state(&self) -> Option<Arc<State>> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    fn build(&self) -> MutexGuard<'_, Option<Instant>> {
        self.build.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether this machine builds: a request is open, or one came within [`BUILD_QUIET`].
    fn building_here(&self) -> bool {
        lately(&self.asked) || self.state().is_some_and(|st| st.conns.len() > 0)
    }

    /// The ready book, read from the state dir the first time it is known.
    fn ready_book(&self) -> MutexGuard<'_, ReadyBook> {
        let dir = self.state().map(|st| st.paths.dir.clone());
        let mut g = self.ready.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = dir.filter(|_| !g.loaded) {
            g.loaded = true;
            let rows: Vec<(NodeId, String, Digest, u64)> =
                crate::daemon::keep::load(&dir.join(READY_FILE), READY_KIND).unwrap_or_default();
            let oldest = now_secs().saturating_sub(READY_KIND.max_age.as_secs());
            for (node, build, fp, at) in rows.into_iter().filter(|r| r.3 >= oldest) {
                let n = g.nodes.entry(node).or_insert_with(|| NodeReady {
                    build: build.clone(),
                    fps: HashMap::new(),
                });
                if n.build == build && n.fps.len() < READY_PER_NODE {
                    let t = n.fps.entry(fp).or_insert(at);
                    *t = (*t).max(at);
                }
            }
        }
        g
    }

    /// The host book, read from the state dir the first time it is known.
    fn host_book(&self) -> MutexGuard<'_, HostBook> {
        let dir = self.state().map(|st| st.paths.dir.clone());
        let mut g = self.hosts.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = dir.filter(|_| !g.loaded) {
            g.loaded = true;
            let rows: Vec<(NodeId, NodeHost)> =
                crate::daemon::keep::load(&dir.join(HOSTS_FILE), HOSTS_KIND).unwrap_or_default();
            let oldest = now_secs().saturating_sub(HOSTS_KIND.max_age.as_secs());
            for (node, n) in rows.into_iter().filter(|(_, n)| n.at >= oldest) {
                g.nodes.entry(node).or_insert(n);
            }
        }
        g
    }

    /// Peer `w.node` connected and said `w`: kept, and written to the state dir when it is new
    /// or a day old.
    fn note_host(&self, w: &Welcome) {
        let n = NodeHost {
            host: w.host_triple.clone(),
            runs: w.runs.clone(),
            takes_commands: w.takes_commands,
            at: now_secs(),
        };
        let rows: Vec<(NodeId, NodeHost)> = {
            let mut g = self.host_book();
            let fresh = |old: &NodeHost| {
                let same = NodeHost {
                    at: old.at,
                    ..n.clone()
                };
                *old == same && n.at.saturating_sub(old.at) < READY_REFRESH
            };
            if g.nodes.get(&w.node).is_some_and(fresh) {
                return;
            }
            g.nodes.insert(w.node, n);
            g.nodes.iter().map(|(k, v)| (*k, v.clone())).collect()
        };
        let Some(st) = self.state() else { return };
        let path = st.paths.dir.join(HOSTS_FILE);
        if let Err(e) = crate::daemon::keep::save(&path, HOSTS_KIND, &rows) {
            tracing::debug!("writing {}: {e}", path.display());
        }
    }

    /// The toolchains peer `node` had `Ready` lately while it ran mmrc `build`, here or in an
    /// earlier daemon's life; none if it ran another build then.
    fn kept_ready(&self, node: &NodeId, build: &str) -> Vec<Digest> {
        (self.ready_book().nodes.get(node))
            .filter(|n| n.build == build)
            .map(|n| n.fps.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Peer `node`, running mmrc `build`, answered `s` about toolchain `fp`: a `Ready` is
    /// kept (what it had ready under another build is forgotten), a refusal forgets it.
    fn note_toolchain(&self, node: NodeId, build: &str, fp: Digest, s: &ToolchainState) {
        let mut g = self.ready_book();
        let now = now_secs();
        match s {
            ToolchainState::Ready => {
                let n = g.nodes.entry(node).or_default();
                if n.build != build {
                    n.build = build.to_string();
                    n.fps.clear();
                }
                let stale =
                    (n.fps.get(&fp)).is_none_or(|&at| now.saturating_sub(at) >= READY_REFRESH);
                if stale && (n.fps.len() < READY_PER_NODE || n.fps.contains_key(&fp)) {
                    n.fps.insert(fp, now);
                    g.dirty = true;
                }
            }
            ToolchainState::Unavailable(_) | ToolchainState::LocalOnly(_) => {
                if (g.nodes.get_mut(&node))
                    .is_some_and(|n| n.build == build && n.fps.remove(&fp).is_some())
                {
                    g.dirty = true;
                }
            }
            ToolchainState::Checking | ToolchainState::Syncing => {}
        }
    }

    /// Write the ready book to the state dir if it changed since it was last written.
    fn save_ready(&self) {
        let Some(st) = self.state() else { return };
        let rows: Vec<(NodeId, String, Digest, u64)> = {
            let mut g = self.ready_book();
            if !g.dirty {
                return;
            }
            g.dirty = false;
            (g.nodes.iter())
                .flat_map(|(node, n)| {
                    (n.fps.iter()).map(move |(fp, at)| (*node, n.build.clone(), *fp, *at))
                })
                .collect()
        };
        let path = st.paths.dir.join(READY_FILE);
        if let Err(e) = crate::daemon::keep::save(&path, READY_KIND, &rows) {
            self.ready_book().dirty = true;
            tracing::debug!("writing {}: {e}", path.display());
        }
    }

    /// Our control session to peer `node` was lost: end every session it opened to us (the
    /// liveness of the peer, from a real signal: its `Load`s stopped, or our link to it
    /// went down). Their stand-in leases drop, and the followers here compile.
    fn end_served(&self, node: NodeId) {
        let g = self.served.lock().unwrap_or_else(|p| p.into_inner());
        // Its control sessions: jobs and transfers have a liveness of their own.
        let of_node = g.by_node.get(&node).into_iter().flatten();
        for s in of_node.filter(|s| s.control) {
            crate::sys::net::end(&s.stream);
        }
    }

    /// End every session opened to us by a node `member` says is no longer one; a control
    /// session ends itself, at its next `Load`, once it has told the peer.
    fn end_served_unless(&self, member: impl Fn(&NodeId) -> bool) {
        let g = self.served.lock().unwrap_or_else(|p| p.into_inner());
        for s in (g.by_node.iter())
            .filter(|(n, _)| !member(n))
            .flat_map(|(_, v)| v)
            .filter(|s| !s.control)
        {
            crate::sys::net::end(&s.stream);
        }
    }

    /// Wake every registered compile once (each registers again if it goes on waiting).
    fn wake_all(&self) {
        let woken = self.wakers.lock().unwrap_or_else(|p| p.into_inner()).take();
        for w in woken {
            w.wake();
        }
    }

    /// A peer connected (the first `Load` of its session): wake the compiles waiting for one.
    fn came(&self) {
        self.came_up.fetch_add(1, Ordering::SeqCst);
        let woken = self.comers.lock().unwrap_or_else(|p| p.into_inner()).take();
        for w in woken {
            w.wake();
        }
    }
}

/// What a control session does about farm records that differ from its peer's.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    /// Compare them group by group, and exchange the ones that differ.
    Compare,
    /// Send all of them.
    All,
}

/// How long a session's two ends have said different farm digests.
struct Apart {
    /// `Load`s in a row that differed.
    loads: u32,
    /// The digests (theirs, ours) last compared at, and the `Load`s since that said the same.
    at: Option<([u8; 32], [u8; 32])>,
    since: u32,
}

impl Default for Apart {
    /// A new session compares at its first `Load`: nothing sent on it is under way.
    fn default() -> Apart {
        Apart {
            loads: 1,
            at: None,
            since: 0,
        }
    }
}

impl Apart {
    /// `Load`s after a comparison that didn't end the difference before all records go.
    const ALL_AFTER: u32 = 6;

    /// A `Load` said `theirs` while our digest is `ours`. A new record is pushed as it is
    /// signed, so one `Load` that differs may only have crossed it.
    fn step(&mut self, theirs: [u8; 32], ours: [u8; 32]) -> Step {
        if theirs == ours {
            self.loads = 0;
            return Step::Wait;
        }
        self.loads += 1;
        if self.at != Some((theirs, ours)) {
            if self.loads < 2 {
                return Step::Wait;
            }
            self.at = Some((theirs, ours));
            self.since = 0;
            return Step::Compare;
        }
        self.since += 1;
        if self.since == Self::ALL_AFTER {
            Step::All
        } else {
            Step::Wait
        }
    }
}

/// The last consented upgrade of one peer: when it started, and how it ended (`None`: under
/// way).
#[derive(Clone, Debug)]
struct UpgradeRec {
    at: Instant,
    outcome: Option<Result<(), String>>,
    /// When `outcome` came.
    ended: Option<Instant>,
}

/// How an upgrade the control thread may wait for ends.
type UpgradeDone = mpsc::Receiver<Result<(), String>>;

/// Why the last control connect failed.
#[derive(Clone, Debug)]
enum Failure {
    /// The peer refused, or is no peer at all; the text says why.
    Incompatible(String),
    Other(String),
}

impl Failure {
    fn text(&self) -> &str {
        match self {
            Failure::Incompatible(m) | Failure::Other(m) => m,
        }
    }
}

/// One member of the farm.
///
/// Locks: `st`, `link`, `model`, `last_probe` and `held_for` are leaf locks ([`crate::remote::leaf`]):
/// each is taken alone, and nothing else is locked or called while one is held. What needs
/// two of them reads one, lets it go, then takes the other. `syncing` is held across a whole
/// sync and is taken before `st`, never under it. [`Peers`]' registry lock is a leaf too: the
/// peer list is copied out of it before any peer's lock is taken.
struct Peer {
    spec: PeerSpec,
    /// Since when this daemon connects to it.
    since: Instant,
    /// The link to the peer (a leaf lock).
    link: Mutex<Option<Arc<Link>>>,
    /// Our node id.
    node: NodeId,
    t: Timeouts,
    /// The control session's state (a leaf lock).
    st: Mutex<PeerState>,
    shared: Arc<Shared>,
    /// Syncs to this peer run one at a time (taken before `st`, never under a leaf lock).
    syncing: Mutex<()>,
    /// Notified (with `st`) when a sync ends: checks that found it under way wait on it.
    sync_done: Condvar,
    compiles: AtomicU64,
    fallbacks: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    plain_sent: AtomicU64,
    plain_received: AtomicU64,
    /// The level the last job asked the peer to send at, plus 1 (0: none yet).
    level: std::sync::atomic::AtomicU8,
    /// What a job here costs beyond its compile, and its speed against this machine
    /// ([`PeerModel`]; a leaf lock).
    model: Mutex<PeerModel>,
    /// When a job sent here was last lost with it, or its session went silent
    /// ([`PeerHandle::lost_lately`]; a leaf lock).
    lost_job: Mutex<Option<Instant>>,
    /// When a unit last went here whatever the planner said ([`PeerHandle::try_probe`]; a
    /// leaf lock).
    last_probe: Mutex<Option<Instant>>,
    /// The units here that wait for a slot there though another peer has room ([`Holding`]).
    held_for: Mutex<std::collections::BTreeSet<u64>>,
    /// The last request id given out on a control session to this peer: ids never repeat
    /// across its sessions, so a `Release` sent after the session that granted
    /// its `Lead` was lost names no stand-in of the next one.
    ids: Arc<AtomicU64>,
    /// The blobs the peer is known to hold ([`PeerHandle::holds`]).
    holds: Arc<crate::remote::holds::Holds>,
}

pub use crate::remote::estimate::{
    Finish, JobSample, Moves, OVERHEAD_HALF_LIFE, OVERHEAD_PRIOR, PeerModel, buffer, decayed,
    slot_wait, worth_waiting_for,
};

/// A unit that waits here for a slot on a full peer though another has room ([`slot_wait`],
/// [`worth_waiting_for`]): its place among the units that wait for that peer, so that each
/// counts those before it and the later ones take the other peer. It waits so for a while at
/// most, however the guesses turn out; dropped, it no longer does.
#[derive(Debug)]
pub struct Holding {
    id: u64,
    at: Mutex<Option<Arc<Peer>>>,
    until: Mutex<Option<Instant>>,
}

impl Default for Holding {
    fn default() -> Holding {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Holding {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            at: Mutex::new(None),
            until: Mutex::new(None),
        }
    }
}

impl Holding {
    /// The longest a unit waits for a full peer in all.
    const MOST: Duration = Duration::from_secs(60);

    /// How many units wait for `h` before this one.
    fn before(&self, h: &PeerHandle) -> u32 {
        let held = leaf::lock(&h.peer.held_for, "units held for a peer");
        held.range(..self.id).count() as u32
    }

    /// Wait for `h`, whose slot is expected in `wait`; false once it has waited twice as long
    /// as was expected when it began: then it goes where there is room.
    pub fn wait_for(&self, h: &PeerHandle, wait: Duration) -> bool {
        let now = Instant::now();
        let until = *(self.until.lock())
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert(now + (wait * 2).clamp(Duration::from_secs(1), Self::MOST));
        let to = (now < until).then(|| h.peer.clone());
        let held = to.is_some();
        self.set(to);
        held
    }

    /// It waits for no full peer now.
    pub fn release(&self) {
        self.set(None);
    }

    /// The host it waits for.
    pub fn host(&self) -> Option<String> {
        let at = self.at.lock().unwrap_or_else(|p| p.into_inner());
        at.as_ref().map(|p| p.host().to_string())
    }

    fn set(&self, to: Option<Arc<Peer>>) {
        let mut at = self.at.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(p) = at.take() {
            leaf::lock(&p.held_for, "units held for a peer").remove(&self.id);
        }
        if let Some(p) = &to {
            leaf::lock(&p.held_for, "units held for a peer").insert(self.id);
        }
        *at = to;
    }
}

impl Drop for Holding {
    fn drop(&mut self) {
        self.release();
    }
}

/// A peer with room gets a unit queued here at most this often whatever the planner says
/// (a probe that measures its overhead again).
pub const PROBE_EVERY: Duration = Duration::from_secs(60);
/// ... and this often over a way most jobs broke on: only jobs show that it is good again.
pub const PROBE_BROKEN_EVERY: Duration = Duration::from_secs(300);

/// How often a unit goes over `way` whatever the planner says; `None`: never.
fn probe_every(way: &crate::remote::paths::Way) -> Option<Duration> {
    if way.metered || way.degraded {
        None
    } else if way.probe_allowed() {
        Some(PROBE_EVERY)
    } else {
        Some(PROBE_BROKEN_EVERY)
    }
}

/// How often a control session looks for a better way to its peer.
pub const PREFER_EVERY: Duration = Duration::from_secs(2);

/// How a waited-for sync ended: the answer to set, or `None` if the session was lost.
type SyncEnd = Option<ToolchainState>;

/// Ends a sync whose thread unwinds (a panicking syncer), so no check waits forever.
struct SyncGuard<'a> {
    peer: &'a Peer,
    fp: Digest,
    armed: bool,
}

impl Drop for SyncGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let session = self.peer.lock().session;
            let why = "the toolchain sync stopped unexpectedly".to_string();
            self.peer.finish_sync(
                self.fp,
                SyncRec::Failed(why.into(), Ended::now(session)),
                session,
            );
        }
    }
}

/// Log `s`, the state of `what` ([`Want::label`]) on peer `host`.
fn log_toolchain(host: &str, what: &str, s: &ToolchainState) {
    match s {
        ToolchainState::Unavailable(why) => {
            tracing::warn!("peer {host}: {what} unavailable: {why}");
        }
        other => tracing::info!("peer {host}: {what} {}", other.text()),
    }
}

fn still_lacks(host: &str, what: &str) -> ToolchainState {
    ToolchainState::Unavailable(format!("synced, but {host} still lacks {what}"))
}

/// A sync stands this long; the next check after it that finds the peer lacking what it was
/// for syncs again.
pub const SYNC_RETRY: Duration = Duration::from_secs(10 * 60);
/// On a later control session such a sync stands only this long.
pub const SYNC_RETRY_NEW_SESSION: Duration = Duration::from_secs(60);

/// A toolchain sync to the peer.
#[derive(Debug)]
enum SyncRec {
    /// Under way: checks wait for it (`Peer::sync_done`) instead of asking the peer.
    Running,
    /// The syncer failed so.
    Failed(SyncFail, Ended),
    /// Done; the peer's answer when asked again after it (`None`: the session was lost).
    Done(Option<ToolchainState>, Ended),
}

/// When a sync ended, and the control session current then.
#[derive(Debug, Clone, Copy)]
struct Ended {
    session: u64,
    at: Instant,
}

impl Ended {
    fn now(session: u64) -> Ended {
        Ended {
            session,
            at: Instant::now(),
        }
    }
}

impl SyncRec {
    /// Whether a check on control session `session` that finds the peer lacking the toolchain
    /// syncs again: the sync ended (not as [`SyncFail::LocalOnly`]) [`SYNC_RETRY`] ago, or
    /// [`SYNC_RETRY_NEW_SESSION`] ago and on an earlier session. One that made it `Ready` too:
    /// the peer may have lost it since.
    fn stale(&self, session: u64, now: Instant) -> bool {
        let ended = match self {
            SyncRec::Running | SyncRec::Failed(SyncFail::LocalOnly(_), _) => return false,
            SyncRec::Failed(_, e) | SyncRec::Done(_, e) => e,
        };
        let age = now.saturating_duration_since(ended.at);
        age >= SYNC_RETRY || (session != ended.session && age >= SYNC_RETRY_NEW_SESSION)
    }
}

/// A reservation a `Load` may not show yet ([`PeerState::unseen`]).
#[derive(Clone, Copy, Debug)]
struct Unseen {
    /// The `load_epoch` at its job's admission there; `None` until then.
    admitted: Option<u64>,
    /// The bytes its unit is predicted to need.
    needs: u64,
}

#[derive(Default)]
struct PeerState {
    stopping: bool,
    /// The control session, while it is up.
    ctl: Option<Arc<Ctl>>,
    up: bool,
    /// The last `Welcome` (kept for `status` after the session ends).
    welcome: Option<Arc<Welcome>>,
    /// The mmrc build the peer's hello named on the last session (`""` if it named none).
    build: String,
    /// The peer's mmrc against this one's when it was last refused at the hello, until a
    /// connect ends otherwise (an older peer from a newer one is told apart by it, never by
    /// the state's text).
    refused: Option<Age>,
    /// The last `Load` of the session that is up, and when it came.
    load: Option<(Load, Instant)>,
    /// The peer's RAM in bytes, as its last summary said.
    ram: Option<u64>,
    /// This machine's end of the control session is metered.
    metered_here: bool,
    error: Option<Failure>,
    /// Counts control sessions: toolchain answers belong to the one they came on.
    session: u64,
    /// Toolchain answers of the current session: cleared when a session starts, so a fixed
    /// peer is asked again and a restarted one never keeps a stale `Ready`. A reload
    /// asks again about the settled ones and keeps those being checked or synced. Keyed by
    /// [`Want::key`].
    toolchains: HashMap<Digest, ToolchainState>,
    /// The linker pieces of the toolchains the peer said it has, by fingerprint
    /// ([`PeerReply::ToolchainAnswer`]).
    link_tools: HashMap<Digest, Vec<Digest>>,
    /// The target of each target identity among `toolchains` (status: the targets the peer
    /// compiles for).
    targets: HashMap<Digest, String>,
    /// Our reservations on the peer (status: `running`).
    reserved: u32,
    /// Those a `Load` may not show yet in its `slots_in_use`, by reservation id: until
    /// the peer admits the job (`Ready`, `None`), and then until [`SEEN_AFTER`] `Load`s more
    /// came (`Some(load_epoch)` at its admission). A `Load` that comes after a reservation may
    /// have been sent before its job reached the peer's admission.
    unseen: HashMap<u64, Unseen>,
    /// Those among them whose inputs are still being sent ([`Reservation::sending`]).
    sending: std::collections::HashSet<u64>,
    /// Numbers the reservations.
    next_reservation: u64,
    /// Counts `Load`s.
    load_epoch: u64,
    /// The last sync of each fingerprint that has one, across sessions (another starts only
    /// once it is stale: [`SyncRec::stale`]).
    synced: HashMap<Digest, SyncRec>,
    /// The toolchains whose linker pieces the peer was asked to complete
    /// ([`PeerHandle::complete_link_tools`]), once each.
    completed: std::collections::HashSet<Digest>,
    /// `Ready` answers a reload or a new session to the same peer asks again about: in use
    /// until the new answer comes (no local dip), asked by the next `ensure_toolchain`.
    recheck: std::collections::HashSet<Digest>,
    /// The most recent [`Want::key`] asked about.
    last_fp: Option<Digest>,
    /// When the last control session was lost (not stopped): the peer stays a member for
    /// `member_grace` after it.
    down_at: Option<Instant>,
    /// Control sessions lost so far.
    losses: u64,
    /// The last control session was left for being silent while another way to the peer was up,
    /// and nothing has answered or failed to since ([`Peer::answered`]).
    left_silent: bool,
    /// The session's effective `peer_stale` and the `Load` jitters it comes from.
    stale: Option<Duration>,
    jitters: std::collections::VecDeque<Duration>,
}

impl PeerState {
    /// Our reservations the last `Load` may not count yet ([`PeerState::unseen`]).
    #[cfg(test)]
    fn fresh(&self) -> u32 {
        u32::try_from(self.unseen.len()).unwrap_or(u32::MAX)
    }

    /// The slots our reservations the last `Load` may not count yet take of those it offers:
    /// one for each job the peer admitted; for one on its way there `share`, the part of a job
    /// that is its compile, so that enough are on their way to fill the slots; none for one
    /// whose inputs are still being sent (at most as many as it has slots), which would hold a
    /// slot idle for as long as that takes.
    fn coming(&self, share: f64) -> u32 {
        let admitted = self.admitted();
        let sending = self.sending.len();
        let slots = self
            .load
            .as_ref()
            .map_or(0, |(l, _)| l.slots_total as usize);
        let on_way = self.unseen.len() - admitted - sending;
        let n = admitted + sending.saturating_sub(slots);
        n as u32 + (on_way as f64 * share).ceil() as u32
    }

    /// Of our reservations the last `Load` may not count yet, those the peer admitted.
    fn admitted(&self) -> usize {
        (self.unseen.values())
            .filter(|u| u.admitted.is_some())
            .count()
    }

    /// The memory the jobs of [`PeerState::coming`] are predicted to take of what the `Load`
    /// says is free, counted as they are: whole once admitted, by `share` on their way, and not
    /// at all while their inputs are being sent.
    fn memory_coming(&self, share: f64) -> u64 {
        let (mut there, mut on_way) = (0u64, 0u64);
        for (id, u) in &self.unseen {
            if u.admitted.is_some() {
                there = there.saturating_add(u.needs);
            } else if !self.sending.contains(id) {
                on_way = on_way.saturating_add(u.needs);
            }
        }
        there.saturating_add((on_way as f64 * share) as u64)
    }

    /// The jobs that get a slot before one sent now and find none free: those of other clients
    /// waiting there, and ours on their way or waiting there (those still sending their inputs
    /// past as many as it has slots).
    fn waiting(&self) -> u32 {
        let Some((l, _)) = &self.load else { return 0 };
        let admitted = self.admitted() as u32;
        let sending = self.sending.len() as u32;
        let on_way = self.unseen.len() as u32 - admitted - sending;
        let before = l.others_waiting.unwrap_or(0) + on_way + sending.saturating_sub(l.slots_total);
        before.saturating_sub(l.free.saturating_sub(admitted))
    }

    /// Whether a job sent now may wait there for a slot: it takes jobs, has no compiles of its
    /// own waiting, and fewer jobs are before this one than its slots need to stay busy
    /// ([`buffer`]).
    fn may_wait(&self, share: f64) -> bool {
        self.load.as_ref().is_some_and(|(l, _)| {
            l.queued == 0
                && l.others_waiting.is_some()
                && self.waiting() < buffer(l.slots_in_use, share)
        })
    }

    /// The control session is up and its first `Load` came: only then does it take requests
    /// (a handle, ownership). A peer that welcomes and then hangs gets none.
    fn live(&self) -> bool {
        self.up && self.load.is_some()
    }

    /// The peer's PIN is on and this machine hasn't proved it.
    fn pin_needed(&self) -> bool {
        self.load.as_ref().is_some_and(|(l, _)| l.pin_needed)
    }

    /// Forget the sync of `fp` if it is stale on the current session ([`SyncRec::stale`]):
    /// the next check syncs again. Whether it was.
    fn drop_stale_sync(&mut self, fp: &Digest) -> bool {
        let session = self.session;
        let stale = (self.synced.get(fp)).is_some_and(|r| r.stale(session, Instant::now()));
        if stale {
            self.synced.remove(fp);
        }
        stale
    }
}

impl Peer {
    /// Start `spec`: its link and control thread.
    fn start(spec: PeerSpec, state: &State, shared: Arc<Shared>) -> Arc<Peer> {
        let link = Link::start(
            LinkTarget {
                key: spec.key,
                name: spec.host.clone(),
            },
            state.membership.identity().clone(),
            state.membership.clone(),
            LinkOpts::from_options(&state.opts, state.farm_port.clone())
                .with_vpn(state.vpn.known())
                .with_direct(state.direct_listeners.shared()),
        );
        let peer = Arc::new(Peer::new(
            spec,
            Some(link),
            state.node,
            Timeouts::from_options(&state.opts),
            shared,
        ));
        let p = peer.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("mmrc-peer-ctl".into())
            .spawn(move || p.control_loop())
        {
            peer.failed(Failure::Other(format!("starting its thread: {e}")));
        }
        peer
    }

    fn new(
        spec: PeerSpec,
        link: Option<Arc<Link>>,
        node: NodeId,
        t: Timeouts,
        shared: Arc<Shared>,
    ) -> Peer {
        Peer {
            spec,
            since: Instant::now(),
            link: Mutex::new(link),
            node,
            t,
            st: Mutex::new(PeerState::default()),
            shared,
            syncing: Mutex::new(()),
            sync_done: Condvar::new(),
            compiles: AtomicU64::new(0),
            fallbacks: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            plain_sent: AtomicU64::new(0),
            plain_received: AtomicU64::new(0),
            level: std::sync::atomic::AtomicU8::new(0),
            model: Mutex::new(PeerModel::default()),
            lost_job: Mutex::new(None),
            last_probe: Mutex::new(None),
            held_for: Mutex::default(),
            ids: Arc::new(AtomicU64::new(0)),
            holds: Arc::default(),
        }
    }

    fn host(&self) -> &str {
        &self.spec.host
    }

    fn lock(&self) -> Leaf<'_, PeerState> {
        leaf::lock(&self.st, "peer state")
    }

    fn link_slot(&self) -> Leaf<'_, Option<Arc<Link>>> {
        leaf::lock(&self.link, "peer link")
    }

    fn model(&self) -> Leaf<'_, PeerModel> {
        leaf::lock(&self.model, "peer model")
    }

    /// The link, unless stopping (or there is none).
    fn link(&self) -> Option<Arc<Link>> {
        if self.lock().stopping {
            return None;
        }
        self.link_slot().clone()
    }

    /// The control session, while it is up.
    fn ctl(&self) -> Option<Arc<Ctl>> {
        self.lock().ctl.clone()
    }

    /// Stop: end the control session (failing what waits on it), stop the link, and let the
    /// control thread exit.
    fn stop(&self) {
        let ctl = {
            let mut st = self.lock();
            st.stopping = true;
            st.up = false;
            st.load = None;
            st.down_at = None;
            st.ctl.take()
        };
        // Checks waiting on a sync stop waiting; compiles waiting for a peer look again.
        self.sync_done.notify_all();
        self.shared.wake_all();
        if let Some(c) = ctl {
            c.lose();
        }
        let link = self.link_slot().take();
        if let Some(l) = link {
            l.stop();
        }
    }

    /// The control thread: connect `Purpose::Control` over the link, serve the session
    /// until it is lost, and reconnect. While the link is down the thread blocks
    /// on the link's state and reconnects as soon as it is back: the link's own backoff
    /// paces retries. A peer daemon that fails to welcome us while the link is up
    /// (refused, gone, or not a peer), or whose session got no `Load` or went silent (it hung)
    /// is retried after a backoff from `peer_backoff`, doubling to `peer_backoff_max`, cut
    /// short by any change of the link's state. Any other session that got a `Load` is
    /// followed by an immediate reconnect ([`Peer::serve_session`]).
    fn control_loop(self: Arc<Peer>) {
        let mut backoff = self.t.backoff;
        // A consented upgrade under way: its end cuts the backoff short.
        let mut upgrading: Option<UpgradeDone> = None;
        // The link came up since job sessions were last opened ahead over it.
        let mut came_up = true;
        loop {
            let Some(link) = self.link() else { return };
            let nudges = link.nudges();
            let mut state = link.state();
            while matches!(state, LinkState::Down { .. }) {
                came_up = true;
                self.answered(false);
                match link.wait_change(&state, None) {
                    Some(s) => state = s,
                    None => return,
                }
            }
            if state == LinkState::Starting {
                match link.wait_change(&state, Some(self.t.connect)) {
                    Some(s) => state = s,
                    None => return,
                }
            }
            if state == LinkState::Up && std::mem::take(&mut came_up) {
                self.open_ahead();
            }
            let res = link.connect(Purpose::Control, self.node, self.t.connect);
            self.answered(matches!(res, Ok(_) | Err(ConnectError::Refused(_))));
            let healthy = match res {
                Err(ConnectError::Refused(Refusal::Protocol { peer, build, time })) => {
                    if let Some(done) = self.on_protocol_refusal(peer, &build, time) {
                        upgrading = Some(done);
                    }
                    false
                }
                Ok((_, w)) if w.node != crate::net::identity::node_of(&self.spec.key) => {
                    self.failed(Failure::Incompatible(format!(
                        "it answers as node {}, not as this member's node",
                        node_hex(&w.node)
                    )));
                    false
                }
                Ok((s, w)) => {
                    if let Some(h) = s.theirs() {
                        self.on_accepted(h.protocol, &h.build, h.time);
                    }
                    self.serve_session(s, w)
                }
                Err(ConnectError::Refused(r @ Refusal::Sessions { .. })) => {
                    self.failed(Failure::Other(r.to_string()));
                    false
                }
                Err(ConnectError::Refused(r)) => {
                    self.failed(Failure::Incompatible(r.to_string()));
                    false
                }
                Err(e) => {
                    self.failed(Failure::Other(e.to_string()));
                    false
                }
            };
            if healthy {
                backoff = self.t.backoff;
                continue;
            }
            // A link that went down meanwhile is waited for above, without a timer.
            let now = link.state();
            if matches!(now, LinkState::Down { .. }) {
                continue;
            }
            // A peer refused at the hello is retried within `refused_retry`.
            if self.lock().refused.is_some() {
                backoff = backoff.min(self.t.refused_retry);
            }
            // Upgrading the peer: its end (the new binary in place) nudges the link, so
            // this wait also ends on it, as on a link change or a stop.
            if link.nudges() == nudges && link.wait_change(&now, Some(backoff)).is_none() {
                return;
            }
            if let Some(done) = &upgrading {
                match done.try_recv() {
                    Ok(res) => {
                        upgrading = None;
                        if res.is_ok() {
                            backoff = self.t.backoff;
                            continue;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => upgrading = None,
                }
            }
            if link.nudges() != nudges {
                // Woken from sleep, or the network changed: from the first wait again.
                backoff = self.t.backoff;
                continue;
            }
            backoff = backoff.saturating_mul(2).min(self.t.backoff_max);
        }
    }

    /// Tell the peer that a build starts here: a `Load` comes at once, and the next ones often.
    fn say_building(&self) {
        let ctl = self.ctl();
        let metered = self.lock().metered_here;
        if let Some(ctl) = ctl {
            let _ = ctl.send(&PeerMsg::Alive {
                summary: None,
                relayed: None,
                metered,
                building: true,
                seq: 0,
                held_us: 0,
            });
        }
    }

    /// Open job sessions to the peer before any job asks for one ([`Link::open_ahead`]): once a
    /// build started, as many as its slots, at most [`AHEAD_MAX_SESSIONS`], else
    /// [`AHEAD_SESSIONS`]. None to a peer this machine sends no work, or that refuses this
    /// mmrc ([`Peer::opens_ahead`]).
    fn open_ahead(&self) {
        let sends = (self.shared.state())
            .is_none_or(|st| st.farm.switches.on(crate::farm::switches::Which::Send));
        let Some(link) = self.link().filter(|_| sends && self.opens_ahead()) else {
            return;
        };
        let building = (self.shared.build()).is_some_and(|at| at.elapsed() < AHEAD_FOR);
        let slots = (self.lock().load.as_ref()).map(|(l, _)| l.slots_total as usize);
        let n = match building {
            true => slots.map_or(AHEAD_MAX_SESSIONS, |n| n.min(AHEAD_MAX_SESSIONS)),
            false => AHEAD_SESSIONS,
        };
        link.open_ahead(self.node, n, AHEAD_FOR, self.t.connect);
    }

    /// Whether job sessions may be opened ahead: work goes to the peer, and it did not refuse
    /// this mmrc at the last hello (it would refuse each of them too).
    fn opens_ahead(&self) -> bool {
        self.spec.send && self.lock().refused.is_none()
    }

    /// The peer refused us for speaking another peer protocol (`peer`) or wire (its `build`,
    /// built at `time`). An older one is upgraded on a thread of its own (it decides:
    /// `remote_admin`, and only for an admin), at most once per `upgrade_every`: its end is
    /// returned, for the control thread to reconnect at once. A newer peer is never touched.
    fn on_protocol_refusal(&self, peer: u32, build: &str, time: u64) -> Option<UpgradeDone> {
        let ours = crate::remote::proto::PEER_PROTOCOL;
        let here = (ours, crate::build(), crate::build_time());
        let there = (peer, build, time);
        let age = if crate::protocol::newer(there, here) {
            Age::Newer
        } else if crate::protocol::newer(here, there) {
            Age::Older
        } else {
            Age::Same
        };
        let mut done = None;
        let fix = match age {
            Age::Newer => "this machine's mmrc is older: upgrade mmrc on this machine".to_string(),
            Age::Older => {
                let why = if peer == ours {
                    format!("runs mmrc {build}, an older build")
                } else {
                    format!("speaks peer protocol {peer}")
                };
                let (text, rx) = self.upgrade(peer, &why);
                done = rx;
                text
            }
            Age::Same => "neither is newer: install the same mmrc on both".to_string(),
        };
        let what = if peer == ours {
            format!("mmrc {build} vs {}", crate::build())
        } else {
            format!("protocol {peer} vs {ours}")
        };
        self.failed(Failure::Incompatible(format!("{what}: {fix}")));
        self.lock().refused = Some(age);
        done
    }

    /// The peer accepted us, its hello saying it runs `build`, built at `time`, at peer
    /// protocol `peer`. A build older than this one is upgraded as on a refusal
    /// ([`Peer::upgrade`]: on a thread of its own, at most once per `upgrade_every`, the peer
    /// deciding), when this machine is an admin of the farm; its end is returned. A newer
    /// build, or one of the same age, is never touched.
    fn on_accepted(&self, peer: u32, build: &str, time: u64) -> Option<UpgradeDone> {
        let ours = crate::remote::proto::PEER_PROTOCOL;
        let here = (ours, crate::build(), crate::build_time());
        if !crate::protocol::newer(here, (peer, build, time)) {
            return None;
        }
        if let Some(st) = self.shared.state()
            && st.membership.my_role() != crate::farm::members::Role::Admin
        {
            return None;
        }
        let (_, done) = self.upgrade(peer, &format!("runs mmrc {build}, an older build"));
        done
    }

    /// Start the upgrade of the peer (which `why` says is older), unless one started within
    /// `upgrade_every`: what status says, and the new upgrade's end.
    fn upgrade(&self, peer: u32, why: &str) -> (String, Option<UpgradeDone>) {
        let host = self.host().to_string();
        let text = |rec: &UpgradeRec| match &rec.outcome {
            None => format!("{UPGRADING} {host}"),
            Some(Ok(())) => {
                format!("upgraded mmrc on {host}; waiting for its daemon to restart")
            }
            Some(Err(e)) => format!("upgrade failed: {e}"),
        };
        let mut upgrades = self
            .shared
            .upgrades
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(rec) = upgrades.get(&host)
            && rec.at.elapsed() < self.t.upgrade_every
        {
            return (text(rec), None);
        }
        let rec = UpgradeRec {
            at: Instant::now(),
            outcome: None,
            ended: None,
        };
        let shown = text(&rec);
        upgrades.insert(host.clone(), rec);
        drop(upgrades);
        let upgrader = *self
            .shared
            .upgrader
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let shared = self.shared.clone();
        let (tx, rx) = mpsc::channel();
        // Woken by the end: the control thread waits on the link.
        let link = self.link();
        tracing::info!("peer {host}: {why}: upgrading its mmrc");
        let record = {
            let link = link.clone();
            let host = host.clone();
            move |res: Result<(), String>| {
                match &res {
                    Ok(()) => tracing::info!("peer {host}: mmrc upgraded"),
                    Err(e) => tracing::warn!("peer {host}: upgrade failed: {e}"),
                }
                if let Some(rec) = shared
                    .upgrades
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get_mut(&host)
                {
                    rec.outcome = Some(res.clone());
                    rec.ended = Some(Instant::now());
                }
                let _ = tx.send(res);
                if let Some(l) = &link {
                    l.nudge();
                }
            }
        };
        let Some(link) = link else {
            record(Err("the peer is stopped".into()));
            return (shown, Some(rx));
        };
        let spawned = std::thread::Builder::new()
            .name("mmrc-peer-upgrade".into())
            .spawn({
                let record = record.clone();
                move || record(upgrader(&link, peer))
            });
        if let Err(e) = spawned {
            record(Err(format!("starting its thread: {e}")));
        }
        (shown, Some(rx))
    }

    /// Record a failed connect (logged when it differs from the last one).
    fn failed(&self, f: Failure) {
        let mut st = self.lock();
        if st.error.as_ref().map(Failure::text) != Some(f.text()) {
            // A refused or failing connect repeats with every retry; per peer, so one
            // peer's failures never hide another's.
            crate::log::limited_for("peer_connect", self.host(), |n| {
                tracing::warn!("peer {}: {}{}", self.host(), f.text(), crate::log::more(n))
            });
        }
        st.error = Some(f);
        // Any other failure replaces a protocol refusal (set again after this by
        // [`Peer::on_protocol_refusal`]).
        st.refused = None;
    }

    /// Serve a welcomed control session until it is lost. `true` (reconnect at once) if a
    /// `Load` came and the session did not end in silence, or had been up longer than
    /// `backoff_max` when it did. A peer that reports and then hangs is retried after the
    /// backoff, doubling, not every `peer_stale`. Every [`PREFER_EVERY`], on a `Load`, a
    /// session no longer on the best way to the peer ([`Link::preferred`]) is ended, to be
    /// opened again on that way.
    fn serve_session(&self, mut reader: Session, w: Welcome) -> bool {
        let began = Instant::now();
        let at = reader.at();
        let metered_here = reader.metered_here();
        let mut looked = Instant::now();
        let mut probed = Instant::now();
        let mut moving = false;
        if let (Some(a), Some(link)) = (at, self.link()) {
            let route = link.route(a);
            self.model().use_route(route);
        }
        let (writer, closer) = match (reader.try_clone(), reader.try_clone()) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) | (_, Err(e)) => {
                self.failed(Failure::Other(format!("control session: {e}")));
                return false;
            }
        };
        let ctl = Arc::new(Ctl {
            writer: Mutex::new(writer),
            closer,
            pend: Mutex::new(Pending::default()),
            ids: self.ids.clone(),
        });
        let build = reader.theirs().map(|h| h.build.clone()).unwrap_or_default();
        let kept = self.shared.kept_ready(&w.node, &build);
        self.shared.note_host(&w);
        {
            let mut st = self.lock();
            if st.stopping {
                return false;
            }
            st.ctl = Some(ctl.clone());
            st.metered_here = metered_here;
            st.session += 1;
            // The same peer on the same build again (its daemon or ours restarted, the
            // session moved): what it had ready stays in use, asked about again by the next
            // check. So do the toolchains its node had ready lately on that build, also
            // before this daemon started.
            let same =
                st.welcome.as_ref().is_some_and(|old| old.node == w.node) && st.build == build;
            st.toolchains
                .retain(|_, s| same && *s == ToolchainState::Ready);
            for fp in kept {
                st.toolchains.entry(fp).or_insert(ToolchainState::Ready);
            }
            st.recheck = st.toolchains.keys().copied().collect();
            st.up = true;
            st.welcome = Some(Arc::new(w));
            st.build = build;
            st.load = None;
            st.error = None;
            st.refused = None;
            st.down_at = None;
            st.stale = Some(self.t.stale);
            st.jitters.clear();
        }
        // Checks of the previous session waiting on a sync stop waiting.
        self.sync_done.notify_all();
        tracing::info!("peer {} connected", self.host());
        let mut healthy = false;
        let mut stale = self.t.stale;
        let mut last_load: Option<Instant> = None;
        let mut relay = crate::farm::book::RelayGate::default();
        let mut apart = Apart::default();
        let peer_node = self.lock().welcome.as_ref().map_or(NO_NODE, |w| w.node);
        let mut every = self.t.load_every;
        // Whether another way to the peer is up, and when that was last looked at.
        let (mut other, mut counted) = (false, None);
        let why = loop {
            // Silent past a few `Load`s while another way to the peer is up: this way is
            // degraded, and the session moves.
            let silent = paths::SILENT_FOR.max(every * 4);
            // (Asked once per `Load`, not at each of the many replies a build gets.)
            if counted.is_none_or(|t: Instant| t.elapsed() >= self.t.load_every) {
                counted = Some(Instant::now());
                other =
                    (at.zip(self.link())).is_some_and(|(a, l)| l.may_move() && l.alternative(a));
            }
            // Never lost for a silence the peer said to expect, whatever this end's floor.
            let lost = stale.max(every * 2);
            let wait = if other { lost.min(silent) } else { lost };
            let got = reader.recv(wait);
            if let Err(e) = &got
                && e.kind() == io::ErrorKind::TimedOut
                && wait < lost
                && let (Some(a), Some(link)) = (at, self.link())
            {
                link.observe_stall(a, wait);
                link.moved();
                moving = true;
                self.lock().left_silent = true;
                break io::Error::other(format!("nothing came over {a} for {} s", wait.as_secs()));
            }
            match got {
                Ok(PeerReply::Load(mut l)) => {
                    healthy = true;
                    let now = Instant::now();
                    let due = std::mem::replace(&mut every, gap_after(&l, self.t.load_every));
                    let seq = l.seq;
                    if let (Some(a), Some(link)) = (at, self.link()) {
                        if l.rtt_us > 0 {
                            link.observe_rtt(a, Duration::from_micros(u64::from(l.rtt_us)));
                        }
                        if let Some(info) = reader.tcp_info() {
                            link.observe_tcp(a, info);
                        }
                    }
                    if let Some(prev) = last_load.replace(now) {
                        let jitter = now.duration_since(prev).saturating_sub(due);
                        stale = self.jittered(jitter);
                    }
                    let state = self.shared.state();
                    // The scale test measures what a session carries (test builds only).
                    if let Some(st) = &state {
                        st.opts.hooks.count_bytes(
                            || format!("farm_bytes:{}", self.host()),
                            || postcard::to_stdvec(&l).map_or(0, |b| b.len() as u64 + 4),
                        );
                    }
                    let (summary, relayed) = (l.summary.take(), l.relayed.take());
                    if let Some(ram) = summary.as_ref().and_then(|s| s.mem_total) {
                        self.lock().ram = Some(ram);
                    }
                    let theirs = l.farm;
                    self.on_load(l);
                    // The other ways to the peer are timed now and then, so that a better one
                    // is known.
                    if let (Some(a), Some(link)) = (at, self.link()) {
                        let busy = link.busy_lately();
                        let probe_every = self.t.probe_every * if busy { 1 } else { 2 };
                        if probed.elapsed() >= probe_every && link.comparable(a) {
                            probed = now;
                            let (node, timeout) = (self.node, self.t.connect);
                            let _ = std::thread::Builder::new()
                                .name("mmrc-probe".into())
                                .spawn(move || link.probe_others(a, node, timeout));
                        }
                    }
                    if looked.elapsed() >= PREFER_EVERY {
                        looked = now;
                        // The way the session takes is what new jobs' costs are learned
                        // for, as the networks under it change.
                        if let (Some(at), Some(link)) = (at, self.link()) {
                            let route = link.route(at);
                            let mut m = self.model();
                            if m.route() != route {
                                m.use_route(route);
                            }
                        }
                        // Job sessions idle too long are closed, though no job comes.
                        if let Some(link) = self.link() {
                            link.warm_sessions();
                        }
                        if let (Some(at), Some(link)) = (at, self.link())
                            && link.may_move()
                            && !link.preferred(at)
                        {
                            link.moved();
                            moving = true;
                            break io::Error::other(format!("a better way to it than {at} is up"));
                        }
                    }
                    // A peer holding other farm records: each gets what it lacks.
                    if let Some(st) = &state {
                        let m = &st.membership;
                        let msg = match apart.step(theirs, m.digest()) {
                            Step::Wait => None,
                            Step::Compare => Some(PeerMsg::Sums(m.sums())),
                            Step::All => Some(PeerMsg::Records(
                                m.records().records,
                                m.secret_for(&peer_node),
                            )),
                        };
                        if let Some(msg) = msg {
                            self.count_records(st, &msg);
                            let _ = ctl.send(&msg);
                        }
                    }
                    // The farm monitor: the peer's summary in, ours out.
                    let building = self.shared.building_here();
                    let mut alive = match &state {
                        Some(st) => {
                            // Only the peer's own summary, under its own node, and what it
                            // relays of the farm's other members.
                            if let Some(s) = summary.filter(|s| s.node == peer_node) {
                                let relayed =
                                    relayed.map(|r| st.membership.member_relays(&peer_node, r));
                                st.farm.heard_peer(self.host(), *s, relayed);
                            }
                            PeerMsg::Alive {
                                summary: st.farm.summary_now(st).map(Box::new),
                                relayed: relay.next(&st.farm, peer_node),
                                metered: metered_here,
                                building,
                                seq,
                                held_us: 0,
                            }
                        }
                        None => PeerMsg::Alive {
                            summary: None,
                            relayed: None,
                            metered: metered_here,
                            building,
                            seq,
                            held_us: 0,
                        },
                    };
                    if let Some(st) = &state {
                        st.opts.hooks.count_bytes(
                            || format!("farm_bytes:{}", self.host()),
                            || postcard::to_stdvec(&alive).map_or(0, |b| b.len() as u64 + 4),
                        );
                    }
                    if let PeerMsg::Alive { held_us, .. } = &mut alive {
                        *held_us = u32::try_from(now.elapsed().as_micros()).unwrap_or(u32::MAX);
                    }
                    // The peer holds our stand-ins only while it hears from us. A
                    // failed write loses the session (the next read fails).
                    let _ = ctl.send(&alive);
                }
                Ok(PeerReply::Heartbeat) => {}
                Ok(PeerReply::Hashes(theirs)) => {
                    if let Some(st) = self.shared.state() {
                        self.count_records(&st, &theirs);
                        let (records, want) = st.membership.trade(&theirs);
                        let msg = PeerMsg::Share {
                            records,
                            want,
                            secret: st.membership.secret_for(&peer_node),
                        };
                        self.count_records(&st, &msg);
                        let _ = ctl.send(&msg);
                    }
                }
                Ok(PeerReply::Records(records, secret)) => {
                    if let Some(st) = self.shared.state()
                        && st.membership.is_member(&self.spec.key)
                    {
                        self.count_records(&st, &records);
                        if st.membership.merge(&records) {
                            tracing::info!("the farm changed (records from {})", self.host());
                        }
                        if let Some(s) = secret {
                            st.membership.offer_secret(&s);
                        }
                    }
                }
                Ok(r) => ctl.route(self.host(), r),
                // Its daemon stopped, or handed over to a newer one.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    break io::Error::new(e.kind(), "it ended the session (its mmrc restarts?)");
                }
                Err(e) => break e,
            }
        };
        // Down in the view first, then the session's requests fail: whoever sees their `Lost`
        // sees the peer down too (not connected, not up for `pick` or `owner`).
        let mut st = self.lock();
        if st.ctl.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctl)) {
            st.ctl = None;
            st.up = false;
            st.load = None;
        }
        let node = st.welcome.as_ref().map(|w| w.node);
        let stopping = st.stopping;
        if !stopping {
            st.down_at = Some(Instant::now());
            if moving {
                tracing::info!("peer {}: {why}: connecting again", self.host());
            } else {
                st.losses += 1;
                tracing::warn!("peer {}: control session lost: {why}", self.host());
            }
        }
        drop(st);
        self.sync_done.notify_all();
        self.shared.wake_all();
        ctl.lose();
        // No frame for the effective `peer_stale`: the peer is hung, and so are the sessions it
        // opened to us (their stand-in leases go, and our followers compile). Not on EOF, our
        // link going down, or a stop: a peer that is gone ends its own sessions, and a
        // healthy one's must not be torn down (they would cascade between the two of us).
        if why.kind() == io::ErrorKind::TimedOut
            && !stopping
            && let Some(n) = node
        {
            tracing::warn!(
                "peer {}: hung; ending the sessions it opened to us",
                self.host()
            );
            self.shared.end_served(n);
        }
        let hung = why.kind() == io::ErrorKind::TimedOut;
        if hung && !stopping {
            // Not on EOF: a peer that restarts (an upgrade) loses no jobs by it.
            self.went_silent();
        }
        // Those opened ahead end with a daemon that restarts, too: an old one takes no new job.
        let restarts = why.kind() == io::ErrorKind::UnexpectedEof;
        if (hung || restarts)
            && let Some(l) = self.link()
        {
            l.drop_ahead();
        }
        healthy && (!hung || began.elapsed() >= self.t.backoff_max)
    }

    /// The peer answered a new session, or did not. A session left for a silence on its way
    /// ended with that way alone if the peer answers on another, else with a silent peer.
    fn answered(&self, did: bool) {
        let left = std::mem::take(&mut self.lock().left_silent);
        if left && !did {
            self.went_silent();
        }
    }

    /// A job was lost with it, or its session went silent ([`PeerHandle::lost_lately`]).
    fn went_silent(&self) {
        *self.lost_job.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }

    /// Counts the farm-record bytes a session carries (test builds only).
    fn count_records(&self, st: &State, what: &impl serde::Serialize) {
        st.opts.hooks.count_bytes(
            || format!("record_bytes:{}", self.host()),
            || postcard::to_stdvec(what).map_or(0, |b| b.len() as u64 + 4),
        );
    }

    /// A `Load` came `jitter` later than `load_every` after the last: keep it among the
    /// session's last [`JITTER_SAMPLES`], and return its effective `peer_stale`.
    fn jittered(&self, jitter: Duration) -> Duration {
        let mut st = self.lock();
        if st.jitters.len() >= JITTER_SAMPLES {
            st.jitters.pop_front();
        }
        st.jitters.push_back(jitter);
        let stale = effective_stale(self.t.stale, self.t.stale_max, &st.jitters);
        st.stale = Some(stale);
        stale
    }

    /// The effective `peer_stale` of the session up, else the floor.
    fn stale(&self, st: &PeerState) -> Duration {
        st.stale.unwrap_or(self.t.stale)
    }

    /// This peer as a member of the ownership set: its node, and whether its session is
    /// up ([`PeerState::live`]). A peer is a member while its session is up, and for
    /// `member_grace` after it was lost; a probe's node or our own never is.
    fn membership(&self) -> Option<(NodeId, bool)> {
        // A manage-only peer (`send = false`) takes no part in compiles.
        if !self.spec.send {
            return None;
        }
        let st = self.lock();
        let node = st.welcome.as_ref()?.node;
        if node == NO_NODE || node == self.node || st.stopping {
            return None;
        }
        let recent = st
            .down_at
            .is_some_and(|t| t.elapsed() < self.t.member_grace);
        (st.live() || recent).then_some((node, st.live()))
    }

    /// A `Load` came: keep it, and if the peer could take a job (a free token or a place to wait
    /// for one, no queue of its own), wake every waiting compile once.
    fn on_load(&self, l: Load) {
        let free = l.free > 0 && l.queued == 0;
        let share = self.model().compiling_share();
        let (came, room) = {
            let mut st = self.lock();
            let takes = |st: &PeerState| st.live() && !st.pin_needed();
            let took = takes(&st);
            st.load = Some((l, Instant::now()));
            st.load_epoch += 1;
            let epoch = st.load_epoch;
            st.unseen
                .retain(|_, u| u.admitted.is_none_or(|e| epoch < e + SEEN_AFTER));
            (!took && takes(&st), free || st.may_wait(share))
        };
        if came {
            self.shared.came();
        }
        if room {
            self.shared.wake_all();
        }
    }

    /// Settle fingerprint `fp` at `s` if control session `session` is still the current one,
    /// and wake the waiting compiles to look again (a toolchain answer is a reason to re-check
    /// the peers).
    fn set_toolchain(&self, fp: Digest, s: ToolchainState, session: u64) {
        let mut st = self.lock();
        let node = if st.session == session {
            st.toolchains.insert(fp, s.clone());
            st.welcome.as_ref().map(|w| (w.node, st.build.clone()))
        } else {
            None
        };
        drop(st);
        if let Some((node, build)) = node {
            self.shared.note_toolchain(node, &build, fp, &s);
        }
        self.shared.wake_all();
    }

    /// Ask again about the settled toolchain answers (a reload): the next `ensure_toolchain`
    /// asks on the same session. A `Ready` stays in use until the new answer replaces it;
    /// any other settled answer is forgotten. Checks and syncs under way are
    /// kept, and their answers too. Ended syncs are kept: a reload syncs again only a stale one.
    fn forget_toolchains(&self) {
        let mut st = self.lock();
        st.toolchains.retain(|_, s| {
            matches!(
                s,
                ToolchainState::Checking | ToolchainState::Syncing | ToolchainState::Ready
            )
        });
        let ready: Vec<Digest> = (st.toolchains.iter())
            .filter(|(_, s)| **s == ToolchainState::Ready)
            .map(|(fp, _)| *fp)
            .collect();
        st.recheck.extend(ready);
    }

    /// If a sync of `fp` is under way, wait for it ([`Peer::await_sync`]); `None` if none is
    /// under way.
    fn wait_sync(&self, fp: &Digest, session: u64) -> Option<SyncEnd> {
        let st = self.lock();
        if !matches!(st.synced.get(fp), Some(SyncRec::Running)) {
            return None;
        }
        Some(self.await_sync(st, fp, session))
    }

    /// Wait, with `st`, for the sync of `fp` under way to end (showing `Syncing` on session
    /// `session` meanwhile), and return how it ended. A wait whose session was lost or
    /// replaced, or whose peer stops, ends at once as lost (a
    /// hung syncer holds no check of a session that is gone).
    fn await_sync<'a>(&'a self, mut st: Leaf<'a, PeerState>, fp: &Digest, session: u64) -> SyncEnd {
        if st.session == session
            && st.toolchains.insert(*fp, ToolchainState::Syncing) != Some(ToolchainState::Syncing)
        {
            drop(st);
            self.shared.wake_all();
            st = self.lock();
        }
        while matches!(st.synced.get(fp), Some(SyncRec::Running)) {
            if st.stopping || st.session != session || !st.up {
                return None;
            }
            st = st.wait(&self.sync_done);
        }
        match st.synced.get(fp) {
            Some(SyncRec::Failed(fail, _)) => Some(fail.state()),
            Some(SyncRec::Done(answer, _)) => answer.clone(),
            _ => None,
        }
    }

    /// The sync of `fp` ended as `end`: record it, set its answer if session `session` (the
    /// one it was asked on) is still current, and wake the checks waiting on it.
    fn finish_sync(&self, fp: Digest, end: SyncRec, session: u64) {
        let mut st = self.lock();
        let mut answer = None;
        if st.session == session {
            let node = st.welcome.as_ref().map(|w| (w.node, st.build.clone()));
            match &end {
                SyncRec::Failed(fail, _) => {
                    st.toolchains.insert(fp, fail.state());
                    answer = node.map(|n| (n, fail.state()));
                }
                SyncRec::Done(Some(s), _) => {
                    st.toolchains.insert(fp, s.clone());
                    answer = node.map(|n| (n, s.clone()));
                }
                SyncRec::Done(None, _) | SyncRec::Running => {
                    st.toolchains.remove(&fp);
                }
            }
        }
        st.synced.insert(fp, end);
        drop(st);
        if let Some(((node, build), s)) = answer {
            self.shared.note_toolchain(node, &build, fp, &s);
        }
        self.sync_done.notify_all();
        self.shared.wake_all();
    }

    /// The state `status` shows. Takes the model, the link and the state one after another.
    fn state_text(&self) -> String {
        let over = self.model().route();
        let link = self.link_slot().clone();
        let down = match link.map(|l| l.state()) {
            Some(LinkState::Down { error }) => Some(error),
            _ => None,
        };
        let st = self.lock();
        if st.live() && st.pin_needed() {
            return format!(
                "PIN needed over {}: mmrc farm pin enter {}",
                Route::shown(over.key()),
                self.host()
            );
        }
        if st.live() {
            return "connected".into();
        }
        if let Some(Failure::Incompatible(why)) = &st.error {
            return format!("incompatible: {why}");
        }
        if let Some(error) = down {
            return format!("unreachable: {error}");
        }
        match &st.error {
            Some(Failure::Other(why)) => format!("unreachable: {why}"),
            _ => "starting".into(),
        }
    }

    /// Why this peer without a session is away for a short while only.
    fn coming(&self) -> Option<&'static str> {
        let upgraded = {
            let g = (self.shared.upgrades.lock()).unwrap_or_else(|p| p.into_inner());
            g.get(self.host()).map(|r| (r.outcome.clone(), r.ended))
        };
        let failed = matches!(upgraded, Some((Some(Err(_)), _)));
        match upgraded {
            Some((None, _)) => return Some("is being upgraded"),
            Some((Some(Ok(())), Some(at))) if at.elapsed() < BACK_WITHIN => {
                return Some("was just upgraded");
            }
            _ => {}
        }
        let st = self.lock();
        let lost = st.down_at.is_some_and(|at| at.elapsed() < BACK_WITHIN);
        // Never connected, and no reason yet why not, or this daemon only just started: both may
        // restart for an upgrade, and the first tries fail.
        let new = !failed && self.since.elapsed() < FIRST_WITHIN;
        let first = st.down_at.is_none() && (st.error.is_none() || new);
        (!st.stopping && st.refused.is_none() && (lost || first)).then_some("is connecting")
    }

    /// This peer without a session as a machine for commands; `None`: it has one, or never said
    /// what it is.
    fn away(&self) -> Option<crate::platforms::Machine> {
        if self.lock().live() {
            return None;
        }
        let node = crate::net::identity::node_of(&self.spec.key);
        let n = self.shared.host_book().nodes.get(&node).cloned()?;
        Some(crate::platforms::Machine {
            name: self.host().to_string(),
            host: n.host,
            runs: n.runs,
            takes: false,
            coming: (self.coming().filter(|_| n.takes_commands)).map(str::to_string),
            queued: 0,
            slots: 0,
        })
    }

    fn status(&self, local_link: &dyn Fn() -> Option<LinkIdentity>) -> PeerStatus {
        // `local_link` may run host tools: asked without the lock, which this peer's `Load`s
        // and every `pick` take.
        let paths = self.link().map_or_else(Vec::new, |l| {
            let active = l.address();
            (l.paths().into_iter())
                .map(|p| crate::protocol::PathStatus {
                    at: p.at.to_string(),
                    kind: p.kind.word().to_string(),
                    rtt_p90_us: p
                        .rtt_p90
                        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX)),
                    loss_ppm: (p.loss * 1e6) as u32,
                    bandwidth: p.bandwidth as u64,
                    degraded: p.degraded,
                    active: active == Some(p.at),
                })
                .collect()
        });
        let vpn = self.link().and_then(|l| l.vpn_name(l.address()?));
        let rtt_us = (self.link().and_then(|l| l.rtt_now(l.address()?)))
            .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX));
        let welcome = self.lock().welcome.clone();
        let w = welcome.as_deref();
        let linking = match w {
            None => String::new(),
            Some(w) => match local_link() {
                Some(local) => linking_text(&local, w.link.as_ref()),
                None => "local: this machine has no link identity".into(),
            },
        };
        let state = self.state_text();
        let connection = self.link_text();
        let (costs, route) = {
            let m = self.model();
            let costs = crate::protocol::PeerCosts {
                fixed_ms: m
                    .fixed(Instant::now())
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                bandwidth: m.bandwidth().map(|b| b as u64),
                speed_permille: m
                    .speed_known()
                    .then(|| (m.speed(Instant::now()) * 1000.0).round() as u64),
            };
            (costs, m.route().key().to_string())
        };
        let st = self.lock();
        let last = st.last_fp.and_then(|fp| st.toolchains.get(&fp));
        let toolchain = last.map_or_else(|| "not checked yet".to_string(), ToolchainState::text);
        let local_only = match last {
            Some(ToolchainState::LocalOnly(l)) => Some(l.clone()),
            _ => None,
        };
        let mut targets: Vec<String> = (st.targets.iter())
            .filter(|(k, _)| st.toolchains.get(*k) == Some(&ToolchainState::Ready))
            .map(|(_, t)| t.clone())
            .collect();
        targets.sort();
        targets.dedup();
        let load = st.load.as_ref();
        PeerStatus {
            host: self.host().to_string(),
            state,
            rtt_us,
            node: w.map(|w| node_hex(&w.node)),
            // A refusal at the hello means the peer's mmrc changed since that `Welcome`:
            // its version is not known.
            build: w
                .filter(|_| st.refused.is_none())
                .map(|w| w.version.clone()),
            cores: w.map_or(0, |w| w.cores),
            slots_total: load.map_or(0, |(l, _)| l.slots_total),
            slots_in_use: load.map_or(0, |(l, _)| l.slots_in_use),
            slots_free: load.map_or(0, |(l, _)| l.free),
            own_waiting: load.map_or(0, |(l, _)| l.queued),
            load_age_ms: load
                .map(|(_, at)| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)),
            toolchain,
            crossing: w.map_or_else(String::new, |w| {
                crate::remote::crossing::crossing_text(
                    &crate::remote::server::host_triple(),
                    self.host(),
                    &w.host_triple,
                    &w.runs,
                )
            }),
            local_only,
            toolchains: w.map_or_else(Vec::new, |w| {
                w.toolchains
                    .iter()
                    .map(|t| format!("{} ({})", t.id.release, t.origin))
                    .collect()
            }),
            targets,
            linking,
            running: st.reserved,
            compiles: self.compiles.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            plain_sent: self.plain_sent.load(Ordering::Relaxed),
            plain_received: self.plain_received.load(Ordering::Relaxed),
            level: match self.level.load(Ordering::Relaxed) {
                0 => None,
                l => Some(l - 1),
            },
            connection,
            session: session_text(&st),
            developer_dir: w.and_then(|w| w.developer_dir.clone()),
            session_losses: st.losses,
            peer_stale_ms: u64::try_from(self.stale(&st).as_millis()).unwrap_or(u64::MAX),
            member: {
                let down = st
                    .down_at
                    .is_some_and(|t| t.elapsed() < self.t.member_grace);
                w.is_some_and(|w| w.node != NO_NODE && w.node != self.node)
                    && !st.stopping
                    && (st.live() || down)
            },
            refused: st.refused.filter(|_| !st.live()),
            costs,
            paths,
            link: st.live().then_some(route),
            vpn: vpn.filter(|_| st.live()),
        }
    }

    /// The link as doctor shows it: `up (<address>, <route>)` (`local network`, `vpn`,
    /// `vpn: Tailscale, relayed by DERP`, `routed`; [`Link::route_text`]), `starting`,
    /// `down: <why>`, or `none`.
    fn link_text(&self) -> String {
        let Some(link) = self.link_slot().clone() else {
            return "none".into();
        };
        match (link.state(), link.address()) {
            (LinkState::Up, Some(a)) => format!("up ({a}, {})", link.route_text(a)),
            (LinkState::Up, None) => "up".into(),
            (LinkState::Starting, _) => "starting".into(),
            (LinkState::Down { error }, _) => format!("down: {error}"),
        }
    }

    /// A handle, if the control session is up ([`PeerState::live`]) with a peer's `Welcome`
    /// (never node 0's, nor our own).
    fn handle(self: &Arc<Peer>) -> Option<PeerHandle> {
        let st = self.lock();
        let w = st.welcome.clone()?;
        (st.live() && w.node != NO_NODE && w.node != self.node).then(|| PeerHandle {
            peer: self.clone(),
            welcome: w,
        })
    }
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer").field("host", &self.host()).finish()
    }
}

type Replies = mpsc::Receiver<PeerReply>;

/// What a [`Watch`] gets.
enum WatchEv {
    /// The push it waits for.
    Push(Box<PeerReply>),
    /// The session was lost.
    Lost,
    /// [`WatchWaker::wake`]: look at `give_up` again.
    Wake,
}

/// Who waits on a control session's request ids.
#[derive(Default)]
struct Pending {
    lost: bool,
    /// A unit's question got no answer in time ([`PeerHandle::ask`]), and none since.
    stuck: bool,
    replies: HashMap<u64, mpsc::Sender<PeerReply>>,
    watches: HashMap<u64, mpsc::Sender<WatchEv>>,
}

/// A control session: one writer at a time, one reader (the control thread) routing replies.
struct Ctl {
    writer: Mutex<Session>,
    /// Ends the session from any thread.
    closer: Session,
    pend: Mutex<Pending>,
    /// The peer's request id counter ([`Peer::ids`]), shared by its sessions.
    ids: Arc<AtomicU64>,
}

impl Ctl {
    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pend.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A fresh id with a channel for its reply and, if `watch`, one for a later push.
    #[allow(clippy::type_complexity)]
    fn register(
        &self,
        watch: bool,
    ) -> Result<
        (
            u64,
            Replies,
            Option<(mpsc::Sender<WatchEv>, mpsc::Receiver<WatchEv>)>,
        ),
        Lost,
    > {
        let mut p = self.pending();
        if p.lost {
            return Err(Lost);
        }
        let id = self.ids.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::channel();
        p.replies.insert(id, tx);
        let pushes = watch.then(|| {
            let (tx, rx) = mpsc::channel();
            p.watches.insert(id, tx.clone());
            (tx, rx)
        });
        Ok((id, rx, pushes))
    }

    /// Send `m`; a failed write ends the session.
    fn send(&self, m: &PeerMsg) -> Result<(), Lost> {
        let res = self
            .writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .send(m);
        res.map_err(|e| {
            tracing::warn!("control session write failed: {e}");
            self.lose();
            Lost
        })
    }

    /// Hand a reply to the request waiting on its id, or a push to its watch.
    fn route(&self, host: &str, r: PeerReply) {
        let mut p = self.pending();
        if matches!(
            &r,
            PeerReply::Manifests { .. } | PeerReply::EntryReply { .. } | PeerReply::Joined { .. }
        ) {
            p.stuck = false;
        }
        let to = match &r {
            PeerReply::ToolchainAnswer { id, .. }
            | PeerReply::Farm { id, .. }
            | PeerReply::Manifests { id, .. }
            | PeerReply::EntryReply { id, .. }
            | PeerReply::Joined { id, .. } => p.replies.remove(id),
            PeerReply::Finished { .. } => None,
            PeerReply::Unexpected(kind) => {
                crate::log::limited("peer_reply", |n| {
                    tracing::warn!(
                        "peer {host} did not take a {kind} frame on its control session{}",
                        crate::log::more(n)
                    )
                });
                None
            }
            other => {
                crate::log::limited("peer_reply", |n| {
                    tracing::warn!(
                        "peer {host}: unexpected {other:?} on its control session{}",
                        crate::log::more(n)
                    )
                });
                None
            }
        };
        let watched = match &r {
            PeerReply::Finished { id, .. } => p.watches.remove(id),
            _ => None,
        };
        drop(p);
        if let Some(tx) = to {
            let _ = tx.send(r);
        } else if let Some(tx) = watched {
            let _ = tx.send(WatchEv::Push(Box::new(r)));
        }
    }

    /// The session is lost: every pending request and watch fails with `Lost` at once, and
    /// the stream is shut down (the reader returns).
    fn lose(&self) {
        let mut p = self.pending();
        p.lost = true;
        p.replies.clear();
        // A watch's channel has other senders (its wakers): it is told.
        for (_, tx) in p.watches.drain() {
            let _ = tx.send(WatchEv::Lost);
        }
        drop(p);
        self.closer.shutdown();
    }
}

/// A blob to send ahead ([`PeerHandle::push_on`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ahead {
    /// In the store: its digest and size, and the file it is the bytes of, if known.
    Blob(Digest, u64, Option<String>),
    /// The bytes of a file, hashed as they are read.
    File(std::path::PathBuf),
}

impl Ahead {
    fn is_file(&self) -> bool {
        matches!(self, Ahead::File(_))
    }
}

/// Most blobs one offer of a push names, and their plaintext bytes (a larger one goes alone):
/// each offer costs a round trip, holds the files it names in memory, and is sent whole however
/// little of what went before it was read.
const OFFER_BLOBS: usize = 64;
const OFFER_BYTES: u64 = 4 << 20;

/// A blob of an offer: the bytes of a file (`data`), else in the store.
struct Offered {
    digest: Digest,
    size: u64,
    data: Option<Vec<u8>>,
    path: Option<String>,
}

/// How far a push got: all of it, up to an offer, or into one.
enum Went {
    All,
    Stopped,
    Midway,
}

/// A connected peer.
#[derive(Clone)]
pub struct PeerHandle {
    peer: Arc<Peer>,
    welcome: Arc<Welcome>,
}

impl std::fmt::Debug for PeerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerHandle")
            .field("host", &self.host())
            .field("node", &node_hex(&self.welcome.node))
            .finish()
    }
}

/// How long a peer that a job was lost with, or whose session went silent, counts as one that
/// may lose the next: its rmetas come with the rest of their outputs, never ahead of them. A
/// crate given to cargo ahead and then compiled again elsewhere may come out with another hash:
/// rustc notes in it whether it could read the sources of the macros it uses, which are on one
/// machine and not on another.
pub const LOST_LATELY: Duration = Duration::from_secs(60 * 60);

/// `Load`s that must come after the peer admitted a job before one surely counts it: the first
/// may have been sent before the admission (it travels on another session than the job's
/// `Ready`); the next was sent a `load_every` later.
const SEEN_AFTER: u64 = 2;

/// Holds one of our job slots on a peer; dropping it releases the slot. Until the peer's
/// `Load`s surely count its job ([`PeerState::unseen`]: the job admitted there, then
/// [`SEEN_AFTER`] `Load`s) it is counted against the peer's free serve slots in `pick`; after
/// that the `Load`'s `slots_in_use` counts the job itself.
#[derive(Debug)]
pub struct Reservation {
    peer: Arc<Peer>,
    id: u64,
}

impl Reservation {
    /// A slot on `peer` for a unit predicted to need `needs` bytes.
    fn new(peer: Arc<Peer>, needs: u64) -> Reservation {
        let id = {
            let mut st = peer.lock();
            st.reserved += 1;
            st.next_reservation += 1;
            let id = st.next_reservation;
            let admitted = None;
            st.unseen.insert(id, Unseen { admitted, needs });
            id
        };
        Reservation { peer, id }
    }

    /// The job has inputs still to send there, which take a while (`on`), or no longer.
    pub fn sending(&self, on: bool) {
        let mut st = self.peer.lock();
        if on && (st.unseen.get(&self.id)).is_some_and(|u| u.admitted.is_none()) {
            st.sending.insert(self.id);
        } else {
            st.sending.remove(&self.id);
        }
    }

    /// The peer admitted the job (it said `Ready`): the `Load`s from [`SEEN_AFTER`] on count
    /// it.
    pub fn admitted(&self) {
        let mut st = self.peer.lock();
        let epoch = st.load_epoch;
        st.sending.remove(&self.id);
        if let Some(u) = st.unseen.get_mut(&self.id) {
            u.admitted.get_or_insert(epoch);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut st = self.peer.lock();
        st.reserved = st.reserved.saturating_sub(1);
        st.unseen.remove(&self.id);
        st.sending.remove(&self.id);
    }
}

/// Keeps a request id open for one later push ([`PeerReply::Finished`]); dropping it forgets
/// the id.
pub struct Watch {
    ctl: Arc<Ctl>,
    id: u64,
    tx: mpsc::Sender<WatchEv>,
    rx: mpsc::Receiver<WatchEv>,
}

/// Wakes a [`Watch::wait_or`] to look at its `give_up` again.
#[derive(Clone)]
pub struct WatchWaker(mpsc::Sender<WatchEv>);

impl WatchWaker {
    pub fn wake(&self) {
        let _ = self.0.send(WatchEv::Wake);
    }
}

impl Watch {
    /// The push, or `Lost` if the session ends first.
    pub fn wait(self) -> Result<PeerReply, Lost> {
        self.wait_or(&|| false).unwrap_or(Err(Lost))
    }

    /// [`Watch::wait`], or `None` once `give_up()` holds: it is asked up front and at each
    /// [`WatchWaker::wake`]. No timer.
    pub fn wait_or(&self, give_up: &dyn Fn() -> bool) -> Option<Result<PeerReply, Lost>> {
        loop {
            if give_up() {
                return None;
            }
            match self.rx.recv() {
                Ok(WatchEv::Push(r)) => return Some(Ok(*r)),
                Ok(WatchEv::Wake) => {}
                // Unreachable while `tx` lives; `Lost` is said explicitly.
                Ok(WatchEv::Lost) | Err(_) => return Some(Err(Lost)),
            }
        }
    }

    /// What wakes [`Watch::wait_or`].
    pub fn waker(&self) -> WatchWaker {
        WatchWaker(self.tx.clone())
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.ctl.pending().watches.remove(&self.id);
    }
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch").field("id", &self.id).finish()
    }
}

/// What a push goes against: the pushed blob with its earlier version, and the rmetas an rlib
/// may hold, in the store or as files here.
#[derive(Default)]
struct PushBases {
    earlier: Vec<(Digest, Digest)>,
    held: Vec<Digest>,
    files: Vec<(Digest, std::path::PathBuf)>,
}

/// A peer's answer to `HasToolchain`.
enum Answer {
    /// Whether it has it, and for a toolchain it has, the linker pieces of each install of it.
    Have(bool, Vec<Digest>),
    /// Some other reply: the text says what.
    Odd(String),
    Lost,
}

impl PeerHandle {
    pub fn host(&self) -> &str {
        self.peer.host()
    }

    /// Whether its last `Load` has room for a compile but less memory headroom than
    /// `predicted` bytes: a compile that big waits for its memory, not for a slot.
    pub fn short_of_memory(&self, predicted: u64) -> bool {
        self.peer.lock().load.as_ref().is_some_and(|(l, _)| {
            l.queued == 0 && l.free > 0 && l.mem_headroom_mb.saturating_mul(1 << 20) < predicted
        })
    }

    /// Its answer about toolchain `tc`, `None` if not asked yet.
    pub fn toolchain_state(&self, tc: &Toolchain) -> Option<ToolchainState> {
        self.peer.lock().toolchains.get(&tc.fingerprint).cloned()
    }

    /// Its answer about `want`, `None` if not asked yet.
    pub fn want_state(&self, want: &Want) -> Option<ToolchainState> {
        self.peer.lock().toolchains.get(&want.key()).cloned()
    }

    /// What it must have for a unit that needs `wants` ([`Wants::for_peer`]).
    pub fn want(&self, wants: &Wants) -> Option<Want> {
        wants.for_peer(&self.welcome)
    }

    pub fn welcome(&self) -> Welcome {
        (*self.welcome).clone()
    }

    /// The peer's member id in the farm.
    pub fn member(&self) -> String {
        crate::net::identity::hex(&self.peer.spec.key)
    }

    /// The peer's address its control session is on, while it is up over the network.
    pub fn at(&self) -> Option<std::net::SocketAddr> {
        self.peer.lock().ctl.as_ref()?.closer.at()
    }

    /// The peer's node id, from its `Welcome`.
    pub fn node(&self) -> NodeId {
        self.welcome.node
    }

    /// Whether `other` is the same peer on the same control session: false once it connected
    /// again.
    pub fn same_session(&self, other: &PeerHandle) -> bool {
        Arc::ptr_eq(&self.peer, &other.peer) && Arc::ptr_eq(&self.welcome, &other.welcome)
    }

    /// The last `Load` of the session that is up, and when it came.
    pub fn load(&self) -> Option<(Load, Instant)> {
        self.peer.lock().load.clone()
    }

    /// The peer's toolchains, from its `Welcome`.
    pub fn toolchains(&self) -> Vec<ToolchainInfo> {
        self.welcome.toolchains.clone()
    }

    /// Pull `blobs` (digests and sizes) from the peer into `store` over a `Purpose::Pull`
    /// session over the link, each verified (see [`transport::pull`]). The session's bytes are
    /// recorded.
    pub fn pull(&self, blobs: &[(Digest, u64)], store: &Store) -> Result<u64, PullError> {
        let link = self.peer.link().ok_or_else(|| {
            PullError::Io(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("peer {} is stopped", self.host()),
            ))
        })?;
        let opened = link.connect(Purpose::Pull, self.peer.node, self.peer.t.connect);
        drop(link);
        let (mut s, _) = opened.map_err(|e| {
            PullError::Io(match e {
                ConnectError::Io(e) => e,
                other => io::Error::other(other.to_string()),
            })
        })?;
        let wire = self.wire(s.at(), 1);
        let res = transport::pull(&mut s, blobs, store, self.peer.t.silence, wire);
        if !matches!(res, Err(PullError::Io(_))) {
            let _ = s.send(&PeerMsg::Done);
        }
        let (sent, received) = s.bytes();
        if let (Some(at), Some((bytes, took))) = (s.at(), s.wire_time()) {
            self.observe_bandwidth(at, bytes, took);
        }
        self.record(PeerEvent::Bytes {
            sent,
            received,
            plain_sent: 0,
            plain_received: *res.as_ref().unwrap_or(&0),
            level: None,
        });
        res
    }

    /// Keep a handle on job session `s` on its link ([`Link::track`]).
    pub fn track(&self, s: &Session) -> Option<crate::remote::transport::Tracked> {
        self.peer.link()?.track(s)
    }

    /// `bytes` of wire moved to or from the peer over `at` in `took`.
    pub fn observe_bandwidth(&self, at: std::net::SocketAddr, bytes: u64, took: Duration) {
        if let Some(l) = self.peer.link() {
            l.observe_bandwidth(at, bytes, took);
        }
    }

    /// The p90 round trip to the peer on the path of its control session, once measured.
    pub fn rtt_p90(&self) -> Option<Duration> {
        let link = self.peer.link()?;
        let at = link.address()?;
        link.rtt_p90(at)
    }

    /// Cores the peer can spare for a transfer: 1 plus the compiles it could admit now (its
    /// last `Load`), at most [`xfer::THREADS_MAX`].
    pub fn spare(&self) -> u32 {
        let free = self.load().map_or(0, |(l, _)| l.free);
        (1 + free).min(u32::from(xfer::THREADS_MAX))
    }

    /// What a transfer over a session to `at` chooses its level from: the wire bandwidth
    /// measured on its route (else the route's prior), the cores the sending and receiving
    /// sides can spare, and whether either end is metered.
    pub fn policy(
        &self,
        at: Option<std::net::SocketAddr>,
        sender_cores: u32,
        receiver_cores: u32,
    ) -> xfer::Policy {
        let link = self.peer.link();
        let measured = (link.as_ref())
            .and_then(|l| Some(l.way(at.or_else(|| l.address())?)))
            .and_then(|w| w.bandwidth);
        let routed = at.zip(link.as_ref()).map(|(a, l)| l.route(a));
        let m = self.model();
        let route = routed.unwrap_or_else(|| m.route());
        let bandwidth = measured
            .or_else(|| m.bandwidth_on(route))
            .unwrap_or_else(|| xfer::prior(route));
        drop(m);
        xfer::Policy {
            bandwidth,
            sender_cores: sender_cores.clamp(1, u32::from(xfer::THREADS_MAX)),
            receiver_cores: receiver_cores.clamp(1, u32::from(xfer::THREADS_MAX)),
            metered: self.metered(),
        }
    }

    /// Whether the link to the peer is metered: at this machine's end of its control
    /// session, or at the peer's as its last `Load` (else its welcome) said.
    pub fn metered(&self) -> bool {
        let st = self.peer.lock();
        st.metered_here
            || st.load.as_ref().map_or_else(
                || st.welcome.as_ref().is_some_and(|w| w.metered),
                |(l, _)| l.metered,
            )
    }

    /// The encoding to ask the peer for on what it sends over a session to `at`, this
    /// machine sparing `here` cores to receive it (the level the test hooks set, if any).
    pub fn wire(&self, at: Option<std::net::SocketAddr>, here: u32) -> crate::remote::proto::Wire {
        let spare = self.spare();
        let p = self.policy(at, spare, here);
        let set = (self.peer.shared.state()).and_then(|st| st.opts.hooks.wire_level());
        crate::remote::proto::Wire {
            level: set.unwrap_or_else(|| xfer::choose_level(&p, xfer::Profile::Binary)),
            threads: spare as u8,
        }
    }

    /// The blobs the peer is known to hold, and how well the rest predict what it lacks.
    pub fn holds(&self) -> Arc<crate::remote::holds::Holds> {
        self.peer.holds.clone()
    }

    /// Job sessions open to the peer now, idle, for the next jobs.
    pub fn sessions_ready(&self) -> usize {
        self.peer.link().map_or(0, |l| l.warm_sessions())
    }

    /// A `Purpose::Job` session over the link: one opened ahead if there is one
    /// ([`crate::remote::transport::Link::connect_job`]).
    pub fn open_job(&self) -> Result<Session, ConnectError> {
        let link = self
            .peer
            .link()
            .ok_or_else(|| ConnectError::Unavailable(format!("peer {} is stopped", self.host())))?;
        link.connect_job(self.peer.node, self.peer.t.connect)
    }

    /// A session for a cargo command that runs there ([`crate::remote::run`]).
    pub fn open_run(&self) -> Result<Session, ConnectError> {
        let link = (self.peer.link())
            .ok_or_else(|| ConnectError::Unavailable(format!("peer {} is stopped", self.host())))?;
        let (s, _) = link.connect(Purpose::Run, self.peer.node, self.peer.t.connect)?;
        Ok(s)
    }

    /// How long the peer may be silent in a session that waits for it.
    pub fn silence(&self) -> Duration {
        self.peer.t.silence
    }

    /// The serve slots the peer's latest `Load` offers this machine, while that `Load` is
    /// recent enough to place by, the peer takes work from it and has no compiles of its own
    /// queued (it refuses jobs then, [`PeerHandle::refused_busy`]): 0 otherwise.
    pub fn live_slots(&self) -> u32 {
        let st = self.peer.lock();
        let Some((load, at)) = &st.load else { return 0 };
        let every = gap_after(load, self.peer.t.load_every);
        let fresh = self.peer.stale(&st).min(every * PLACE_LOADS);
        if at.elapsed() >= fresh || load.pin_needed || load.queued > 0 {
            return 0;
        }
        load.slots_total
    }

    /// Whether the peer can run `tc`: [`PeerHandle::ensure`] of this machine's toolchain.
    pub fn ensure_toolchain(&self, tc: &Arc<Toolchain>) -> ToolchainState {
        self.ensure(&Want::Toolchain(tc.clone()))
    }

    /// Whether the peer has what `want` names; never blocks. The first call for a want asks
    /// the peer (`Checking`); a peer that lacks it is asked once to install it (`Syncing`: it
    /// decides, by its `accept_toolchain_installs`), then asked once more. Answers are kept per
    /// (control session, [`Want::key`]): a new session asks again, and so does a reload, a
    /// `Ready` staying in use until the new answer (on a new session, only if it is the same
    /// peer node's). A sync runs at most once per key until it
    /// is stale ([`SyncRec::stale`]); then the next check syncs again.
    pub fn ensure(&self, want: &Want) -> ToolchainState {
        let fp = want.key();
        let (session, now, reask) = {
            let mut st = self.peer.lock();
            st.last_fp = Some(fp);
            if let Want::Target(c) = want {
                st.targets.insert(fp, c.target.clone());
            }
            let known = st.toolchains.get(&fp).cloned();
            // A `Ready` a reload asks again about: still in use meanwhile.
            let reask = known.is_some() && st.live() && st.recheck.remove(&fp);
            // An answer a stale sync left ([`SyncRec::stale`]): shown while the peer is asked
            // and synced again.
            let resync = st.live()
                && matches!(known, Some(ToolchainState::Unavailable(_)))
                && st.drop_stale_sync(&fp);
            if let Some(s) = known.as_ref().filter(|_| !reask && !resync) {
                return s.clone();
            }
            if !st.live() {
                return ToolchainState::Checking;
            }
            let now = known.unwrap_or(ToolchainState::Checking);
            st.toolchains.insert(fp, now.clone());
            (st.session, now, reask)
        };
        let (h, want2) = (self.clone(), want.clone());
        if let Err(e) = std::thread::Builder::new()
            .name("mmrc-peer-toolchain".into())
            .spawn(move || h.check_toolchain(&want2, session))
        {
            crate::log::limited("peer_thread", |n| {
                let more = crate::log::more(n);
                tracing::warn!("peer {}: checking a toolchain: {e}{more}", self.host())
            });
            let mut st = self.peer.lock();
            if reask {
                st.recheck.insert(fp);
            } else {
                st.toolchains.remove(&fp);
            }
        }
        now
    }

    /// Ask the peer whether it has `want`: `HasToolchain`, or `HasTarget`.
    fn has_toolchain(&self, want: &Want) -> Answer {
        let reply = self.request(|id| match want {
            Want::Toolchain(tc) => PeerMsg::HasToolchain {
                id,
                fingerprint: tc.fingerprint,
                toolchain: tc.id(),
            },
            Want::Target(c) => PeerMsg::HasTarget {
                id,
                toolchain: c.tc.id(),
                clippy: c.clippy,
                target: c.target.clone(),
                identity: c.identity,
            },
        });
        match reply {
            Ok(PeerReply::ToolchainAnswer {
                have, link_tools, ..
            }) => Answer::Have(have, link_tools),
            Ok(other) => Answer::Odd(format!("{} answered {other:?}", self.host())),
            Err(Lost) => Answer::Lost,
        }
    }

    /// Ask the peer to install what `want` names, with the shared syncer for it.
    fn sync(&self, link: &Link, want: &Want) -> Result<(), SyncFail> {
        let shared = &self.peer.shared;
        match want {
            Want::Toolchain(tc) => {
                let syncer = *shared.syncer.lock().unwrap_or_else(|p| p.into_inner());
                syncer(link, self.peer.node, tc)
            }
            Want::Target(c) => {
                let syncer = *shared
                    .target_syncer
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                syncer(link, self.peer.node, &c.tc, &c.target)
            }
        }
    }

    /// The `ensure` check for `want` on control session `session`, on its own thread.
    /// Every outcome is logged; one that arrives after a newer session started is dropped.
    /// A sync under way is waited for, never asked past.
    fn check_toolchain(&self, want: &Want, session: u64) {
        let fp = want.key();
        let host = self.host();
        let label = want.label();
        let what = label.as_str();
        let set = |s: ToolchainState| {
            log_toolchain(host, what, &s);
            self.peer.set_toolchain(fp, s, session);
        };
        let lost = || {
            tracing::info!("peer {host}: session lost while checking {what}");
            let mut st = self.peer.lock();
            if st.session == session {
                st.toolchains.remove(&fp);
            }
        };
        let settle = |end: SyncEnd| match end {
            Some(s) => set(s),
            None => lost(),
        };
        if let Some(end) = self.peer.wait_sync(&fp, session) {
            return settle(end);
        }
        match self.has_toolchain(want) {
            Answer::Have(true, link_tools) => {
                self.note_link_tools(fp, link_tools.clone());
                set(ToolchainState::Ready);
                return self.complete_link_tools(want, &link_tools);
            }
            Answer::Have(false, _) => {}
            Answer::Odd(why) => return set(ToolchainState::Unavailable(why)),
            Answer::Lost => return lost(),
        }
        let link = {
            let mut st = self.peer.lock();
            st.drop_stale_sync(&fp);
            match st.synced.get(&fp) {
                // Asked while another check started a sync: its answer, not ours (waited for
                // with the lock still held: one that ends meanwhile is not missed).
                Some(SyncRec::Running) => {
                    return settle(self.peer.await_sync(st, &fp, session));
                }
                Some(SyncRec::Failed(fail, _)) => {
                    let s = fail.state();
                    drop(st);
                    return set(s);
                }
                Some(SyncRec::Done(..)) => {
                    drop(st);
                    return set(still_lacks(host, what));
                }
                None => {
                    drop(st);
                    let Some(link) = self.peer.link() else {
                        return lost();
                    };
                    let mut st = self.peer.lock();
                    if st.synced.contains_key(&fp) {
                        drop(st);
                        return set(still_lacks(host, what));
                    }
                    st.synced.insert(fp, SyncRec::Running);
                    if st.session == session {
                        st.toolchains.insert(fp, ToolchainState::Syncing);
                    }
                    link
                }
            }
        };
        log_toolchain(host, what, &ToolchainState::Syncing);
        self.peer.shared.wake_all();
        let mut guard = SyncGuard {
            peer: &self.peer,
            fp,
            armed: true,
        };
        let synced = {
            let _one = self.peer.syncing.lock().unwrap_or_else(|p| p.into_inner());
            self.sync(&link, want)
        };
        // Asked again on the session current now, so the answer is not dropped as stale.
        let now = self.peer.lock().session;
        let end = match synced {
            Err(fail) => SyncRec::Failed(fail, Ended::now(now)),
            Ok(()) => {
                let answer = match self.has_toolchain(want) {
                    Answer::Have(true, link_tools) => {
                        self.note_link_tools(fp, link_tools);
                        Some(ToolchainState::Ready)
                    }
                    Answer::Have(false, _) => Some(still_lacks(host, what)),
                    Answer::Odd(why) => Some(ToolchainState::Unavailable(why)),
                    Answer::Lost => None,
                };
                SyncRec::Done(answer, Ended::now(now))
            }
        };
        match &end {
            SyncRec::Failed(fail, _) => log_toolchain(host, what, &fail.state()),
            SyncRec::Done(Some(s), _) => log_toolchain(host, what, s),
            _ => tracing::info!("peer {host}: session lost while checking {what}"),
        }
        guard.armed = false;
        self.peer.finish_sync(fp, end, now);
    }

    /// The peer has the toolchain `want` names, but `theirs` for linker pieces: if this
    /// machine's come with a component ([`crate::setup::brings_link_tools`]), ask the peer, once,
    /// to add it to its copy, as it installs a toolchain it lacks. Until it has, and if it won't,
    /// only links that run those pieces stay here ([`PeerHandle::links_alike`]).
    fn complete_link_tools(&self, want: &Want, theirs: &[Digest]) {
        let Want::Toolchain(tc) = want else { return };
        if theirs.is_empty()
            || theirs.contains(&tc.link_tools)
            || !crate::setup::brings_link_tools(&tc.sysroot)
            || !self.peer.lock().completed.insert(tc.fingerprint)
        {
            return;
        }
        let Some(link) = self.peer.link() else { return };
        let (host, what) = (self.host(), want.label());
        let done = {
            let _one = self.peer.syncing.lock().unwrap_or_else(|p| p.into_inner());
            self.sync(&link, want)
        };
        if let Err(why) = done {
            tracing::info!("peer {host}: links that strip stay here: {what}: {why:?}");
            return;
        }
        if let Answer::Have(true, now) = self.has_toolchain(want) {
            let alike = now.contains(&tc.link_tools);
            self.note_link_tools(tc.fingerprint, now);
            tracing::info!(
                "peer {host}: {what} was given this machine's linker components: links {}",
                if alike { "alike" } else { "differently still" }
            );
            self.peer.shared.wake_all();
        }
    }

    /// Keep the linker pieces `link_tools` the peer answered for toolchain `fp`.
    fn note_link_tools(&self, fp: Digest, link_tools: Vec<Digest>) {
        let mut st = self.peer.lock();
        match link_tools.is_empty() {
            false => st.link_tools.insert(fp, link_tools),
            true => st.link_tools.remove(&fp),
        };
    }

    /// Whether a unit that links runs with `want` there with this machine's linker pieces
    /// ([`crate::toolchain::Toolchain::link_tools`]), as the peer's job server requires: for
    /// this machine's toolchain, its pieces are among those the peer answered (not answered yet:
    /// it may); a target's job links with that target's own `rust-lld` anywhere.
    pub fn links_alike(&self, want: &Want) -> bool {
        match want {
            Want::Toolchain(tc) => (self.peer.lock().link_tools.get(&tc.fingerprint))
                .is_none_or(|l| l.contains(&tc.link_tools)),
            Want::Target(_) => true,
        }
    }

    /// `Ok` if a unit linked here links the same on the peer; otherwise why not.
    pub fn link_compatible(&self, local: &LinkIdentity) -> Result<(), String> {
        match &self.welcome.link {
            None => Err(format!("{} has no link identity", self.host())),
            Some(p) => local.compatible(p),
        }
    }

    /// `"same"`, or `"local: <local cc> vs <peer cc>"` (`"local: peer has no link identity"`).
    pub fn linking(&self, local: &LinkIdentity) -> String {
        linking_text(local, self.welcome.link.as_ref())
    }

    fn model(&self) -> Leaf<'_, PeerModel> {
        self.peer.model()
    }

    /// A job here took `d` beyond its compile, moving few bytes: the fixed cost per job.
    pub fn record_overhead(&self, d: Duration) {
        self.model().record_fixed(d, Instant::now());
    }

    /// A job here finished, over link `route` (`None`: the one new jobs dial first): its
    /// costs learned ([`PeerModel::record_on`]).
    pub fn record_job(&self, j: JobSample, route: Option<Route>) {
        let mut m = self.model();
        let route = route.unwrap_or_else(|| m.route());
        m.record_on(j, route, Instant::now());
    }

    /// How this machine reaches the peer at `at`.
    pub fn route_of(&self, at: std::net::SocketAddr) -> Option<Route> {
        self.peer.link().map(|l| l.route(at))
    }

    /// What a job here moving `bytes` costs beyond its compile, once one was measured.
    pub fn overhead(&self, bytes: Option<u64>) -> Option<Duration> {
        self.model().overhead(bytes, Instant::now())
    }

    /// [`PeerHandle::expect`]'s total for a job sending `bytes`, with no uploads ahead of it.
    pub fn finish(&self, here: Duration, bytes: Option<u64>) -> Option<Duration> {
        let moves = Moves {
            up: bytes.unwrap_or(0),
            down: 0,
        };
        Some(self.expect(here, moves, Duration::ZERO)?.total())
    }

    /// How long a job whose compile here takes `here` and that moves `moves` would take on
    /// this peer behind uploads that take `ahead`, over the way its control session takes,
    /// once its overhead was measured ([`PeerModel::expect`]).
    pub fn expect(&self, here: Duration, moves: Moves, ahead: Duration) -> Option<Finish> {
        let now = Instant::now();
        let (heartbeat, cost) = match self.peer.shared.state() {
            Some(st) => (
                st.opts.peer_heartbeat,
                Duration::from_millis(
                    st.cfg()
                        .metered_cost_ms
                        .unwrap_or(crate::remote::metered::COST_MS_PER_MB),
                ),
            ),
            None => (
                crate::daemon::server::PEER_HEARTBEAT,
                Duration::from_millis(crate::remote::metered::COST_MS_PER_MB),
            ),
        };
        let detect =
            crate::remote::job_client::silence_for(self.rtt_p90(), heartbeat, self.peer.t.silence);
        let way = self.way().map(|w| crate::remote::paths::Way {
            metered: w.metered || self.metered(),
            ..w
        });
        (self.model()).expect(way.as_ref(), here, moves, ahead, detect, cost, now)
    }

    /// The queue of uploads over the way out to the peer ([`crate::remote::uplink`]); peers
    /// reached the same way share it.
    pub fn uplink(&self) -> Arc<crate::remote::uplink::Uplink> {
        let at = (self.peer.link()).and_then(|l| l.address().map(|at| (at, l.route(at))));
        self.peer.shared.uplinks.to(self.node(), at)
    }

    /// Seconds one plaintext byte of inputs takes to the peer; 0 while not measured.
    pub fn per_byte(&self) -> f64 {
        let way = self.way();
        self.model().per_byte(way.as_ref(), Instant::now())
    }

    /// `bytes` of plaintext outputs came back over `route` in `took`, or were `given_up` then:
    /// [`PeerModel::came_back`], as slow too if they took far longer than expected.
    pub fn came_back(&self, route: Route, bytes: u64, took: Duration, given_up: bool) {
        let slow = given_up || took > self.pull_time(bytes) * 3 + Duration::from_secs(5);
        (self.model()).came_back(route, bytes, took, slow, Instant::now());
    }

    /// How long `bytes` of outputs take to come back from the peer over the way its control
    /// session takes ([`PeerModel::moving_on`]).
    pub fn pull_time(&self, bytes: u64) -> Duration {
        let way = self.way();
        self.model().moving_on(way.as_ref(), bytes)
    }

    /// What placement needs of the way the peer's control session takes, once it is up.
    fn way(&self) -> Option<crate::remote::paths::Way> {
        let link = self.peer.link()?;
        let at = link.address()?;
        Some(link.way(at))
    }

    /// Whether units may go to the peer speculatively: not over a metered or degraded way.
    pub fn speculation_allowed(&self) -> bool {
        !self.metered() && self.way().is_none_or(|w| !w.metered && !w.degraded)
    }

    /// Send `blobs` (digests and sizes, each in `store`) ahead to the peer's store over a
    /// `Purpose::Push` session of its own ([`PeerHandle::push_on`]), then end it. Returns the
    /// plaintext bytes sent.
    pub fn push(
        &self,
        blobs: &[(Digest, u64)],
        store: &Store,
        yield_most: Duration,
    ) -> io::Result<u64> {
        let mut s = None;
        let blobs: Vec<Ahead> = (blobs.iter())
            .map(|(d, n)| Ahead::Blob(*d, *n, None))
            .collect();
        let res = self.push_on(&mut s, &blobs, store, yield_most);
        self.end_push(s);
        res
    }

    /// Send `blobs` ahead to the peer's store over `session` (a `Purpose::Push` session,
    /// opened here when `None`, and left open for the next push), several to an offer
    /// ([`OFFER_BLOBS`], [`OFFER_BYTES`]). The jobs' inputs go first: before each offer, wait up
    /// to `yield_most` while any upload has the uplink ([`PeerHandle::link_free`]), and stop if
    /// it is still busy then, once the way to the peer is metered or degraded, or while jobs
    /// there read too little of what was pushed ([`crate::remote::holds::Holds::ahead_pays`]).
    /// The peer takes only the blobs its store lacks; those it is known to hold aren't offered.
    /// A failure drops the session. Returns the plaintext bytes sent.
    pub fn push_on(
        &self,
        session: &mut Option<Session>,
        blobs: &[Ahead],
        store: &Store,
        yield_most: Duration,
    ) -> io::Result<u64> {
        if session.is_none() {
            let link = (self.peer.link()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("peer {} is stopped", self.host()),
                )
            })?;
            let opened = link.connect(Purpose::Push, self.peer.node, self.peer.t.connect);
            drop(link);
            let (s, _) = opened.map_err(|e| match e {
                ConnectError::Io(e) => e,
                other => io::Error::other(other.to_string()),
            })?;
            *session = Some(s);
        }
        let s = session.as_mut().expect("opened above");
        let (sent0, received0) = s.bytes();
        let wire0 = s.wire_time().unwrap_or_default();
        let mut plain = 0;
        let res = self.push_over(s, blobs, store, yield_most, &mut plain);
        let whole = !matches!(res, Ok(Went::Midway) | Err(_));
        let (sent, received) = s.bytes();
        if let (Some(at), Some((bytes, took))) = (s.at(), s.wire_time())
            && bytes > wire0.0
        {
            self.observe_bandwidth(at, bytes - wire0.0, took.saturating_sub(wire0.1));
        }
        self.record(PeerEvent::Bytes {
            sent: sent - sent0,
            received: received - received0,
            plain_sent: plain,
            plain_received: 0,
            level: None,
        });
        if let Some(st) = self.peer.shared.state() {
            st.stats.sent_ahead.fetch_add(plain, Ordering::Relaxed);
        }
        if !whole {
            *session = None;
        }
        res.map(|_| plain)
    }

    /// End a push session ([`PeerHandle::push_on`]): `Done`, then wait while the peer stores
    /// what came and closes.
    pub fn end_push(&self, session: Option<Session>) {
        if let Some(mut s) = session
            && s.send(&PeerMsg::Done).is_ok()
        {
            let until = Instant::now() + self.peer.t.silence;
            while Instant::now() < until && s.recv(self.peer.t.silence).is_ok() {}
        }
    }

    /// Wait up to `most` until no upload with more than next to nothing to send has the uplink
    /// to the peer ([`crate::remote::uplink`]). False if one still has.
    fn link_free(&self, most: Duration) -> bool {
        let up = self.uplink();
        let until = Instant::now() + most;
        while up.busy().1 > 0 {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    fn push_over(
        &self,
        s: &mut Session,
        blobs: &[Ahead],
        store: &Store,
        yield_most: Duration,
        plain: &mut u64,
    ) -> io::Result<Went> {
        let mut rest = blobs;
        while !rest.is_empty() {
            if !self.link_free(yield_most)
                || !self.speculation_allowed()
                || !self.peer.holds.ahead_pays(Instant::now())
            {
                return Ok(Went::Stopped);
            }
            let (offer, taken) = self.next_offer(rest, store);
            rest = &rest[taken..];
            if !offer.is_empty() && !self.push_offer(s, &offer, store, plain)? {
                return Ok(Went::Midway);
            }
        }
        Ok(Went::All)
    }

    /// What the next offer of `blobs` names, and how many of them it covers: files alone or
    /// blobs of `store` alone, without those that are gone or that the peer is known to hold.
    fn next_offer(&self, blobs: &[Ahead], store: &Store) -> (Vec<Offered>, usize) {
        let mut out: Vec<Offered> = Vec::new();
        let (mut taken, mut bytes) = (0, 0);
        for ahead in blobs {
            let other = (out.first()).is_some_and(|o| o.data.is_some() != ahead.is_file());
            if other || out.len() >= OFFER_BLOBS {
                break;
            }
            // A file is read whole and hashed: what is sent is what was hashed.
            let one = match ahead {
                Ahead::Blob(d, n, path) => store.has_blob_sized(d, *n).then(|| Offered {
                    digest: *d,
                    size: *n,
                    data: None,
                    path: path.clone(),
                }),
                Ahead::File(p) => std::fs::read(p).ok().map(|data| Offered {
                    digest: crate::mark::digest(blake3::Hasher::new().update(&data)),
                    size: data.len() as u64,
                    data: Some(data),
                    path: p.to_str().map(str::to_string),
                }),
            };
            let new = |o: &Offered| {
                !self.peer.holds.has(&o.digest) && !out.iter().any(|x| x.digest == o.digest)
            };
            if let Some(o) = one.filter(new) {
                if !out.is_empty() && bytes + o.size > OFFER_BYTES {
                    break;
                }
                bytes += o.size;
                out.push(o);
            }
            taken += 1;
        }
        (out, taken)
    }

    /// Offer the peer `offer` and send what it lacks. False once jobs' uploads have the uplink
    /// for longer than the peer waits for a frame: the rest of the blob is not sent, and the
    /// session is of no more use.
    fn push_offer(
        &self,
        s: &mut Session,
        offer: &[Offered],
        store: &Store,
        plain: &mut u64,
    ) -> io::Result<bool> {
        let set = (self.peer.shared.state()).and_then(|st| st.opts.hooks.wire_level());
        let mut held = PushBases::default();
        for o in offer {
            let b = self.push_bases((o.digest, o.size), o.path.as_deref(), store);
            held.earlier.extend(b.earlier);
            held.held.extend(b.held);
            held.files.extend(b.files);
        }
        let proofs = self.push_proofs(offer, &mut held, store);
        // How long the offer takes, but for the waits for jobs. The peer answers once it took what
        // was sent before, so what the socket held back of that counts here.
        let (began, mut waited) = (Instant::now(), Duration::ZERO);
        s.send(&PeerMsg::Offer {
            list: offer.iter().map(|o| (o.digest, o.size)).collect(),
            proofs,
        })?;
        let need = loop {
            match s.recv(self.peer.t.silence)? {
                PeerReply::Need(list) => break list,
                PeerReply::Heartbeat => {}
                // It takes none of these now: they are not held there, and may be offered again.
                PeerReply::Refuse(Refusal::Busy) => return Ok(true),
                PeerReply::Refuse(r) => return Err(io::Error::other(r.to_string())),
                other => return Err(io::Error::other(format!("unexpected {other:?}"))),
            }
        };
        let of = |d: &Digest| offer.iter().find(|o| o.digest == *d);
        let Some(needed) = (need.iter().map(|(d, _)| of(d))).collect::<Option<Vec<_>>>() else {
            return Err(io::Error::other("the peer asked for a blob not offered"));
        };
        let holds = &self.peer.holds;
        let got = |o: &Offered| {
            holds.add([&o.digest]);
            if let Some(path) = o.path.as_deref().filter(|_| o.size >= EARLIER_MIN) {
                holds.version(path, o.digest);
            }
        };
        for o in (offer.iter()).filter(|o| need.iter().all(|(d, _)| *d != o.digest)) {
            got(o);
        }
        if need.is_empty() {
            return Ok(true);
        }
        let p = self.policy(s.at(), 1, self.spare());
        let level = |profile| set.unwrap_or_else(|| xfer::choose_level_here(&p, profile));
        let (rmetas, earlier) = (&held.held, &held.earlier);
        let files: Vec<std::path::PathBuf> = (needed.iter())
            .map(|o| o.path.as_deref().unwrap_or_default().into())
            .collect();
        let bases = if offer[0].data.is_some() {
            StoreBases::from_files(vec![store], &need, &files, rmetas, earlier)
        } else {
            StoreBases::new(vec![store], &need, rmetas, earlier)
        }
        .holding_files(&held.files);
        let enc = xfer::Encoding {
            level: &level,
            threads: 1,
            bases: Some(&bases),
        };
        let mut gave_way = false;
        let moved = xfer::send(
            &need,
            &mut |i| match &needed[i].data {
                Some(data) => Ok(Some(Box::new(&data[..]) as Box<dyn io::Read>)),
                None => Ok(Some(
                    Box::new(store.open_blob(&needed[i].digest)?) as Box<dyn io::Read>
                )),
            },
            false,
            &enc,
            &mut |frame| {
                let Some(m) = PeerMsg::of_frame(frame) else {
                    return Err(io::Error::other("a blob went missing"));
                };
                let asked = Instant::now();
                gave_way = !self.link_free(self.peer.t.silence / 3);
                waited += asked.elapsed();
                if gave_way {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                s.send(&m)
            },
        );
        match moved {
            Ok(m) => {
                *plain += m.plain;
                let took = began.elapsed().saturating_sub(waited);
                let all = needed.iter().map(|o| o.size).sum::<u64>().max(1);
                for o in needed {
                    let share = took.mul_f64(o.size as f64 / all as f64);
                    holds.went_ahead(o.digest, o.size, share, Instant::now());
                    got(o);
                }
                Ok(true)
            }
            Err(_) if gave_way => Ok(false),
            Err(xfer::SendError::Emit(e) | xfer::SendError::Read(_, e)) => Err(e),
            Err(xfer::SendError::Changed(_)) => {
                Err(io::Error::other("a blob changed in the store"))
            }
        }
    }

    /// What a push of blob `b` (digest and size; the file at client path `path`, if known)
    /// goes against: the version of `path` and the rmeta of an rlib the peer got last, when it
    /// holds them and this machine does, in `store` or (the rmeta) as the file there now
    /// ([`held_rmeta`]).
    fn push_bases(&self, b: (Digest, u64), path: Option<&str>, store: &Store) -> PushBases {
        let mut out = PushBases::default();
        let Some(path) = path.filter(|_| b.1 >= EARLIER_MIN) else {
            return out;
        };
        let holds = &self.peer.holds;
        out.earlier = (holds.version_at(path))
            .filter(|d| *d != b.0 && holds.has(d) && store.has_blob(d))
            .map(|e| (b.0, e))
            .into_iter()
            .collect();
        let state = self.peer.shared.state();
        let hash = |f: &std::path::Path| match &state {
            Some(st) => st.hc.hash_file(f),
            None => crate::store::hash_path(f),
        };
        match held_rmeta(path, |_| None, holds, store, &hash) {
            Some((d, None)) => out.held.push(d),
            Some((d, Some(f))) => out.files.push((d, f)),
            None => {}
        }
        out
    }

    /// The proofs to the peer that this machine holds the blobs of `offer` and those of `bases`;
    /// a base that can't be proved goes.
    fn push_proofs(
        &self,
        offer: &[Offered],
        bases: &mut PushBases,
        store: &Store,
    ) -> Vec<(Digest, Proof)> {
        let mut ds: Vec<Digest> = offer.iter().map(|o| o.digest).collect();
        ds.extend(bases.earlier.iter().map(|(_, e)| *e));
        ds.extend(&bases.held);
        ds.extend(bases.files.iter().map(|(f, _)| *f));
        let files = &bases.files;
        let marks = marks_of(&ds, &|x| -> io::Result<Box<dyn io::Read + '_>> {
            let data = (offer.iter()).find_map(|o| o.data.as_deref().filter(|_| o.digest == *x));
            if let Some(data) = data {
                return Ok(Box::new(data));
            }
            match files.iter().find(|(f, _)| f == x) {
                Some((_, f)) => Ok(Box::new(std::fs::File::open(f)?)),
                None => Ok(Box::new(store.open_blob(x)?)),
            }
        });
        bases.earlier.retain(|(_, e)| marks.contains_key(e));
        bases.held.retain(|r| marks.contains_key(r));
        bases.files.retain(|(r, _)| marks.contains_key(r));
        // The node this machine says hello as.
        let by = Prover::new(&self.peer.node, &self.node());
        marks.iter().map(|(d, m)| (*d, by.proof(m))).collect()
    }

    /// Whether the peer has a slot free that no job of ours on its way takes.
    pub fn slot_open(&self) -> bool {
        let share = self.model().compiling_share();
        let st = self.peer.lock();
        (st.load.as_ref()).is_some_and(|(l, _)| l.queued == 0 && l.free > st.coming(share))
    }

    /// How long a job sent now would wait there for a slot ([`slot_wait`]), a compile here
    /// taking `typical`: not at all with one free. `sent`: the job is on its way already.
    pub fn slot_wait(&self, typical: Duration, sent: bool) -> Duration {
        let (share, speed) = {
            let m = self.model();
            (m.compiling_share(), m.speed(Instant::now()))
        };
        let st = self.peer.lock();
        let Some((l, _)) = &st.load else {
            return Duration::ZERO;
        };
        let mine = u32::from(sent);
        if l.free > st.coming(share).saturating_sub(mine) {
            return Duration::ZERO;
        }
        let before = st.waiting().saturating_sub(mine);
        slot_wait(l.slots_in_use, before, typical.mul_f64(speed))
    }

    /// A job was lost with the peer: it went silent or broke off (a crash, a bad network).
    pub fn lost_job(&self) {
        self.peer.went_silent();
    }

    /// No session for a job could be opened: the next may be lost if the peer still counts as up
    /// (a bad network). One whose control session ended restarts or left.
    pub fn no_job_session(&self) {
        if self.peer.lock().up {
            self.lost_job();
        }
    }

    /// Whether a job was lost with the peer, or its session went silent, in the last
    /// [`LOST_LATELY`]: the next job may be lost too.
    pub fn lost_lately(&self) -> bool {
        (*(self.peer.lost_job.lock()).unwrap_or_else(|p| p.into_inner()))
            .is_some_and(|at| at.elapsed() < LOST_LATELY)
    }

    /// The peer refused a job `Busy` (compiles of its own queued, as many sessions as it
    /// serves) or kept one queued too long:
    /// until its next `Load` it counts as having compiles of its own queued, so no further job
    /// goes to it on the stale one.
    pub fn refused_busy(&self) {
        if let Some((l, _)) = self.peer.lock().load.as_mut() {
            l.queued = l.queued.max(1);
        }
    }

    /// How attractive the peer is now for a unit that needs `wants` (and, linking, link
    /// identity `link`) and is predicted to need `predicted` bytes ([`score`], over 0), with
    /// what it must have there; else the one thing that keeps it from taking the unit.
    fn room(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
    ) -> Result<(u32, Want), NoRoom> {
        let want = self.want(wants).ok_or(NoRoom::OtherHost)?;
        let share = self.model().compiling_share();
        let score = {
            let st = self.peer.lock();
            let Some((load, at)) = &st.load else {
                return Err(NoRoom::Silent(None));
            };
            // Placement wants a recent `Load`; the session's adapted
            // `peer_stale` only says when it is lost.
            let every = gap_after(load, self.peer.t.load_every);
            let fresh = self.peer.stale(&st).min(every * PLACE_LOADS);
            if at.elapsed() >= fresh {
                return Err(NoRoom::Silent(Some(at.elapsed())));
            }
            match st.toolchains.get(&want.key()) {
                Some(ToolchainState::Ready) => {}
                s => {
                    let s = s.map_or("not checked yet".into(), ToolchainState::text);
                    return Err(NoRoom::Toolchain(s));
                }
            }
            let coming = st.coming(share);
            let taken = st.memory_coming(share);
            match score(
                load,
                self.welcome.cores,
                coming,
                predicted.saturating_add(taken),
            ) {
                0 if load.queued > 0 => return Err(NoRoom::Queue(load.queued)),
                // It waits there for the next one: any peer with a slot free is better. The job
                // that ends then gives its memory back, so what is on its way doesn't count.
                0 if load.free <= coming && roomy(load, predicted) && st.may_wait(share) => 0,
                0 if load.free <= coming => {
                    return Err(NoRoom::Slots {
                        used: load.slots_total.saturating_sub(load.free),
                        total: load.slots_total,
                        coming: st.unseen.len() as u32,
                    });
                }
                0 => {
                    return Err(NoRoom::Memory {
                        needs_mb: predicted >> 20,
                        free_mb: load.mem_headroom_mb.saturating_sub(taken >> 20),
                    });
                }
                s => s,
            }
        };
        if link.is_some_and(|l| self.link_compatible(l).is_err())
            || (wants.links && !self.links_alike(&want))
        {
            return Err(NoRoom::Links);
        }
        Ok((score, want))
    }

    /// The serve slots of a peer that could take the unit but for having none of them free and
    /// enough jobs waiting for the next ([`PeerHandle::room`]), and how many compiles get one
    /// before it there: those queued, and those on their way that its last `Load` does not show.
    fn full(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
    ) -> Option<(u32, u32)> {
        let queued = match self.room(wants, link, predicted) {
            Err(NoRoom::Queue(n)) => n,
            Err(NoRoom::Slots { .. }) => 0,
            _ => return None,
        };
        let share = self.model().compiling_share();
        let before = {
            let st = self.peer.lock();
            queued + st.coming(share).max(st.waiting())
        };
        let want = self.want(wants)?;
        if link.is_some_and(|l| self.link_compatible(l).is_err())
            || (wants.links && !self.links_alike(&want))
        {
            return None;
        }
        let slots = self.load()?.0.slots_total;
        (slots > 0).then_some((slots, before))
    }

    /// Its RAM and its slots, for [`keep_big_free`].
    fn size(&self) -> Size {
        let share = self.model().compiling_share();
        let st = self.peer.lock();
        let (slots, free) = (st.load.as_ref()).map_or((0, 0), |(l, _)| (l.slots_total, l.free));
        Size {
            ram: st.ram,
            slots,
            free: free.saturating_sub(st.coming(share)),
        }
    }

    /// The slots the peer's last `Load` said were free.
    pub fn free_slots(&self) -> u32 {
        self.load().map_or(0, |(l, _)| l.free)
    }

    /// A job on the peer over `at` ended; `broke`: a session of it was lost on the way.
    pub fn observe_job(&self, at: std::net::SocketAddr, broke: bool) {
        if let Some(l) = self.peer.link() {
            l.observe_job(at, broke);
        }
    }

    /// A copy of what was learned about this peer.
    pub fn costs(&self) -> PeerModel {
        self.model().clone()
    }

    /// Whether a unit may go here whatever the planner says: the first time, and
    /// then once per [`PROBE_EVERY`] ([`PROBE_BROKEN_EVERY`] over a way most jobs broke on),
    /// never over a metered or degraded way; true takes the turn.
    pub fn try_probe(&self) -> bool {
        let Some(every) = self.way().map_or(Some(PROBE_EVERY), |w| probe_every(&w)) else {
            return false;
        };
        if self.metered() {
            return false;
        }
        let mut g = leaf::lock(&self.peer.last_probe, "peer last probe");
        if g.is_some_and(|at| at.elapsed() < every) {
            return false;
        }
        *g = Some(Instant::now());
        true
    }

    /// Count `what` for the peer's `status`.
    pub fn record(&self, what: PeerEvent) {
        let p = &self.peer;
        match what {
            PeerEvent::Compiled => {
                p.compiles.fetch_add(1, Ordering::Relaxed);
            }
            PeerEvent::Fallback => {
                p.fallbacks.fetch_add(1, Ordering::Relaxed);
            }
            PeerEvent::Bytes {
                sent,
                received,
                plain_sent,
                plain_received,
                level,
            } => {
                p.bytes_sent.fetch_add(sent, Ordering::Relaxed);
                p.bytes_received.fetch_add(received, Ordering::Relaxed);
                p.plain_sent.fetch_add(plain_sent, Ordering::Relaxed);
                p.plain_received
                    .fetch_add(plain_received, Ordering::Relaxed);
                if let Some(l) = level {
                    p.level.store(l.clamp(0, 100) as u8 + 1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Send the request `make(id)` (with a fresh id) on the control session and wait for its
    /// reply, or `Lost` when the session ends first. No other timeout.
    pub fn request(&self, make: impl FnOnce(u64) -> PeerMsg) -> Result<PeerReply, Lost> {
        let ctl = self.peer.ctl().ok_or(Lost)?;
        let (id, rx, _) = ctl.register(false)?;
        ctl.send(&make(id))?;
        rx.recv().map_err(|_| Lost)
    }

    /// [`PeerHandle::request`], giving up after `within` (the id is forgotten: a late reply
    /// is dropped).
    pub fn request_within(
        &self,
        make: impl FnOnce(u64) -> PeerMsg,
        within: Duration,
    ) -> Result<PeerReply, Lost> {
        let ctl = self.peer.ctl().ok_or(Lost)?;
        let (id, rx, _) = ctl.register(false)?;
        ctl.send(&make(id))?;
        let r = rx.recv_timeout(within).map_err(|_| Lost);
        if r.is_err() {
            ctl.pending().replies.remove(&id);
        }
        r
    }

    /// [`PeerHandle::request`] for a unit, which waits for the reply: `Lost` also when none
    /// came within the session's effective `peer_stale` (its `Load`s go on while its store
    /// hangs), and at once from then on, until the peer answers such a question again.
    fn ask(&self, make: impl FnOnce(u64) -> PeerMsg) -> Result<PeerReply, Lost> {
        let ctl = self.peer.ctl().filter(|c| !c.pending().stuck).ok_or(Lost)?;
        let (id, rx, _) = ctl.register(false)?;
        ctl.send(&make(id))?;
        self.answer(&ctl, id, &rx)
    }

    /// The reply to question `id` of a unit ([`PeerHandle::ask`]).
    fn answer(&self, ctl: &Ctl, id: u64, rx: &Replies) -> Result<PeerReply, Lost> {
        let within = {
            let st = self.peer.lock();
            self.peer.stale(&st)
        };
        match rx.recv_timeout(within) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            r => return r.map_err(|_| Lost),
        }
        let mut p = ctl.pending();
        if p.replies.remove(&id).is_none() {
            // Just answered, or lost.
            drop(p);
            return rx.recv().map_err(|_| Lost);
        }
        p.stuck = true;
        drop(p);
        crate::log::limited("peer_stuck", |n| {
            let more = crate::log::more(n);
            tracing::warn!(
                "peer {}: no answer about a unit in {} s: it is asked nothing until it answers{more}",
                self.host(),
                within.as_secs()
            )
        });
        Err(Lost)
    }

    /// [`PeerHandle::ask`], keeping the id open for one later push (see [`Watch`]). Given up,
    /// what the late reply may grant is released.
    pub fn request_then_watch(
        &self,
        make: impl FnOnce(u64) -> PeerMsg,
    ) -> Result<(PeerReply, Watch), Lost> {
        let ctl = self.peer.ctl().filter(|c| !c.pending().stuck).ok_or(Lost)?;
        let (id, rx, pushes) = ctl.register(true)?;
        let (tx, prx) = pushes.ok_or(Lost)?;
        let watch = Watch {
            ctl: ctl.clone(),
            id,
            tx,
            rx: prx,
        };
        ctl.send(&make(id))?;
        let reply = self.answer(&ctl, id, &rx).inspect_err(|_| {
            if !ctl.pending().lost {
                let _ = ctl.send(&PeerMsg::Release { id, stored: false });
            }
        })?;
        Ok((reply, watch))
    }

    /// Send `m` on the control session; no reply is expected.
    pub fn send(&self, m: PeerMsg) -> Result<(), Lost> {
        self.peer.ctl().ok_or(Lost)?.send(&m)
    }

    /// The manifests the peer's stores keep under `prekey` (`Lookup` → `Manifests`).
    pub fn lookup(&self, prekey: &Digest) -> Result<Vec<DepInfo>, Lost> {
        let prekey = *prekey;
        match self.ask(|id| PeerMsg::Lookup { id, prekey })? {
            PeerReply::Manifests { list, .. } => Ok(list),
            other => {
                crate::log::limited("peer_reply", |n| {
                    let more = crate::log::more(n);
                    tracing::warn!("peer {}: Lookup answered {other:?}{more}", self.host())
                });
                Err(Lost)
            }
        }
    }

    /// The peer's entry for `key`, if it has one that is not dir-bound (`Get` → `EntryReply`).
    pub fn get(&self, key: &Digest) -> Result<Option<Entry>, Lost> {
        let key = *key;
        match self.ask(|id| PeerMsg::Get { id, key })? {
            PeerReply::EntryReply { entry, .. } => Ok(entry),
            other => {
                crate::log::limited("peer_reply", |n| {
                    let more = crate::log::more(n);
                    tracing::warn!("peer {}: Get answered {other:?}{more}", self.host())
                });
                Err(Lost)
            }
        }
    }
}

/// A peer's stored result for this unit, checked against our own files: for
/// each of the peer's manifests for `unit.prekey`, newest first, compute the full key here and
/// `get` it. The first non-dir-bound entry whose outputs are all this unit's
/// ([`crate::daemon::ingest::entry_outputs`]) wins: its blobs are pulled into `store` (each
/// verified), it is stored under that key with `remote = true`, and its manifest is added.
/// A key that can't be computed here, a pull that fails, or one that is not `worth` it is a
/// miss; `Lost` if the control session ends first.
pub fn fetch(
    peer: &PeerHandle,
    unit: &crate::daemon::ingest::Unit,
    hc: &crate::hashcache::HashCache,
    store: &Store,
    worth: Worth<'_>,
) -> Result<Option<(Digest, Entry)>, Lost> {
    fetch_listed(peer, peer.lookup(&unit.prekey)?, unit, hc, store, worth)
}

/// Whether a stored result is worth pulling, given the bytes to pull and the milliseconds its
/// compile would take here (0: not known).
pub type Worth<'a> = &'a dyn Fn(u64, u64) -> bool;

/// [`fetch`], given the manifests `peer` answered for `unit.prekey` (its `Lookup`): a caller
/// that asked several peers pulls from one of them only.
pub fn fetch_listed(
    peer: &PeerHandle,
    manifests: Vec<DepInfo>,
    unit: &crate::daemon::ingest::Unit,
    hc: &crate::hashcache::HashCache,
    store: &Store,
    worth: Worth<'_>,
) -> Result<Option<(Digest, Entry)>, Lost> {
    for m in manifests {
        let Ok(key) = crate::key::full_key(&unit.prekey, &m, &unit.env, hc, &unit.roots) else {
            continue;
        };
        let Some(mut entry) = peer.get(&key)?.filter(|e| !e.dir_bound) else {
            continue;
        };
        if let Err(e) = crate::daemon::ingest::entry_outputs(&entry, &unit.args, &unit.roots) {
            crate::log::limited_for("peer_fetch", peer.host(), |n| {
                let more = crate::log::more(n);
                tracing::warn!("peer {}: a stored result: {e}{more}", peer.host())
            });
            continue;
        }
        let blobs: Vec<Digest> = entry.outputs.iter().map(|o| o.digest).collect();
        // Held against eviction until the entry that uses them is stored.
        let _held = store.pending(&blobs);
        // A blob here cut short (a crash) is pulled again.
        let mut missing: Vec<(Digest, u64)> = (entry.outputs.iter())
            .filter(|o| !store.has_blob_sized(&o.digest, o.size))
            .map(|o| (o.digest, o.size))
            .collect();
        missing.sort_unstable();
        missing.dedup_by_key(|(d, _)| *d);
        let here_ms =
            crate::daemon::saved::here(entry.compile_ms, peer.costs().speed(Instant::now()));
        if !missing.is_empty() && !worth(missing.iter().map(|(_, size)| size).sum(), here_ms) {
            return Ok(None);
        }
        if !missing.is_empty()
            && let Err(e) = peer.pull(&missing, store)
        {
            crate::log::limited_for("peer_fetch", peer.host(), |n| {
                let more = crate::log::more(n);
                tracing::warn!("peer {}: pulling a stored result: {e}{more}", peer.host())
            });
            return Ok(None);
        }
        entry.remote = true;
        entry.prekey = Some(unit.prekey);
        entry.compile_ms = here_ms;
        let stored = store
            .put(&key, &entry)
            .and_then(|()| store.add_manifest(&unit.prekey, &m));
        if let Err(e) = stored {
            crate::log::limited("store_put", |n| {
                tracing::warn!("storing a peer's result: {e}{}", crate::log::more(n))
            });
            return Ok(None);
        }
        crate::daemon::handle::claim(store, &key, &entry, &unit.roots);
        return Ok(Some((key, entry)));
    }
    Ok(None)
}

/// The registry: the configured peers in config order, and this daemon's node.
#[derive(Default)]
struct Registry {
    state: Option<Weak<State>>,
    node: NodeId,
    list: Vec<Arc<Peer>>,
    /// The daemon's test hooks (the ownership override).
    hooks: crate::daemon::hooks::Hooks,
    /// Set by [`Peers::stop_all`] (under `reloads`): from then on nothing starts, so a reload
    /// racing the daemon's exit never leaves an ssh behind.
    stopped: bool,
}

/// Announcing this machine to the local network (discovery's registration): switched on or
/// off as each config put in force says ([`Config::advertise`]). Dropping it ends
/// the announcement.
pub trait Announce: Send + Sync {
    /// Announce this machine (`on`), or stop announcing it; nothing if it already is as asked.
    fn announce(&self, on: bool);
}

/// This daemon's peers.
pub struct Peers {
    /// The peers and what they share (a leaf lock: [`Peer`]).
    reg: Mutex<Registry>,
    shared: Arc<Shared>,
    /// Held by a reload or `stop_all` throughout (they stop peers without `reg`, which every
    /// compile takes): one at a time.
    reloads: Mutex<()>,
    /// The daemon's discovery ([`Peers::set_announcer`]), announcing as the config in force
    /// says; dropped by `stop_all`.
    announcer: Mutex<Option<Box<dyn Announce>>>,
}

impl Default for Peers {
    fn default() -> Self {
        Peers {
            reg: Mutex::new(Registry::default()),
            shared: Arc::new(Shared {
                wakers: Mutex::new(Wakers::new()),
                came_up: AtomicU64::new(0),
                comers: Mutex::new(Wakers::new()),
                syncer: Mutex::new(crate::remote::install::request),
                target_syncer: Mutex::new(crate::remote::install::request_target),
                upgrader: Mutex::new(crate::farm::upgrade_exchange::over_link),
                upgrades: Mutex::new(HashMap::new()),
                served: Mutex::new(Served::default()),
                state: Mutex::new(None),
                ready: Mutex::default(),
                hosts: Mutex::default(),
                build: Mutex::default(),
                asked: Mutex::default(),
                client_built: Mutex::default(),
                uplinks: Default::default(),
            }),
            reloads: Mutex::new(()),
            announcer: Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for Peers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hosts: Vec<String> = self
            .lock()
            .list
            .iter()
            .map(|p| p.host().to_string())
            .collect();
        f.debug_struct("Peers").field("hosts", &hosts).finish()
    }
}

impl Drop for Peers {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl Peers {
    /// Stop every peer: its control session and its link. The daemon calls it on its way out,
    /// which drops no `State`.
    pub fn stop_all(&self) {
        let _one = self.reloads.lock().unwrap_or_else(|p| p.into_inner());
        // Taken out first: `pick`, `owner` and
        // `status` take the registry lock.
        let list = {
            let mut reg = self.lock();
            reg.stopped = true;
            std::mem::take(&mut reg.list)
        };
        for p in list {
            p.stop();
        }
        // Dropped: its goodbye goes out.
        drop(self.announcer().take());
    }

    /// Write the peers' `Ready` toolchains to the state dir ([`READY_FILE`]) if they changed.
    pub fn save_ready(&self) {
        self.shared.save_ready();
    }

    fn announcer(&self) -> MutexGuard<'_, Option<Box<dyn Announce>>> {
        self.announcer.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Hand over the daemon's discovery: from now on it announces this machine exactly while
    /// this machine serves peers ([`Config::serve_peers`]: browsing alone otherwise),
    /// set now and at each reload, until `stop_all` drops it. Taken under the reload lock, so
    /// a reload meanwhile is never missed. After `stop_all` it is dropped at once (never
    /// announcing).
    pub fn set_announcer(&self, a: Box<dyn Announce>) {
        let _one = self.reloads.lock().unwrap_or_else(|p| p.into_inner());
        let (stopped, state) = {
            let reg = self.lock();
            (reg.stopped, reg.state.as_ref().and_then(Weak::upgrade))
        };
        if stopped {
            return;
        }
        a.announce(state.is_some_and(|st| st.cfg().serve_peers()));
        *self.announcer() = Some(a);
    }

    fn lock(&self) -> Leaf<'_, Registry> {
        leaf::lock(&self.reg, "peer registry")
    }

    /// Start one link and one control thread per member of the farm, and follow the members.
    pub fn start(&self, state: Weak<State>) {
        let Some(st) = state.upgrade() else { return };
        *self.shared.state.lock().unwrap_or_else(|p| p.into_inner()) = Some(state.clone());
        {
            let mut reg = self.lock();
            reg.state = Some(state);
            reg.node = st.node;
            reg.hooks = st.opts.hooks.clone();
        }
        let weak = Arc::downgrade(&st);
        st.membership.on_change(Box::new(move |signed| {
            if let Some(st) = weak.upgrade() {
                let signed = signed.to_vec();
                // Off the caller's thread: a merge may run under a session's locks.
                let _ = std::thread::Builder::new()
                    .name("mmrc-peers-reload".into())
                    .spawn(move || {
                        // First: a machine removed hears it before its link stops.
                        st.peers.push_records(signed);
                        st.peers.follow(&st.cfg(), false);
                    });
            }
        }));
        self.reload(&st.cfg());
    }

    /// Follow the farm's members: added peers start, removed ones stop their link and lose the
    /// control sessions they opened to us, changed ones restart, and unchanged ones ask again
    /// about their toolchains. Before `start` it does nothing.
    ///
    /// Peers are stopped and started without the registry lock, which every compile takes;
    /// meanwhile the registry lists only the unchanged ones. After `stop_all` it does nothing:
    /// the daemon is on its way out.
    pub fn reload(&self, cfg: &Config) {
        self.follow(cfg, true);
    }

    /// [`Peers::reload`]; unchanged peers are asked again about their toolchains only with
    /// `again`: a change of the farm changes no toolchain.
    fn follow(&self, cfg: &Config, again: bool) {
        let Some(state) = self.lock().state.as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let _one = self.reloads.lock().unwrap_or_else(|p| p.into_inner());
        if self.lock().stopped {
            return;
        }
        let wanted: Vec<PeerSpec> = state.membership.peers();
        let member = |n: &NodeId| state.membership.key_of_node(n).is_some();
        self.shared.end_served_unless(member);
        state.farm.forget_unless(member);
        let (old, kept) = {
            let mut reg = self.lock();
            let mut old = std::mem::take(&mut reg.list);
            let kept: Vec<Option<Arc<Peer>>> = wanted
                .iter()
                .map(|r| {
                    let at = old.iter().position(|p| p.spec == *r);
                    at.map(|i| old.remove(i))
                })
                .collect();
            reg.list = kept.iter().flatten().cloned().collect();
            (old, kept)
        };
        for p in kept.iter().flatten().filter(|_| again) {
            p.forget_toolchains();
        }
        for p in old {
            tracing::info!("peer {}: stopped (the farm changed)", p.host());
            p.stop();
        }
        let list = wanted
            .into_iter()
            .zip(kept)
            .map(|(r, kept)| kept.unwrap_or_else(|| Peer::start(r, &state, self.shared.clone())))
            .collect();
        self.lock().list = list;
        // Announced only while this machine serves peers.
        if let Some(a) = self.announcer().as_ref() {
            a.announce(cfg.serve_peers());
        }
    }

    /// Replace the syncer (default `remote::install::request`).
    #[cfg(feature = "test-hooks")]
    pub fn set_syncer(&self, f: Syncer) {
        *self.shared.syncer.lock().unwrap_or_else(|p| p.into_inner()) = f;
    }

    /// Replace the target syncer (default `remote::install::request_target`).
    #[cfg(feature = "test-hooks")]
    pub fn set_target_syncer(&self, f: TargetSyncer) {
        *self
            .shared
            .target_syncer
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = f;
    }

    /// Send `records` (and the farm's tag secret) on every control session up now.
    pub fn push_records(&self, records: Vec<crate::farm::members::Record>) {
        if records.is_empty() {
            return;
        }
        let st = self.shared.state();
        for h in self.sessions() {
            let secret = st
                .as_ref()
                .and_then(|st| st.membership.secret_for(&h.welcome.node));
            let msg = PeerMsg::Share {
                records: records.clone(),
                want: Vec::new(),
                secret,
            };
            if let Some(st) = &st {
                h.peer.count_records(st, &msg);
            }
            let _ = h.send(msg);
        }
    }

    /// The peers whose control session is up and that take work: not a manage-only peer
    /// (`send = false`).
    pub fn connected(&self) -> Vec<PeerHandle> {
        let list = self.lock().list.clone();
        list.iter()
            .filter(|p| p.spec.send && !p.lock().pin_needed())
            .filter_map(Peer::handle)
            .collect()
    }

    /// Every peer whose control session is up, manage-only ones included (the farm monitor).
    pub fn sessions(&self) -> Vec<PeerHandle> {
        let list = self.lock().list.clone();
        list.iter().filter_map(Peer::handle).collect()
    }

    /// The peers without a control session whose platform is known.
    pub fn away(&self) -> Vec<crate::platforms::Machine> {
        let list = self.lock().list.clone();
        list.iter().filter_map(|p| p.away()).collect()
    }

    /// A build asked for a unit: as builds start, tell the peers, whose `Load`s then come often
    /// again; and then too, and twice per [`AHEAD_FOR`] while they go on, open job sessions to
    /// them ahead of their jobs. On a thread of its own.
    pub fn building(&self) {
        let starts = !lately(&self.shared.asked);
        *(self.shared.asked.lock()).unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        let open = {
            let mut b = self.shared.build();
            let open = b.is_none_or(|at| at.elapsed() >= AHEAD_FOR / 2);
            if open {
                *b = Some(Instant::now());
            }
            open
        };
        if !starts && !open {
            return;
        }
        let list = self.lock().list.clone();
        if list.is_empty() {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("mmrc-ahead".into())
            .spawn(move || {
                if starts {
                    list.iter().for_each(|p| p.say_building());
                }
                if open {
                    list.iter().for_each(|p| p.open_ahead());
                }
            });
        if let Err(e) = spawned {
            tracing::debug!("job sessions ahead: starting their thread: {e}");
        }
    }

    /// A client said that it builds.
    pub fn client_builds(&self) {
        let mut at = (self.shared.client_built.lock()).unwrap_or_else(|p| p.into_inner());
        *at = Some(Instant::now());
    }

    /// Whether this machine or a client of it builds, or did a moment ago: `Load`s are
    /// frequent on some session.
    pub fn anyone_builds(&self) -> bool {
        lately(&self.shared.client_built) || self.shared.building_here()
    }

    /// Whether this machine sends its work to peers now (the farm's send switch).
    pub fn sending(&self) -> bool {
        let state = self.lock().state.as_ref().and_then(Weak::upgrade);
        state.is_none_or(|st| st.farm.switches.on(crate::farm::switches::Which::Send))
    }

    /// The best peer for a unit with toolchain `tc` (and, for a linking unit, link identity
    /// `link`) predicted to need `predicted` bytes, reserving one of its serve slots: connected,
    /// with a `Load` younger than [`PLACE_LOADS`] periods (and `peer_stale`), `tc` `Ready`
    /// there, linking the same, and the
    /// highest [`score`] above 0.
    pub fn pick(
        &self,
        tc: &Toolchain,
        link: Option<&LinkIdentity>,
        predicted: u64,
    ) -> Option<(PeerHandle, Reservation)> {
        self.pick_if(tc, link, predicted, &|_| true)
    }

    /// [`Peers::pick`], if `accept` (the planner: worth sending there, or its probe turn) takes
    /// the best peer; asked before anything is reserved, so a peer the unit won't go to never
    /// looks full meanwhile. `accept` runs under no peer lock.
    pub fn pick_if(
        &self,
        tc: &Toolchain,
        link: Option<&LinkIdentity>,
        predicted: u64,
        accept: &dyn Fn(&PeerHandle) -> bool,
    ) -> Option<(PeerHandle, Reservation)> {
        let wants = Wants {
            links: link.is_some(),
            ..Wants::native(Arc::new(tc.clone()))
        };
        self.pick_among(&wants, link, predicted, &|_| true, &|_| None, accept)
            .map(|(h, r, _)| (h, r))
    }

    /// [`Peers::pick_if`] for a unit that needs `wants` (each peer what [`Wants::for_peer`]
    /// names, `Ready` there), among the peers `allow` takes (placement's `send_to`) only; with
    /// what the peer picked must have. With room in several, the one where the unit is
    /// expected to finish first (`finish`; a peer not measured yet counts as at once, so it
    /// gets measured), then the highest [`score`]; but of machines that finish it at about the
    /// same time a small one, if the unit is small enough for it ([`keep_big_free`]). One that
    /// `accept` refuses (its link is busy, say) is passed over for the next best.
    pub fn pick_among(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
        allow: &dyn Fn(&PeerHandle) -> bool,
        finish: &dyn Fn(&PeerHandle) -> Option<Duration>,
        accept: &dyn Fn(&PeerHandle) -> bool,
    ) -> Option<(PeerHandle, Reservation, Want)> {
        let mut passed: Vec<PeerHandle> = Vec::new();
        loop {
            let left = |h: &PeerHandle| {
                allow(h) && !(passed.iter()).any(|p| Arc::ptr_eq(&p.peer, &h.peer))
            };
            let (h, want) = self.best_among(wants, link, predicted, &left, finish)?;
            if accept(&h) {
                let r = Reservation::new(h.peer.clone(), predicted);
                return Some((h, r, want));
            }
            passed.push(h);
        }
    }

    /// The peer [`Peers::pick_among`] would pick now, with what it must have there, nothing
    /// reserved.
    pub fn best_among(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
        allow: &dyn Fn(&PeerHandle) -> bool,
        finish: &dyn Fn(&PeerHandle) -> Option<Duration>,
    ) -> Option<(PeerHandle, Want)> {
        if !self.sending() {
            return None;
        }
        let mut able: Vec<(Duration, u32, PeerHandle, Want)> = (self.connected().into_iter())
            .filter(|h| allow(h))
            .filter_map(|h| {
                let (score, want) = h.room(wants, link, predicted).ok()?;
                Some((finish(&h).unwrap_or(Duration::ZERO), score, h, want))
            })
            .collect();
        able.sort_by_key(|(f, score, ..)| (*f, std::cmp::Reverse(*score)));
        let soon = able.first()?.0;
        let near = able.partition_point(|(f, ..)| *f <= soon + soon / SAME_TIME);
        let sizes: Vec<Size> = able[..near].iter().map(|(_, _, h, _)| h.size()).collect();
        let (_, _, h, want) = able.swap_remove(keep_big_free(&sizes, predicted));
        Some((h, want))
    }

    /// The peer `allow` takes that has all its slots in use and where the unit would be done
    /// first, its wait for one there included ([`slot_wait`], behind the units that already
    /// wait for that peer): with when that is, and that wait. `finish` is when it would be done
    /// with a slot free there; a peer not measured yet is left out, and so is one where more
    /// than a compile a slot goes first: a queue that long is work of its own that goes on, and
    /// no guess of when it ends holds. `typical` is what a compile takes here.
    #[allow(clippy::too_many_arguments)]
    pub fn best_full(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
        allow: &dyn Fn(&PeerHandle) -> bool,
        finish: &dyn Fn(&PeerHandle) -> Option<Duration>,
        typical: Duration,
        holding: &Holding,
    ) -> Option<(PeerHandle, Duration, Duration)> {
        if !self.sending() {
            return None;
        }
        (self.connected().into_iter())
            .filter(|h| allow(h))
            .filter_map(|h| {
                let (slots, before) = h.full(wants, link, predicted)?;
                let before = before + holding.before(&h);
                if before > slots {
                    return None;
                }
                let wait = slot_wait(
                    slots,
                    before,
                    typical.mul_f64(h.costs().speed(Instant::now())),
                );
                Some((finish(&h)? + wait, h, wait))
            })
            .min_by_key(|(done, ..)| *done)
            .map(|(done, h, wait)| (h, done, wait))
    }

    /// Why each peer `allow` takes has no room now for a unit [`Peers::best_among`] found none
    /// for, by host.
    pub fn no_room(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        predicted: u64,
        allow: &dyn Fn(&PeerHandle) -> bool,
    ) -> Vec<(String, NoRoom)> {
        (self.connected().iter())
            .filter(|h| allow(h))
            .filter_map(|h| Some((h.host().to_string(), h.room(wants, link, predicted).err()?)))
            .collect()
    }

    /// Whether some connected peer could ever take a unit that needs `wants` (and, linking,
    /// link identity `link`), whatever its load: there is something it must have
    /// ([`Wants::for_peer`]), it links alike, its answer about that is not `Unavailable` (not
    /// asked yet, checking or syncing may still end ready), and `ok` holds for it (the
    /// planner's judgement).
    pub fn could_take(
        &self,
        wants: &Wants,
        link: Option<&LinkIdentity>,
        ok: &dyn Fn(&PeerHandle, &Want) -> bool,
    ) -> bool {
        if !self.sending() {
            return false;
        }
        self.connected().iter().any(|h| {
            let Some(want) = h.want(wants) else {
                return false;
            };
            let unavailable = matches!(
                h.peer.lock().toolchains.get(&want.key()),
                Some(ToolchainState::Unavailable(_))
            );
            !unavailable
                && link.is_none_or(|l| h.link_compatible(l).is_ok())
                && (!wants.links || h.links_alike(&want))
                && ok(h, &want)
        })
    }

    /// Wake `w` once, with the next `Load` from any peer that could take a job, or the next
    /// toolchain answer from any peer. Wakers whose ticket no longer waits are dropped here
    /// (each time the list doubles: [`Wakers`]), so the list stays under twice the queue while
    /// no peer has room.
    pub fn on_capacity(&self, w: Waker) {
        self.shared
            .wakers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(w);
    }

    /// How often a peer connected so far ([`Peers::connected`]): where a unit may go is worked
    /// out again once this moved.
    pub fn came_up(&self) -> u64 {
        self.shared.came_up.load(Ordering::SeqCst)
    }

    /// Wake `w` once, when the next peer connects, or now if one did since [`Peers::came_up`]
    /// gave `seen`.
    pub fn on_connect(&self, w: Waker, seen: u64) {
        (self.shared.comers.lock())
            .unwrap_or_else(|p| p.into_inner())
            .push(w.clone());
        if self.came_up() != seen {
            w.wake();
        }
    }

    /// Wake every compile waiting for peer capacity to look again (the send switch moved, or
    /// the periodic re-check).
    pub fn wake_waiting(&self) {
        self.shared.wake_all();
    }

    /// Every configured peer as `status` shows it.
    pub fn status(&self) -> Vec<PeerStatus> {
        let list = self.lock().list.clone();
        let local = std::sync::OnceLock::new();
        let local_link = || {
            local
                .get_or_init(|| crate::remote::platform::current().link_identity(&[]))
                .clone()
        };
        list.iter().map(|p| p.status(&local_link)).collect()
    }

    /// Who owns `prekey`: [`rendezvous`] over the members, this node and every peer whose
    /// control session is up or went down less than `member_grace` ago (a peer that drops for
    /// a moment doesn't move its keys). Owned by a member that is down: [`Owner::Down`].
    /// Needs no messages. A test's override (`Hooks::owner`) picks instead.
    pub fn owner(&self, prekey: &Digest) -> Owner {
        use crate::daemon::hooks::OwnerPick;
        let (me, hooks, list) = {
            let reg = self.lock();
            (reg.node, reg.hooks.clone(), reg.list.clone())
        };
        let members: Vec<(&Arc<Peer>, NodeId, bool)> = list
            .iter()
            .filter_map(|p| p.membership().map(|(n, up)| (p, n, up)))
            .collect();
        let o = match hooks.owner(prekey) {
            Some(OwnerPick::Me) => me,
            Some(OwnerPick::Node(n)) => n,
            // The one configured peer, member or not (known by its last `Welcome`).
            Some(OwnerPick::Peer) => match list.first().and_then(|p| p.lock().welcome.clone()) {
                Some(w) => w.node,
                None => me,
            },
            None => {
                let mut nodes = vec![me];
                nodes.extend(members.iter().map(|(_, n, _)| *n));
                rendezvous(prekey, &nodes)
            }
        };
        if o == me {
            return Owner::Me;
        }
        let Some(p) = list
            .iter()
            .find(|p| p.lock().welcome.as_ref().is_some_and(|w| w.node == o))
        else {
            return Owner::Me;
        };
        match p.handle() {
            Some(h) => Owner::Peer(h),
            None => Owner::Down(p.host().to_string()),
        }
    }

    /// The host of the configured peer whose node is `node`, if one is known.
    pub fn host_of(&self, node: &NodeId) -> Option<String> {
        let list = self.lock().list.clone();
        list.iter()
            .find(|p| p.lock().welcome.as_ref().is_some_and(|w| w.node == *node))
            .map(|p| p.host().to_string())
    }

    /// Register a session peer `node` opened to us, by its `stream`: it is ended when that peer
    /// is removed from the farm, and a `control` one when our own control session to it is
    /// lost. Until the guard drops.
    pub fn serving(
        &self,
        node: NodeId,
        stream: crate::sys::net::UnixStream,
        control: bool,
    ) -> ServedGuard {
        let mut g = self.shared.served.lock().unwrap_or_else(|p| p.into_inner());
        g.next += 1;
        let id = g.next;
        g.by_node.entry(node).or_default().push(ServedSession {
            id,
            control,
            stream,
        });
        ServedGuard {
            shared: self.shared.clone(),
            node,
            id,
        }
    }

    /// The machine woke or its network changed: every link retries from its first backoff
    /// (`peer_backoff`), now, and so does every control session's reconnect; the job sessions
    /// opened ahead go ([`Link::network_changed`]).
    pub fn nudge(&self) {
        let list = self.lock().list.clone();
        for p in list {
            if let Some(l) = p.link() {
                l.network_changed();
            }
        }
    }

    /// The peers refused at the hello for another mmrc, and how theirs compares.
    pub fn refused(&self) -> Vec<(String, Age)> {
        let list = self.lock().list.clone();
        list.iter()
            .filter_map(|p| p.lock().refused.map(|a| (p.host().to_string(), a)))
            .collect()
    }

    /// Member `key` was found again on the network (its daemon may have restarted, as after an
    /// upgrade): a link to it without a session retries now.
    pub fn refound(&self, key: &crate::net::identity::PublicKey) {
        let list = self.lock().list.clone();
        for p in list.iter().filter(|p| p.spec.key == *key) {
            if !p.lock().up
                && let Some(l) = p.link()
            {
                l.nudge();
            }
        }
    }

    /// Member `key` just reached this machine: a link to it that is down retries now.
    pub fn heard_from(&self, key: &crate::net::identity::PublicKey) {
        let list = self.lock().list.clone();
        for p in list.iter().filter(|p| p.spec.key == *key) {
            if let Some(l) = p.link()
                && matches!(l.state(), LinkState::Down { .. })
            {
                l.nudge();
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Records that differ are compared once per pair of digests, not for a single `Load` that
    /// crossed a push, and all sent only when comparing did not end it.
    #[test]
    fn differing_records_are_compared_then_sent_whole() {
        let (a, b, c) = ([1; 32], [2; 32], [3; 32]);
        let mut s = Apart::default();
        assert_eq!(s.step(a, b), Step::Compare, "a new session's first");
        assert_eq!(s.step(a, a), Step::Wait);
        assert_eq!(s.step(c, a), Step::Wait, "may have crossed a push");
        assert_eq!(
            s.step(c, b),
            Step::Compare,
            "still apart, though both moved"
        );
        let rest: Vec<Step> = (0..20).map(|_| s.step(c, b)).collect();
        assert_eq!(rest.iter().filter(|x| **x == Step::All).count(), 1);
        assert!(!rest.contains(&Step::Compare));
    }

    /// An overhead never stays inflated for good: without samples
    /// its distance to the prior halves every half-life, from above and from below.
    #[test]
    fn overhead_decays_toward_the_prior() {
        let s = Duration::from_secs;
        let close = |a: Duration, b: Duration| a.abs_diff(b) < Duration::from_millis(5);
        assert_eq!(decayed(s(60), Duration::ZERO), s(60));
        let half = OVERHEAD_PRIOR + (s(60) - OVERHEAD_PRIOR) / 2;
        assert!(close(decayed(s(60), OVERHEAD_HALF_LIFE), half));
        assert!(close(
            decayed(s(60), OVERHEAD_HALF_LIFE * 20),
            OVERHEAD_PRIOR
        ));
        assert!(close(
            decayed(Duration::ZERO, OVERHEAD_HALF_LIFE),
            OVERHEAD_PRIOR / 2
        ));
    }
    use crate::toolchain::{ToolchainId, ToolchainOrigin};

    const ME: NodeId = [9; 16];

    fn timeouts() -> Timeouts {
        Timeouts {
            connect: Duration::from_secs(20),
            stale: Duration::from_secs(3),
            stale_max: Duration::from_secs(30),
            load_every: Duration::from_millis(500),
            probe_every: Duration::from_secs(30),
            member_grace: Duration::from_secs(30),
            silence: Duration::from_secs(30),
            backoff: Duration::from_secs(1),
            backoff_max: Duration::from_secs(300),
            upgrade_every: Duration::from_secs(3600),
            refused_retry: REFUSED_RETRY,
        }
    }

    fn load(total: u32, in_use: u32) -> Load {
        Load {
            slots_total: total,
            slots_in_use: in_use,
            queued: 0,
            served_jobs_running: 0,
            free: total - in_use,
            mem_headroom_mb: 1 << 20,
            ..Load::default()
        }
    }

    fn link(cc: &str) -> LinkIdentity {
        LinkIdentity {
            cc: cc.into(),
            ld: "ld-1".into(),
            sdk_version: "26.0".into(),
            os_build: "25A1".into(),
        }
    }

    fn toolchain(fp: u8) -> Toolchain {
        Toolchain {
            fingerprint: [fp; 32],
            cross_base: [fp; 32],
            link_tools: [0; 32],
            host: "aarch64-apple-darwin".into(),
            release: "1.100.1".into(),
            commit: "c".repeat(40),
            sysroot: "/sysroot".into(),
        }
    }

    fn no_sync(_: &Link, _: NodeId, _: &Toolchain) -> Result<(), SyncFail> {
        Ok(())
    }

    fn no_target_sync(_: &Link, _: NodeId, _: &Toolchain, _: &str) -> Result<(), SyncFail> {
        Ok(())
    }

    /// Where members may be reached: nowhere.
    struct Nowhere;

    impl transport::Directory for Nowhere {
        fn addresses(&self, _: &crate::net::identity::PublicKey) -> Vec<std::net::SocketAddr> {
            Vec::new()
        }
        fn reached(&self, _: &crate::net::identity::PublicKey, _: std::net::SocketAddr) {}
    }

    /// A member called `host` (a key of its own).
    fn spec(host: &str) -> PeerSpec {
        PeerSpec {
            host: host.into(),
            key: crate::net::identity::Identity::generate().public(),
            send: true,
        }
    }

    /// A link to `spec`'s member that reaches nothing.
    fn link_to(spec: &PeerSpec) -> Arc<Link> {
        Link::start(
            LinkTarget {
                key: spec.key,
                name: spec.host.clone(),
            },
            crate::net::identity::Identity::generate(),
            Arc::new(Nowhere),
            LinkOpts {
                metered: Default::default(),
                hooks: Default::default(),
                vpn: Default::default(),
                direct: Default::default(),
                ready: Duration::from_millis(100),
                backoff: Duration::from_secs(60),
                backoff_max: Duration::from_secs(60),
                port: Arc::default(),
            },
        )
    }

    fn shared() -> Arc<Shared> {
        shared_with(no_upgrade)
    }

    fn shared_with(upgrader: Upgrader) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(None),
            wakers: Mutex::new(Wakers::new()),
            came_up: AtomicU64::new(0),
            comers: Mutex::new(Wakers::new()),
            syncer: Mutex::new(no_sync),
            target_syncer: Mutex::new(no_target_sync),
            upgrader: Mutex::new(upgrader),
            upgrades: Mutex::new(HashMap::new()),
            served: Mutex::new(Served::default()),
            build: Mutex::default(),
            asked: Mutex::default(),
            client_built: Mutex::default(),
            uplinks: Default::default(),
            ready: Mutex::default(),
            hosts: Mutex::default(),
        })
    }

    fn no_upgrade(_: &Link, _: u32) -> Result<(), String> {
        panic!("no upgrade expected")
    }

    /// Upgrades the fake upgrader was asked for: (host, peer protocol).
    static UPGRADES: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

    fn fake_upgrade(l: &Link, peer: u32) -> Result<(), String> {
        let host = l.target().name.clone();
        UPGRADES.lock().unwrap().push((host.clone(), peer));
        if host.ends_with("-fails") {
            return Err("cannot copy".into());
        }
        Ok(())
    }

    fn upgrades_of(host: &str) -> usize {
        UPGRADES
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| h == host)
            .count()
    }

    /// A member (no session), sharing `shared`.
    fn upgradable(host: &str, t: Timeouts, shared: &Arc<Shared>) -> Peer {
        let s = spec(host);
        let l = link_to(&s);
        Peer::new(s, Some(l), ME, t, shared.clone())
    }

    fn state_of(p: &Peer) -> String {
        p.state_text()
    }

    /// A machine is taken to come back while it is upgraded and just after, or when its session
    /// was just lost; not when the upgrade failed, or it is only off.
    #[test]
    fn a_machine_being_upgraded_is_coming_back() {
        static GO: Mutex<()> = Mutex::new(());
        fn slow(l: &Link, _: u32) -> Result<(), String> {
            drop(GO.lock());
            match l.target().name.ends_with("-fails") {
                true => Err("cannot copy".into()),
                false => Ok(()),
            }
        }
        let older = crate::remote::proto::PEER_PROTOCOL - 1;
        let sh = shared_with(slow);
        for (name, after) in [("co-a", Some("was just upgraded")), ("co-b-fails", None)] {
            let p = upgradable(name, timeouts(), &sh);
            assert_eq!(p.coming(), Some("is connecting"), "its first connect");
            assert_eq!(p.away(), None, "it never said what it is");
            sh.note_host(&Welcome {
                node: crate::net::identity::node_of(&p.spec.key),
                host_triple: "x86_64-unknown-linux-gnu".into(),
                takes_commands: true,
                ..welcome(1)
            });
            let held = GO.lock().unwrap();
            let done = p.on_protocol_refusal(older, "b", 0).expect("an upgrade");
            let m = p.away().unwrap();
            assert_eq!(m.coming.as_deref(), Some("is being upgraded"));
            assert_eq!(
                (m.host.as_str(), m.takes),
                ("x86_64-unknown-linux-gnu", false)
            );
            drop(held);
            let _ = done.recv().unwrap();
            assert_eq!(p.coming(), after);
        }
        let mut p = upgradable("co-c", timeouts(), &sh);
        p.failed(Failure::Other("no answer".into()));
        assert_eq!(p.coming(), Some("is connecting"), "just started");
        p.since = Instant::now().checked_sub(FIRST_WITHIN).unwrap();
        assert_eq!(p.coming(), None);
        p.lock().down_at = Some(Instant::now());
        assert_eq!(p.coming(), Some("is connecting"));
        p.lock().down_at = Instant::now().checked_sub(BACK_WITHIN);
        assert_eq!(p.coming(), None);
    }

    /// A refusal for an older peer protocol upgrades the peer: once per `upgrade_every` (per
    /// host, across restarts of the peer), never a newer peer.
    #[test]
    fn protocol_refusal_upgrades_older_peers_only() {
        use crate::remote::proto::PEER_PROTOCOL;
        let older = PEER_PROTOCOL - 1;
        let sh = shared_with(fake_upgrade);
        let p = upgradable("up-a", timeouts(), &sh);
        let done = p.on_protocol_refusal(older, "b", 0).expect("an upgrade");
        assert_eq!(done.recv().unwrap(), Ok(()));
        assert_eq!(upgrades_of("up-a"), 1);
        assert_eq!(
            UPGRADES
                .lock()
                .unwrap()
                .iter()
                .find(|(h, _)| h == "up-a")
                .unwrap()
                .1,
            older
        );
        // Within the hour: not again, even from a restarted peer (a reload).
        assert!(p.on_protocol_refusal(older, "b", 0).is_none());
        let again = upgradable("up-a", timeouts(), &sh);
        assert!(again.on_protocol_refusal(older, "b", 0).is_none());
        assert_eq!(upgrades_of("up-a"), 1);
        let st = state_of(&again);
        assert!(
            st.starts_with(&format!(
                "incompatible: protocol {older} vs {PEER_PROTOCOL}: "
            )),
            "{st}"
        );
        assert!(st.contains("upgraded mmrc on up-a"), "{st}");

        // Once the window is over, again.
        let t = Timeouts {
            upgrade_every: Duration::ZERO,
            ..timeouts()
        };
        let p = upgradable("up-b", t, &sh);
        p.on_protocol_refusal(older, "b", 0)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        p.on_protocol_refusal(older, "b", 0)
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(upgrades_of("up-b"), 2);

        // A failed upgrade says why, and the fix.
        let p = upgradable("up-c-fails", timeouts(), &sh);
        assert!(
            p.on_protocol_refusal(older, "b", 0)
                .unwrap()
                .recv()
                .unwrap()
                .is_err()
        );
        assert!(p.on_protocol_refusal(older, "b", 0).is_none());
        let st = state_of(&p);
        assert!(st.contains("upgrade failed: cannot copy"), "{st}");

        // A newer peer: never touched (no downgrade).
        let p = upgradable("up-e", timeouts(), &sh);
        assert!(p.on_protocol_refusal(PEER_PROTOCOL + 1, "b", 0).is_none());
        let st = state_of(&p);
        assert!(st.contains("upgrade mmrc on this machine"), "{st}");
        assert_eq!(upgrades_of("up-d") + upgrades_of("up-e"), 0);

        // The same protocol, another wire: the earlier build is upgraded, a later one never,
        // and one of the same age neither.
        crate::set_build(crate::build_info!());
        let now = crate::build_time();
        let p = upgradable("up-f", timeouts(), &sh);
        p.on_protocol_refusal(PEER_PROTOCOL, "earlier", now - 1)
            .expect("an upgrade")
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(upgrades_of("up-f"), 1);
        let st = state_of(&p);
        assert!(st.contains("mmrc earlier vs "), "{st}");
        assert_eq!(p.lock().refused, Some(Age::Older));
        assert!(!p.opens_ahead(), "it would refuse a job session too");
        let p = upgradable("up-g", timeouts(), &sh);
        assert!(
            p.on_protocol_refusal(PEER_PROTOCOL, "later", now + 1)
                .is_none()
        );
        assert!(state_of(&p).contains("upgrade mmrc on this machine"));
        assert_eq!(p.lock().refused, Some(Age::Newer));
        let p = upgradable("up-h", timeouts(), &sh);
        assert!(p.on_protocol_refusal(PEER_PROTOCOL, "twin", now).is_none());
        assert!(state_of(&p).contains("neither is newer"));
        assert_eq!(p.lock().refused, Some(Age::Same));
        assert_eq!(upgrades_of("up-g") + upgrades_of("up-h"), 0);
    }

    /// A peer that accepted this machine with an older build of the same protocol is
    /// upgraded as a refused one: once per `upgrade_every`, never a later build or one of the
    /// same age, and its session stays healthy.
    #[test]
    fn an_accepted_older_build_is_upgraded() {
        use crate::remote::proto::PEER_PROTOCOL;
        let sh = shared_with(fake_upgrade);
        crate::set_build(crate::build_info!());
        let now = crate::build_time();
        let p = upgradable("acc-a", timeouts(), &sh);
        p.on_accepted(PEER_PROTOCOL, "earlier", now - 1)
            .expect("an upgrade")
            .recv()
            .unwrap()
            .unwrap();
        assert_eq!(upgrades_of("acc-a"), 1);
        assert!(p.on_accepted(PEER_PROTOCOL, "earlier", now - 1).is_none());
        assert_eq!(upgrades_of("acc-a"), 1);
        assert_eq!(p.lock().refused, None);
        assert!(p.lock().error.is_none());
        let p = upgradable("acc-b", timeouts(), &sh);
        assert!(p.on_accepted(PEER_PROTOCOL, "later", now + 1).is_none());
        assert!(p.on_accepted(PEER_PROTOCOL, "twin", now).is_none());
        // This very build, compiled there earlier.
        let same = crate::build().trim_end_matches("-dirty");
        if same == crate::build() {
            assert!(p.on_accepted(PEER_PROTOCOL, same, now - 1).is_none());
        }
        assert_eq!(upgrades_of("acc-b"), 0);
    }

    /// Where members may be reached: at one address.
    struct At(std::net::SocketAddr);

    impl transport::Directory for At {
        fn addresses(&self, _: &crate::net::identity::PublicKey) -> Vec<std::net::SocketAddr> {
            vec![self.0]
        }
        fn reached(&self, _: &crate::net::identity::PublicKey, _: std::net::SocketAddr) {}
    }

    /// A peer that refuses this mmrc at the hello is retried within `refused_retry` of the
    /// refusal, whatever backoff the control loop had built up.
    #[test]
    fn a_refused_peer_is_retried_within_the_refused_wait() {
        use crate::net::tls;
        use crate::protocol::{Channel, Hello, read_hello, write_hello_reply};
        let member = crate::net::identity::Identity::generate();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let hellos = Arc::new(AtomicU64::new(0));
        let run = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let (member, hellos, run) = (member.clone(), hellos.clone(), run.clone());
            l.set_nonblocking(true).unwrap();
            std::thread::spawn(move || {
                while run.load(Ordering::Relaxed) {
                    let Ok((tcp, _)) = l.accept() else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let (member, hellos) = (member.clone(), hellos.clone());
                    std::thread::spawn(move || {
                        let _ = tcp.set_nonblocking(false);
                        let admit = |_: &_, _| tls::Admit::Yes;
                        let Ok((mut s, _, _)) =
                            tls::accept(tcp, &member, Duration::from_secs(5), &admit)
                        else {
                            return;
                        };
                        if read_hello(&mut s).is_err() {
                            return;
                        }
                        hellos.fetch_add(1, Ordering::Relaxed);
                        let ours = Hello::ours(Channel::Peer);
                        let later = Hello {
                            wire: ours.wire ^ 1,
                            time: u64::MAX,
                            build: "later".into(),
                            ..ours
                        };
                        let _ = write_hello_reply(&mut s, false, &later);
                        s.conn.send_close_notify();
                        let _ = s.conn.complete_io(&mut s.sock);
                    });
                }
            });
        }
        let s = PeerSpec {
            host: "refuses".into(),
            key: member.public(),
            send: true,
        };
        let link = Link::start(
            LinkTarget {
                key: s.key,
                name: s.host.clone(),
            },
            crate::net::identity::Identity::generate(),
            Arc::new(At(at)),
            LinkOpts {
                metered: Default::default(),
                hooks: Default::default(),
                vpn: Default::default(),
                direct: Default::default(),
                ready: Duration::from_secs(5),
                backoff: Duration::from_millis(50),
                backoff_max: Duration::from_secs(1),
                port: Arc::default(),
            },
        );
        let t = Timeouts {
            connect: Duration::from_secs(5),
            backoff: Duration::from_secs(60),
            backoff_max: Duration::from_secs(60),
            refused_retry: Duration::from_millis(100),
            ..timeouts()
        };
        let p = Arc::new(Peer::new(s, Some(link.clone()), ME, t, shared()));
        let ctl = {
            let p = p.clone();
            std::thread::spawn(move || p.control_loop())
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        // Looked at while the link is up: an attempt it is stopped in fails another way.
        let mut refused = None;
        while (hellos.load(Ordering::Relaxed) < 3 || refused.is_none()) && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
            refused = p.lock().refused;
        }
        let n = hellos.load(Ordering::Relaxed);
        link.stop();
        run.store(false, Ordering::Relaxed);
        ctl.join().unwrap();
        assert!(n >= 3, "{n} hellos within 10 s");
        assert_eq!(refused, Some(Age::Newer));
    }

    /// A member found again on the network wakes its link while it has no session, never
    /// while one is up, and never another member's.
    #[test]
    fn a_refound_member_without_a_session_retries_now() {
        let sh = shared_with(fake_upgrade);
        let down = Arc::new(upgradable("refound-a", timeouts(), &sh));
        let other = Arc::new(upgradable("refound-b", timeouts(), &sh));
        let ps = peers(vec![down.clone(), other.clone()]);
        let (a, b) = (down.link().unwrap(), other.link().unwrap());
        let (na, nb) = (a.nudges(), b.nudges());
        ps.refound(&down.spec.key);
        assert_eq!(a.nudges(), na + 1);
        assert_eq!(b.nudges(), nb);
        down.lock().up = true;
        ps.refound(&down.spec.key);
        assert_eq!(a.nudges(), na + 1, "a session is up");
        assert!(REFUSED_RETRY <= Duration::from_secs(15));
        assert!(ps.refused().is_empty());
        other.lock().refused = Some(Age::Newer);
        assert_eq!(ps.refused(), vec![("refound-b".to_string(), Age::Newer)]);
    }

    /// A peer whose control session is "up" (no real session: requests are `Lost`), with
    /// `load` received at `at`, and `ready` toolchains.
    fn fake(
        host: &str,
        node: u8,
        cores: u32,
        load: Load,
        at: Instant,
        ready: &[Digest],
    ) -> Arc<Peer> {
        let p = Peer::new(spec(host), None, ME, timeouts(), shared());
        {
            let mut st = p.lock();
            st.up = true;
            st.welcome = Some(Arc::new(Welcome {
                metered: false,
                takes_commands: true,
                vpn: Default::default(),
                direct: Default::default(),
                protocol: crate::remote::proto::PEER_PROTOCOL,
                version: "0".into(),
                node: [node; 16],
                host_triple: "aarch64-apple-darwin".into(),
                runs: Vec::new(),
                cores,
                slots: load.slots_total,
                link: Some(link("clang-1")),
                developer_dir: None,
                toolchains: vec![ToolchainInfo {
                    id: ToolchainId {
                        release: "1.100.1".into(),
                        commit: "c".repeat(40),
                        host: "aarch64-apple-darwin".into(),
                    },
                    origin: ToolchainOrigin::Other,
                }],
            }));
            st.load = Some((load, at));
            for fp in ready {
                st.toolchains.insert(*fp, ToolchainState::Ready);
            }
        }
        Arc::new(p)
    }

    /// A connected peer `host` that took `speed` times as long as this machine for a compile.
    pub(crate) fn measured(host: &str, speed: f64) -> PeerHandle {
        let p = fake(host, 1, 8, load(8, 0), Instant::now(), &[]);
        let h = peers(vec![p]).connected().remove(0);
        let here = Duration::from_secs(1);
        h.record_job(
            JobSample {
                overhead: Duration::from_millis(100),
                bytes: 10,
                compile: here.mul_f64(speed),
                here: Some(here),
                ..JobSample::default()
            },
            None,
        );
        h
    }

    fn peers(list: Vec<Arc<Peer>>) -> Peers {
        let p = Peers::default();
        {
            let mut reg = p.lock();
            reg.node = ME;
            reg.list = list;
        }
        p
    }

    /// Replace `p`'s `Welcome` with `f` of it.
    fn rewelcome(p: &Peer, f: impl FnOnce(&mut Welcome)) {
        let mut st = p.lock();
        let mut w = (**st.welcome.as_ref().unwrap()).clone();
        f(&mut w);
        st.welcome = Some(Arc::new(w));
    }

    const GIB: u64 = 1 << 30;

    /// No score for a peer with a queue of its own, no free token (its own compiles count),
    /// or less memory headroom than the unit is predicted to need.
    #[test]
    fn score_zero_when_queued_full_or_short_of_memory() {
        let l = Load {
            free: 6,
            mem_headroom_mb: 4096,
            ..load(8, 0)
        };
        assert_eq!(score(&l, 8, 0, GIB), 6, "free × cores / serve slots");
        let queued = Load {
            queued: 2,
            ..l.clone()
        };
        assert_eq!(score(&queued, 8, 0, GIB), 0, "a local queue");
        let none = Load {
            free: 0,
            ..l.clone()
        };
        assert_eq!(
            score(&none, 8, 0, GIB),
            0,
            "its own compiles hold every token"
        );
        let short = Load {
            mem_headroom_mb: 512,
            ..l.clone()
        };
        assert_eq!(score(&short, 8, 0, GIB), 0, "0.5 GiB for a 1 GiB unit");
        let enough = Load {
            mem_headroom_mb: 1024,
            ..l.clone()
        };
        assert_eq!(score(&enough, 8, 0, GIB), 6, "exactly enough");
        assert_eq!(score(&l, 8, 6, GIB), 0, "all reserved");
        // `pick` passes the unit's prediction on.
        let tc = toolchain(1);
        let p = fake("a", 1, 8, short, Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p]);
        assert!(ps.pick(&tc, None, GIB).is_none());
        assert!(ps.pick(&tc, None, GIB / 4).is_some());
    }

    /// An idle peer with less memory headroom than a unit needs is short of memory for it; a
    /// busy one, or one with the memory, isn't.
    #[test]
    fn short_of_memory_only_when_idle_without_the_memory() {
        let tc = toolchain(1);
        // Each check keeps its `Peers`: dropping them stops the peer.
        let with = |l: Load, predicted: u64| {
            let p = fake("a", 1, 8, l, Instant::now(), &[tc.fingerprint]);
            let ps = peers(vec![p]);
            ps.connected()[0].short_of_memory(predicted)
        };
        let idle = Load {
            mem_headroom_mb: 512,
            ..load(8, 0)
        };
        assert!(with(idle.clone(), GIB));
        assert!(!with(idle.clone(), GIB / 4));
        assert!(!with(
            Load {
                queued: 1,
                ..idle.clone()
            },
            GIB
        ));
        assert!(!with(Load { free: 0, ..idle }, GIB));
    }

    /// Jobs whose inputs are still being sent hold none of an idle peer's slots: a unit with
    /// nothing to send still goes. Once they are there each holds one, and the reason a unit
    /// stays names the slots.
    #[test]
    fn jobs_still_sending_dont_fill_an_idle_peer() {
        let tc = toolchain(1);
        let p = fake("a", 1, 14, load(14, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let mut jobs = Vec::new();
        for _ in 0..14 {
            let (_, r) = ps.pick(&tc, None, GIB).expect("room");
            r.sending(true);
            jobs.push(r);
        }
        let light = ps.pick(&tc, None, GIB);
        assert!(light.is_some(), "0 of its 14 slots are in use");
        drop(light);
        for r in &jobs {
            r.sending(false);
            r.admitted();
        }
        assert!(ps.pick(&tc, None, GIB).is_none());
        let wants = Wants::native(Arc::new(tc.clone()));
        let why = |predicted| {
            let mut v = ps.no_room(&wants, None, predicted, &|_| true);
            v.pop().map(|(_, w)| w)
        };
        let slots = NoRoom::Slots {
            used: 0,
            total: 14,
            coming: 14,
        };
        assert_eq!(why(GIB), Some(slots));
        drop(jobs);
        assert_eq!(why(GIB), None);
        assert!(matches!(why(u64::MAX), Some(NoRoom::Memory { .. })));
        p.on_load(Load {
            queued: 2,
            ..load(14, 0)
        });
        assert_eq!(why(GIB), Some(NoRoom::Queue(2)));
        let other = Wants::native(Arc::new(toolchain(2)));
        let v = ps.no_room(&other, None, GIB, &|_| true);
        assert!(matches!(v[0].1, NoRoom::Toolchain(_)), "{v:?}");
    }

    /// A peer that refused a job `Busy` takes no further one until its next `Load` says it has
    /// room.
    #[test]
    fn busy_refusal_holds_until_the_next_load() {
        let tc = toolchain(1);
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let h = ps.pick(&tc, None, GIB).expect("room");
        drop(h);
        ps.connected()[0].refused_busy();
        assert!(
            ps.pick(&tc, None, GIB).is_none(),
            "refused: no room until a Load"
        );
        p.on_load(load(8, 0));
        assert!(ps.pick(&tc, None, GIB).is_some(), "a new Load with room");
    }

    /// A full peer takes as many jobs more as its slots need next ([`buffer`]), others' jobs
    /// waiting there counted; a later one waits longer. None while it takes no job, has
    /// compiles of its own waiting or lacks the memory; and no speculative one.
    #[test]
    fn a_full_peer_takes_jobs_that_wait_for_its_next_slots() {
        let tc = toolchain(1);
        let secs = Duration::from_secs;
        let full = |others| Load {
            others_waiting: others,
            ..load(9, 9)
        };
        let p = fake("a", 1, 9, full(Some(0)), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let h = ps.connected().remove(0);
        assert!(!h.slot_open(), "no slot is free");
        // 9 s compiles on 9 slots: one is free about every second.
        assert_eq!(h.slot_wait(secs(9), false), secs(1));
        let mut sent = Vec::new();
        for n in 1..=3 {
            let (_, r) = ps.pick(&tc, None, GIB).expect("a third of its 9 slots");
            sent.push(r);
            assert_eq!(h.slot_wait(secs(9), false), secs(n + 1));
            assert_eq!(h.slot_wait(secs(9), true), secs(n), "its own not counted");
        }
        assert!(ps.pick(&tc, None, GIB).is_none(), "enough wait there");
        // One got its slot: it waits no more.
        sent[0].admitted();
        assert!(ps.pick(&tc, None, GIB).is_some());
        p.on_load(full(Some(1)));
        assert!(ps.pick(&tc, None, GIB).is_none(), "another machine's waits");
        drop(sent);
        assert!(ps.pick(&tc, None, GIB).is_some());
        assert!(ps.pick(&tc, None, u64::MAX).is_none(), "no memory");
        p.on_load(full(None));
        assert!(ps.pick(&tc, None, GIB).is_none(), "it takes no job");
        p.on_load(Load {
            queued: 1,
            ..full(Some(0))
        });
        assert!(ps.pick(&tc, None, GIB).is_none(), "its own compiles wait");
        // Its own compiles hold its slots, not jobs: nothing would wait for those.
        p.on_load(Load {
            free: 0,
            others_waiting: Some(0),
            ..load(9, 0)
        });
        assert!(ps.pick(&tc, None, GIB).is_none());
    }

    /// With a slot free on one peer and a place to wait on another, a unit goes where it is
    /// done first; not measured, to the free slot.
    #[test]
    fn a_free_slot_goes_before_a_place_to_wait() {
        let tc = toolchain(1);
        let now = Instant::now();
        let full = Load {
            others_waiting: Some(0),
            ..load(8, 8)
        };
        let a = fake("full", 1, 8, full, now, &[tc.fingerprint]);
        let b = fake("free", 2, 8, load(8, 7), now, &[tc.fingerprint]);
        let ps = peers(vec![a, b]);
        let wants = Wants::native(Arc::new(tc.clone()));
        let best = |finish: &dyn Fn(&PeerHandle) -> Option<Duration>| {
            let (h, _) = ps.best_among(&wants, None, GIB, &|_| true, finish).unwrap();
            h.host().to_string()
        };
        assert_eq!(best(&|_| None), "free");
        let waits = |h: &PeerHandle| {
            let compile = Duration::from_secs(if h.host() == "full" { 2 } else { 20 });
            Some(compile + h.slot_wait(Duration::from_secs(8), false))
        };
        assert_eq!(best(&waits), "full", "a second's wait on a faster one");
    }

    /// The best peer comes first (one not measured yet before all), but where it can't take the
    /// unit now, its link being busy, the next best does.
    #[test]
    fn a_busy_peer_does_not_keep_the_others_idle() {
        let tc = toolchain(1);
        let now = Instant::now();
        let a = fake("new", 1, 8, load(8, 0), now, &[tc.fingerprint]);
        let b = fake("known", 2, 8, load(8, 0), now, &[tc.fingerprint]);
        let ps = peers(vec![a, b]);
        let wants = Wants::native(Arc::new(tc.clone()));
        let pick = |new: Option<Duration>, takes: &[&str]| {
            let finish = |h: &PeerHandle| match h.host() {
                "new" => new,
                _ => Some(Duration::from_secs(5)),
            };
            let accept = |h: &PeerHandle| takes.contains(&h.host());
            (ps.pick_among(&wants, None, GIB, &|_| true, &finish, &accept))
                .map(|(h, ..)| h.host().to_string())
        };
        assert_eq!(pick(None, &["new", "known"]).as_deref(), Some("new"));
        assert_eq!(pick(None, &["known"]).as_deref(), Some("known"));
        assert_eq!(pick(None, &[]), None);
        let soon = Some(Duration::from_secs(1));
        assert_eq!(pick(soon, &["new", "known"]).as_deref(), Some("new"));
        assert_eq!(pick(soon, &["known"]).as_deref(), Some("known"));
        assert_eq!(pick(soon, &[]), None);
    }

    /// A `Load` wakes waiting compiles only when the peer could take one; a toolchain answer
    /// wakes them too (a wake re-checks the peers).
    #[test]
    fn wakes_on_capacity_and_toolchain_answers() {
        use crate::daemon::slots::{Admission, Kind};
        let adm = Admission::new(1, 0, None);
        let _busy = adm.try_acquire(Kind::Local).unwrap();
        let tc = toolchain(1);
        let p = fake("a", 1, 8, load(8, 8), Instant::now(), &[]);
        let mut ps = peers(vec![p.clone()]);
        ps.shared = p.shared.clone();
        let t = adm.ticket(Kind::Local);
        let w = t.waker();
        ps.on_capacity(w.clone());
        p.on_load(load(8, 8));
        assert_eq!(ps.shared.wakers.lock().unwrap().len(), 1, "full: not woken");
        p.on_load(Load {
            queued: 1,
            ..load(8, 0)
        });
        assert_eq!(
            ps.shared.wakers.lock().unwrap().len(),
            1,
            "queued: not woken"
        );
        p.on_load(load(8, 0));
        assert!(ps.shared.wakers.lock().unwrap().is_empty(), "room: woken");
        ps.on_capacity(w.clone());
        p.on_load(Load {
            others_waiting: Some(0),
            ..load(8, 8)
        });
        assert!(
            ps.shared.wakers.lock().unwrap().is_empty(),
            "a place to wait there: woken"
        );
        ps.on_capacity(w.clone());
        let session = p.lock().session;
        p.set_toolchain(tc.fingerprint, ToolchainState::Ready, session);
        assert!(
            ps.shared.wakers.lock().unwrap().is_empty(),
            "an answer: woken"
        );
        // A peer stopping (or losing its session) wakes them: it can't take anything now.
        ps.on_capacity(w.clone());
        p.stop();
        assert!(
            ps.shared.wakers.lock().unwrap().is_empty(),
            "stopped: woken"
        );
        // Wakers of tickets no longer waiting are dropped as others register.
        drop(t);
        for _ in 0..65 {
            ps.on_capacity(w.clone());
        }
        assert_eq!(ps.shared.wakers.lock().unwrap().len(), 1);
    }

    /// The waker list is pruned each time it doubles, not at every
    /// registration once it holds 64; no waiting compile's waker is ever dropped, the dead
    /// ones go at the next prune, and the list stays under twice the waiting plus 64.
    #[test]
    fn wakers_prune_when_doubled_and_keep_every_waiting_one() {
        use crate::daemon::slots::{Admission, Kind};
        let adm = Admission::new(1, 0, None);
        let _busy = adm.try_acquire(Kind::Local).unwrap();
        let mut tickets: Vec<_> = (0..200).map(|_| adm.ticket(Kind::Local)).collect();
        let mut w = Wakers::new();
        for t in &tickets {
            w.push(t.waker());
        }
        // Pruned at 64 (all waiting: next at 128), then at 128 (next at 256).
        assert_eq!((w.len(), w.prune_at), (200, 256));
        // 150 stop waiting: dropped at the next prune, never before.
        let live = tickets.split_off(150);
        drop(tickets);
        for t in live.iter().cycle().take(56) {
            w.push(t.waker());
        }
        assert_eq!(w.len(), 256, "not due yet");
        w.push(live[0].waker());
        assert_eq!(
            w.len(),
            50 + 56 + 1,
            "the dead went, every waiting one stayed"
        );
        assert!(w.list.iter().all(Waker::pending));
        assert_eq!(w.prune_at, 2 * 106);
        // A wake takes them all and starts over.
        assert_eq!(w.take().len(), 107);
        assert_eq!((w.len(), w.prune_at), (0, WAKERS_PRUNE_AT));
    }

    /// A bench, not a check (`--ignored --nocapture`, release): the
    /// time for N queued compiles to re-arm through `on_capacity` after a `wake_all`, the
    /// median of 5 cycles, at N = 1024 and 4096.
    #[test]
    #[ignore = "bench"]
    fn bench_rearm_after_wake_all() {
        use crate::daemon::slots::{Admission, Kind};
        for n in [1024usize, 4096] {
            let adm = Admission::new(1, 0, None);
            let _busy = adm.try_acquire(Kind::Local).unwrap();
            let tickets: Vec<_> = (0..n).map(|_| adm.ticket(Kind::Local)).collect();
            let ps = peers(Vec::new());
            for t in &tickets {
                ps.on_capacity(t.waker());
            }
            let mut times = Vec::new();
            for _ in 0..5 {
                ps.shared.wake_all();
                let at = Instant::now();
                for t in &tickets {
                    ps.on_capacity(t.waker());
                }
                times.push(at.elapsed());
            }
            times.sort();
            println!("BENCH rearm n={n} median_us={}", times[2].as_micros());
        }
    }

    #[test]
    fn score_prefers_free_cores() {
        assert_eq!(score(&load(16, 15), 16, 0, GIB), 1);
        assert_eq!(score(&load(8, 2), 8, 0, GIB), 6);
        assert_eq!(score(&load(8, 8), 8, 0, GIB), 0, "none free");
        assert_eq!(score(&load(8, 2), 8, 6, GIB), 0, "all reserved");
        let tc = toolchain(1);
        let now = Instant::now();
        let a = fake("a", 1, 16, load(16, 15), now, &[tc.fingerprint]);
        let b = fake("b", 2, 8, load(8, 2), now, &[tc.fingerprint]);
        let ps = peers(vec![a, b.clone()]);
        let (h, r) = ps.pick(&tc, None, GIB).unwrap();
        assert_eq!(h.host(), "b");
        drop(r);
        let held: Vec<_> = (0..6).map(|_| Reservation::new(b.clone(), GIB)).collect();
        assert_eq!(ps.pick(&tc, None, GIB).unwrap().0.host(), "a");
        drop(held);
        let (h, _r) = ps.pick(&tc, None, GIB).unwrap();
        assert_eq!(h.host(), "b", "released");
        assert_eq!(ps.status()[1].running, 1, "the reservation held");
    }

    /// A unit is placed by a `Load` at most `PLACE_LOADS` periods old (3 s by default),
    /// however far a jittery session's effective `peer_stale` has adapted: that
    /// one only says when the session is lost.
    #[test]
    fn placement_needs_a_recent_load() {
        let tc = toolchain(1);
        let old = Instant::now() - Duration::from_secs(4);
        let p = fake("a", 1, 8, load(8, 0), old, &[tc.fingerprint]);
        p.lock().stale = Some(Duration::from_secs(24));
        let ps = peers(vec![p.clone()]);
        assert!(
            ps.pick(&tc, None, GIB).is_none(),
            "a 4 s old Load placed a unit"
        );
        p.lock().load = Some((load(8, 0), Instant::now()));
        assert!(ps.pick(&tc, None, GIB).is_some());
    }

    /// What each peer must have goes by its host: this machine's toolchain (its fingerprint)
    /// on a peer of its host, or one listing its identity; the target's toolchain identity on
    /// the others. A unit that may cross hosts goes to a peer of another host that has that
    /// `Ready`; one that needs this machine's toolchain never does, and a unit for another
    /// target goes by the identity everywhere.
    #[test]
    fn wants_go_by_the_peer_host() {
        let tc = Arc::new(toolchain(1));
        let cross = Arc::new(Cross {
            tc: tc.clone(),
            clippy: false,
            target: "aarch64-apple-darwin".into(),
            identity: [7; 32],
            any_style: false,
            macros: false,
        });
        let same = fake("same", 1, 8, load(8, 6), Instant::now(), &[tc.fingerprint]);
        let other = fake("other", 2, 8, load(8, 0), Instant::now(), &[[7; 32]]);
        rewelcome(&other, |w| {
            w.host_triple = "x86_64-apple-darwin".into();
            w.toolchains.clear();
        });
        let ps = peers(vec![same, other.clone()]);
        let both = Wants {
            native: Some(tc.clone()),
            cross: Some(cross.clone()),
            links: false,
            bitcode: false,
        };
        let pick = |wants: &Wants| {
            ps.pick_among(wants, None, GIB, &|_| true, &|_| None, &|_| true)
                .map(|(h, _, want)| (h.host().to_string(), want))
        };
        assert_eq!(
            pick(&both),
            Some(("other".into(), Want::Target(cross.clone()))),
            "the idle one, by the target identity"
        );
        let native = Wants::native(tc.clone());
        assert_eq!(
            pick(&native),
            Some(("same".into(), Want::Toolchain(tc.clone())))
        );
        let elsewhere = Wants {
            native: None,
            cross: Some(cross.clone()),
            links: false,
            bitcode: false,
        };
        assert_eq!(
            pick(&elsewhere),
            Some(("other".into(), Want::Target(cross.clone())))
        );
        // One that loads macros, built for this host, only goes to a peer of it.
        let macros = Cross {
            tc: tc.clone(),
            clippy: false,
            target: "aarch64-apple-ios".into(),
            identity: [7; 32],
            any_style: false,
            macros: true,
        };
        let macros = Wants {
            native: None,
            cross: Some(Arc::new(macros)),
            links: false,
            bitcode: false,
        };
        for h in ps.connected() {
            let takes = h.want(&macros).is_some();
            assert_eq!(takes, h.host() == "same", "{}", h.host());
        }
        // A peer of another host that lists a toolchain of this one's identity runs it.
        rewelcome(&other, |w| {
            w.toolchains = vec![ToolchainInfo {
                id: tc.id(),
                origin: ToolchainOrigin::Other,
            }]
        });
        let h = ps
            .connected()
            .into_iter()
            .find(|h| h.host() == "other")
            .unwrap();
        assert_eq!(h.want(&both), Some(Want::Toolchain(tc.clone())));
        rewelcome(&other, |w| w.toolchains.clear());

        // Could another host take it? Not a unit that needs this machine's toolchain, and not
        // one whose target its peer can't have.
        let only_other = |h: &PeerHandle, _: &Want| h.host() == "other";
        assert!(!ps.could_take(&native, None, &only_other));
        assert!(ps.could_take(&both, None, &only_other));
        other.lock().toolchains.insert(
            [7; 32],
            ToolchainState::Unavailable("no rustup there".into()),
        );
        assert!(!ps.could_take(&both, None, &only_other));
        assert_eq!(
            pick(&both),
            Some(("same".into(), Want::Toolchain(tc.clone())))
        );
    }

    /// A Windows peer takes a unit of a Unix machine's that crosses hosts only when that unit
    /// may go to a machine that writes paths otherwise ([`Cross::any_style`]). A Windows
    /// machine's units never go to a Unix peer, and Windows machines take each other's.
    #[test]
    fn wants_follow_the_path_styles() {
        let with_host = |host: &str| {
            let mut tc = toolchain(1);
            tc.host = host.into();
            Arc::new(tc)
        };
        let cross = |tc: &Arc<Toolchain>, any_style: bool| Wants {
            native: None,
            cross: Some(Arc::new(Cross {
                tc: tc.clone(),
                clippy: false,
                target: tc.host.clone(),
                identity: [7; 32],
                any_style,
                macros: false,
            })),
            links: false,
            bitcode: false,
        };
        let peer = |host: &str| {
            let h = fake(host, 2, 8, load(8, 0), Instant::now(), &[[7; 32]]);
            rewelcome(&h, |w| {
                w.host_triple = host.into();
                w.toolchains.clear();
            });
            let welcome = h.lock().welcome.clone().unwrap();
            PeerHandle { welcome, peer: h }
        };
        let mac = with_host("aarch64-apple-darwin");
        let win = with_host("x86_64-pc-windows-msvc");
        let win_peer = peer("aarch64-pc-windows-msvc");
        let linux_peer = peer("x86_64-unknown-linux-gnu");
        assert!(win_peer.want(&cross(&mac, false)).is_none());
        assert!(matches!(
            win_peer.want(&cross(&mac, true)),
            Some(Want::Target(_))
        ));
        assert!(linux_peer.want(&cross(&mac, false)).is_some());
        assert!(linux_peer.want(&cross(&win, true)).is_none());
        assert!(win_peer.want(&cross(&win, false)).is_some());
    }

    /// A peer that runs another host's programs emulated takes that host's units with that
    /// host's toolchain; without, it takes them only as a target.
    #[test]
    fn emulating_peers_take_the_toolchain() {
        let mut tc = toolchain(1);
        tc.host = "x86_64-apple-darwin".into();
        let tc = Arc::new(tc);
        let wants = Wants {
            native: Some(tc.clone()),
            cross: Some(Arc::new(Cross {
                tc: tc.clone(),
                clippy: false,
                target: tc.host.clone(),
                identity: [7; 32],
                any_style: false,
                macros: false,
            })),
            links: false,
            bitcode: false,
        };
        let peer = |runs: &[&str]| {
            let h = fake("b", 2, 8, load(8, 0), Instant::now(), &[[7; 32]]);
            rewelcome(&h, |w| {
                w.host_triple = "aarch64-apple-darwin".into();
                w.runs = runs.iter().map(|r| r.to_string()).collect();
                w.toolchains.clear();
            });
            let welcome = h.lock().welcome.clone().unwrap();
            PeerHandle { welcome, peer: h }
        };
        assert_eq!(
            peer(&["x86_64-apple-darwin"]).want(&wants),
            Some(Want::Toolchain(tc.clone()))
        );
        assert!(matches!(peer(&[]).want(&wants), Some(Want::Target(_))));
    }

    /// Placement's `send_to`: a peer it leaves out is passed over for a less loaded one it
    /// takes, and with none taken nothing is picked.
    #[test]
    fn pick_among_only_allowed_peers() {
        let tc = toolchain(1);
        let idle = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let busy = fake("b", 2, 8, load(8, 6), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![idle, busy]);
        let (h, _r) = ps.pick(&tc, None, GIB).expect("the idle one");
        assert_eq!(h.host(), "a");
        let only_b = |h: &PeerHandle| h.host() == "b";
        let wants = Wants::native(Arc::new(tc.clone()));
        let (h, _r, want) = ps
            .pick_among(&wants, None, GIB, &only_b, &|_| None, &|_| true)
            .expect("b has room");
        assert_eq!(h.host(), "b");
        assert_eq!(want, Want::Toolchain(Arc::new(tc.clone())));
        assert!(
            ps.pick_among(&wants, None, GIB, &|_| false, &|_| None, &|_| true)
                .is_none()
        );
    }

    /// With room in both, the peer a unit is expected to finish on first wins, though the
    /// other has more free cores: a long unit goes to the faster machine, a short one to the
    /// one with the smaller overhead.
    #[test]
    fn pick_prefers_the_peer_that_finishes_first() {
        let tc = toolchain(1);
        let now = Instant::now();
        let fast = fake("fast", 1, 8, load(8, 6), now, &[tc.fingerprint]);
        let near = fake("near", 2, 16, load(16, 0), now, &[tc.fingerprint]);
        let ps = peers(vec![fast, near]);
        let ms = Duration::from_millis;
        for h in ps.connected() {
            let (overhead, compile) = if h.host() == "fast" {
                (ms(900), ms(500))
            } else {
                (ms(100), ms(1000))
            };
            h.record_job(
                JobSample {
                    overhead,
                    bytes: 10,
                    compile,
                    here: Some(ms(1000)),
                    moving: None,
                    ..JobSample::default()
                },
                None,
            );
        }
        let wants = Wants::native(Arc::new(tc.clone()));
        let pick = |here: Duration| {
            let (h, _r, _) = ps
                .pick_among(
                    &wants,
                    None,
                    GIB,
                    &|_| true,
                    &|h| h.finish(here, None),
                    &|_| true,
                )
                .unwrap();
            h.host().to_string()
        };
        // 20 s here: 0.9 + 10 s on the fast one, 0.1 + 20 s on the other.
        assert_eq!(pick(Duration::from_secs(20)), "fast");
        // 0.2 s here: 0.9 + 0.1 s against 0.1 + 0.2 s.
        assert_eq!(pick(ms(200)), "near");
        // Nothing known: the most free cores.
        let (h, _r) = ps.pick(&tc, None, GIB).unwrap();
        assert_eq!(h.host(), "near");
    }

    /// Of machines that finish a unit at about the same time, the small one takes the small
    /// units while over a quarter of its slots are free, and a big unit goes to the big one. A
    /// machine that is clearly sooner takes either.
    #[test]
    fn small_units_leave_the_big_machine_free() {
        let tc = toolchain(1);
        let now = Instant::now();
        let mini = fake("mini", 1, 12, load(12, 0), now, &[tc.fingerprint]);
        let twin = fake("twin", 2, 12, load(12, 4), now, &[tc.fingerprint]);
        let big = fake("big", 3, 32, load(32, 0), now, &[tc.fingerprint]);
        let ps = peers(vec![big.clone(), mini.clone(), twin.clone()]);
        let wants = Wants::native(Arc::new(tc.clone()));
        let pick = |needs: u64, big_ms: u64| {
            let finish = |h: &PeerHandle| {
                let ms = if h.host() == "big" { big_ms } else { 1000 };
                Some(Duration::from_millis(ms))
            };
            let (h, _) = ps.best_among(&wants, None, needs, &|_| true, &finish)?;
            Some(h.host().to_string())
        };
        assert_eq!(pick(GIB, 950).as_deref(), Some("big"), "no RAM known");
        for (p, gib) in [(&mini, 16), (&twin, 16), (&big, 64)] {
            p.lock().ram = Some(gib * GIB);
        }
        assert_eq!(
            pick(GIB, 950).as_deref(),
            Some("mini"),
            "the freer small one"
        );
        assert_eq!(pick(GIB, 500).as_deref(), Some("big"), "clearly sooner");
        assert_eq!(pick(4 * GIB, 1050).as_deref(), Some("big"), "a big unit");
        mini.on_load(load(12, 9));
        assert_eq!(pick(GIB, 950).as_deref(), Some("twin"));
        twin.on_load(load(12, 9));
        assert_eq!(pick(GIB, 950).as_deref(), Some("big"), "both nearly full");
        // Machines of one size: the first to finish it, however full.
        big.lock().ram = Some(18 * GIB);
        assert_eq!(pick(GIB, 1050).as_deref(), Some("mini"));
    }

    /// The memory of our jobs on their way counts as taken until a `Load` can show it: a burst
    /// doesn't overfill a machine with little of it.
    #[test]
    fn memory_on_its_way_is_not_free() {
        let tc = toolchain(1);
        let small = |mb| Load {
            mem_headroom_mb: mb,
            ..load(12, 0)
        };
        let p = fake(
            "a",
            1,
            12,
            small(8 << 10),
            Instant::now(),
            &[tc.fingerprint],
        );
        let ps = peers(vec![p.clone()]);
        let pick = |gib: u64| ps.pick(&tc, None, gib * GIB).map(|(_, r)| r);
        let first = pick(3).expect("8 GiB free");
        first.admitted();
        let second = pick(3).expect("5 GiB left");
        second.admitted();
        assert!(pick(3).is_none(), "2 GiB left, 10 slots free");
        let wants = Wants::native(Arc::new(tc.clone()));
        let why = ps.no_room(&wants, None, 3 * GIB, &|_| true);
        assert_eq!(
            why[0].1.to_string(),
            "needs 3072 MB of memory, 2048 MB free there"
        );
        assert!(pick(2).is_some(), "a smaller one fits");
        // Two `Load`s later the peer counts them itself.
        p.on_load(small(4 << 10));
        assert!(pick(3).is_none());
        p.on_load(small(4 << 10));
        assert!(pick(3).is_some());
        drop((first, second));
    }

    /// A full peer is weighed with the wait for one of its slots: longer for each compile and
    /// each unit here that gets one first, and not at all for a peer that has room, links
    /// otherwise, serves nothing or was not measured.
    #[test]
    fn best_full_counts_the_wait_there() {
        let tc = toolchain(1);
        let now = Instant::now();
        let secs = Duration::from_secs;
        let queue = Load {
            queued: 2,
            ..load(4, 4)
        };
        let full = fake("full", 1, 4, load(4, 4), now, &[tc.fingerprint]);
        let queued = fake("queued", 2, 4, queue, now, &[tc.fingerprint]);
        let room = fake("room", 3, 4, load(4, 1), now, &[tc.fingerprint]);
        let off = fake("off", 4, 4, load(0, 0), now, &[tc.fingerprint]);
        let long = Load {
            queued: 5,
            ..load(4, 4)
        };
        let busy = fake("busy", 6, 4, long, now, &[tc.fingerprint]);
        let ps = peers(vec![full, queued, room, off, busy]);
        let wants = Wants::native(Arc::new(tc.clone()));
        let on = |host: &'static str, link: Option<&LinkIdentity>, me: &Holding| {
            let allow = move |h: &PeerHandle| h.host() == host;
            let there = |_: &PeerHandle| Some(secs(3));
            let best = ps.best_full(&wants, link, GIB, &allow, &there, secs(8), me);
            best.map(|(h, done, wait)| {
                assert_eq!((h.host(), done), (host, secs(3) + wait));
                wait
            })
        };
        let me = Holding::default();
        // 8 s compiles on 4 slots: one is free about every 2 s.
        assert_eq!(on("full", None, &me), Some(secs(2)));
        assert_eq!(on("queued", None, &me), Some(secs(6)), "two before it");
        assert_eq!(on("room", None, &me), None);
        assert_eq!(on("off", None, &me), None);
        assert_eq!(on("busy", None, &me), None, "a queue of its own");
        assert_eq!(on("full", Some(&link("clang-2")), &me), None);
        let unmeasured = |_: &PeerHandle| None;
        let best = ps.best_full(&wants, None, GIB, &|_| true, &unmeasured, secs(8), &me);
        assert!(best.is_none());
        let there = |_: &PeerHandle| Some(secs(3));
        let best = ps.best_full(&wants, None, GIB, &|_| true, &there, secs(8), &me);
        assert_eq!(best.expect("two are full").0.host(), "full");
        // Free by its last `Load`, but as many are on their way: each takes a slot first.
        let taken = fake("taken", 5, 4, load(4, 4), now, &[tc.fingerprint]);
        let all_free = Load {
            slots_in_use: 0,
            free: 4,
            ..load(4, 4)
        };
        taken.lock().load = Some((all_free, now));
        let one = peers(vec![taken]);
        let on_way: Vec<_> = (0..4)
            .map(|_| one.pick(&tc, None, 0).expect("room").1)
            .collect();
        let got = one.best_full(&wants, None, 0, &|_| true, &there, secs(8), &me);
        assert_eq!(got.expect("full").2, secs(10), "four before it");
        drop(on_way);
        // Units that wait for it count for the later ones, until they no longer wait.
        let (h, ..) = ps
            .best_full(
                &wants,
                None,
                GIB,
                &|h| h.host() == "full",
                &there,
                secs(8),
                &me,
            )
            .unwrap();
        let (second, third) = (Holding::default(), Holding::default());
        assert!(me.wait_for(&h, secs(2)) && second.wait_for(&h, secs(4)));
        assert_eq!(me.host().as_deref(), Some("full"));
        assert_eq!(
            on("full", None, &me),
            Some(secs(2)),
            "none before the first"
        );
        assert_eq!(on("full", None, &third), Some(secs(6)));
        me.release();
        assert_eq!(on("full", None, &third), Some(secs(4)));
        drop(second);
        assert_eq!(on("full", None, &third), Some(secs(2)));
    }

    /// A unit waits for full peers twice as long as was expected at first, then no more: a
    /// peer that never has a slot free keeps nothing from the others.
    #[test]
    fn holding_for_a_full_peer_ends() {
        let tc = toolchain(1);
        let p = fake("a", 1, 4, load(4, 4), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let h = &ps.connected()[0];
        let me = Holding::default();
        assert!(me.wait_for(h, Duration::from_secs(5)));
        let long_ago = Instant::now().checked_sub(Duration::from_millis(1));
        *me.until.lock().unwrap() = long_ago;
        assert!(!me.wait_for(h, Duration::from_secs(5)));
        assert_eq!(me.host(), None);
        assert!(p.held_for.lock().unwrap().is_empty());
    }

    /// The planner's verdict comes before the reservation: a peer it turns down is never
    /// reserved, not even for a moment, and the next unit still gets it.
    #[test]
    fn declined_peer_is_never_reserved() {
        let tc = toolchain(1);
        let p = fake("a", 1, 8, load(8, 7), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let seen = std::cell::Cell::new(None);
        let decline = |h: &PeerHandle| {
            let st = p.lock();
            seen.set(Some((st.fresh(), st.reserved)));
            drop(st);
            assert_eq!(h.host(), "a");
            false
        };
        assert!(ps.pick_if(&tc, None, GIB, &decline).is_none());
        assert_eq!(seen.get(), Some((0, 0)), "asked before reserving");
        let st = p.lock();
        assert_eq!((st.fresh(), st.reserved), (0, 0));
        drop(st);
        let (h, _r) = ps
            .pick_if(&tc, None, GIB, &|_| true)
            .expect("its one free slot");
        assert_eq!(h.host(), "a");
        assert_eq!(p.lock().fresh(), 1);
    }

    /// Our jobs the peer reports in a `Load` are not subtracted again: only
    /// reservations a `Load` may not count yet are: those whose job the peer has not admitted,
    /// and admitted ones until [`SEEN_AFTER`] `Load`s more came.
    #[test]
    fn reported_reservations_not_counted_twice() {
        let tc = toolchain(1);
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let held: Vec<_> = (0..4).map(|_| ps.pick(&tc, None, GIB).unwrap().1).collect();
        assert_eq!(p.lock().fresh(), 4);
        assert_eq!(
            score(&load(8, 0), 8, p.lock().fresh(), GIB),
            4,
            "not reported yet"
        );
        // The peer admits our 4 jobs, and its Loads say so.
        for r in &held {
            r.admitted();
        }
        p.on_load(load(8, 4));
        assert_eq!(p.lock().fresh(), 4, "this Load may predate the admissions");
        p.on_load(load(8, 4));
        assert_eq!(p.lock().fresh(), 0);
        assert_eq!(
            score(&load(8, 4), 8, p.lock().fresh(), GIB),
            4,
            "4 free, not 0"
        );
        assert_eq!(ps.status()[0].running, 4);
        let (_, fifth) = ps.pick(&tc, None, GIB).expect("4 slots are free");
        assert_eq!(p.lock().fresh(), 1);
        drop(held);
        assert_eq!(p.lock().fresh(), 1, "reported ones leave only `running`");
        assert_eq!(ps.status()[0].running, 1);
        drop(fifth);
        assert_eq!(p.lock().fresh(), 0);
        assert_eq!(ps.status()[0].running, 0);
    }

    /// A `Load` that comes after a reservation, but was sent before its job reached the peer's
    /// admission (the job still sending inputs, or its `Ready` not yet here), does not free the
    /// slot: a peer with one serve slot is not given a second job meanwhile (it would queue
    /// there behind the first instead of here).
    #[test]
    fn load_before_admission_keeps_the_reservation() {
        let tc = toolchain(1);
        let p = fake("a", 1, 1, load(1, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![p.clone()]);
        let (_, first) = ps.pick(&tc, None, GIB).expect("its one free slot");
        // Sent before the job was admitted there: its one slot still free.
        p.on_load(load(1, 0));
        p.on_load(load(1, 0));
        assert!(
            ps.pick(&tc, None, GIB).is_none(),
            "a second job sent to a peer whose one slot is ours"
        );
        first.admitted();
        p.on_load(load(1, 0));
        assert!(
            ps.pick(&tc, None, GIB).is_none(),
            "the first Load after the admission may predate it"
        );
        p.on_load(load(1, 1));
        assert!(
            ps.pick(&tc, None, GIB).is_none(),
            "the peer says it is full"
        );
        drop(first);
        p.on_load(load(1, 0));
        assert!(ps.pick(&tc, None, GIB).is_some());
    }

    #[test]
    fn stale_load_not_picked() {
        let tc = toolchain(1);
        let old = Instant::now()
            .checked_sub(timeouts().stale + Duration::from_millis(1))
            .unwrap();
        let ps = peers(vec![fake("a", 1, 8, load(8, 0), old, &[tc.fingerprint])]);
        assert!(ps.pick(&tc, None, GIB).is_none());
    }

    #[test]
    fn pick_requires_exact_fingerprint_and_link_match() {
        let tc = toolchain(1);
        let a = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![a.clone()]);
        assert!(
            ps.pick(&toolchain(2), None, GIB).is_none(),
            "another fingerprint"
        );
        assert!(ps.pick(&tc, None, GIB).is_some());
        assert!(
            ps.pick(&tc, Some(&link("clang-1")), GIB).is_some(),
            "same link"
        );
        assert!(
            ps.pick(&tc, Some(&link("clang-2")), GIB).is_none(),
            "other cc"
        );
        rewelcome(&a, |w| w.link = None);
        assert!(
            ps.pick(&tc, Some(&link("clang-1")), GIB).is_none(),
            "no link"
        );
        assert!(ps.pick(&tc, None, GIB).is_some(), "a non-linking unit");
        a.lock()
            .toolchains
            .insert(tc.fingerprint, ToolchainState::Checking);
        assert!(ps.pick(&tc, None, GIB).is_none(), "only Ready");
    }

    /// A unit whose outputs are bitcode goes to no peer of an mmrc that can't look for its
    /// paths there.
    #[test]
    fn bitcode_goes_only_where_it_is_scanned() {
        let tc = toolchain(1);
        let a = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![a.clone()]);
        let plain = Wants::native(Arc::new(tc.clone()));
        let bitcode = Wants {
            bitcode: true,
            ..plain.clone()
        };
        let takes = |w: &Wants| ps.could_take(w, None, &|_, _| true);
        rewelcome(&a, |w| w.version = SCANS_BITCODE.into());
        assert!(takes(&plain) && takes(&bitcode));
        rewelcome(&a, |w| w.version = "1.1.0".into());
        assert!(takes(&plain) && !takes(&bitcode));
    }

    /// A unit that links goes only to a peer whose toolchain has this machine's linker pieces,
    /// as its answer said: the peer's job server would refuse it. Units that link nothing go
    /// anyway, and so does a target's job, which links with that target's `rust-lld`.
    #[test]
    fn linking_units_go_only_where_the_linker_pieces_match() {
        let tc = toolchain(1);
        let a = fake("a", 1, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let ps = peers(vec![a.clone()]);
        let h = ps.connected().into_iter().next().unwrap();
        // Of two installs of the release there, one is as this machine's.
        h.note_link_tools(tc.fingerprint, vec![[9; 32], tc.link_tools]);
        assert!(ps.pick(&tc, Some(&link("clang-1")), GIB).is_some());
        h.note_link_tools(tc.fingerprint, vec![[9; 32]]);
        assert!(
            ps.pick(&tc, Some(&link("clang-1")), GIB).is_none(),
            "other linker pieces"
        );
        assert!(ps.pick(&tc, None, GIB).is_some(), "a non-linking unit");
        let links = Wants {
            links: true,
            ..Wants::native(Arc::new(tc.clone()))
        };
        assert!(!ps.could_take(&links, None, &|_, _| true));
        assert!(ps.could_take(&Wants::native(Arc::new(tc.clone())), None, &|_, _| true));
        let cross = Want::Target(Arc::new(Cross {
            tc: Arc::new(tc.clone()),
            clippy: false,
            target: tc.host.clone(),
            identity: [7; 32],
            any_style: false,
            macros: false,
        }));
        assert!(h.links_alike(&cross));
    }

    #[test]
    fn linking_string_same_or_local() {
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        let h = p.handle().unwrap();
        assert_eq!(h.linking(&link("clang-1")), "same");
        assert!(h.link_compatible(&link("clang-1")).is_ok());
        rewelcome(&p, |w| w.link = Some(link("clang-0")));
        let h = p.handle().unwrap();
        let s = h.linking(&link("clang-1"));
        assert!(s.starts_with("local: "), "{s}");
        assert!(s.contains("clang-0"), "{s}");
        assert!(h.link_compatible(&link("clang-1")).is_err());
        assert_eq!(p.status(&|| Some(link("clang-1"))).linking, s, "status too");
        rewelcome(&p, |w| w.link = None);
        assert_eq!(
            p.handle().unwrap().linking(&link("clang-1")),
            "local: peer has no link identity"
        );
    }

    /// Doctor's per-peer report: the link, the session (welcome or refusal) and
    /// the peer's developer dir.
    #[test]
    fn status_reports_link_session_and_developer_dir() {
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        rewelcome(&p, |w| {
            w.developer_dir = Some("/Applications/Xcode.app".into())
        });
        let s = p.status(&|| None);
        assert_eq!(
            s.session,
            format!(
                "welcome: mmrc 0 (peer protocol {}), 8 cores, 8 serve slots",
                crate::remote::proto::PEER_PROTOCOL
            )
        );
        assert_eq!(s.developer_dir.as_deref(), Some("/Applications/Xcode.app"));
        assert_eq!(s.connection, "none");
        {
            let mut st = p.lock();
            st.up = false;
            st.error = Some(Failure::Incompatible(
                "the peer does not serve peers".into(),
            ));
        }
        assert_eq!(
            p.status(&|| None).session,
            "refused: the peer does not serve peers"
        );
        p.lock().error = Some(Failure::Other("connect: refused".into()));
        assert_eq!(p.status(&|| None).session, "none: connect: refused");
        let unset = Peer::new(spec("peer"), None, ME, timeouts(), shared());
        let s = unset.status(&|| None);
        assert_eq!(s.connection, "none");
        assert_eq!(s.session, "none yet");
        assert_eq!(s.developer_dir, None);
    }

    #[test]
    fn rendezvous_is_stable_and_moves_only_departed_keys() {
        let (a, b, c) = ([1u8; 16], [2u8; 16], [3u8; 16]);
        let orders = [
            [a, b, c],
            [a, c, b],
            [b, a, c],
            [b, c, a],
            [c, a, b],
            [c, b, a],
        ];
        let mut owned = [0usize; 3];
        for i in 0..1000u32 {
            let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
            let owner = rendezvous(&prekey, &orders[0]);
            for o in &orders[1..] {
                assert_eq!(rendezvous(&prekey, o), owner, "order must not matter");
            }
            owned[usize::from(owner[0] - 1)] += 1;
            let without_c = rendezvous(&prekey, &[b, a]);
            if owner == c {
                assert_ne!(without_c, c);
            } else {
                assert_eq!(without_c, owner, "only c's keys move");
            }
        }
        assert!(owned.iter().all(|&n| n > 200), "spread: {owned:?}");
        assert_eq!(rendezvous(&[0; 32], &[a]), a);
    }

    /// The readiness probe says hello as node 0: a session welcomed with node 0 (or our
    /// own) is no peer's, so it is never connected, never picked and never owns a key.
    #[test]
    fn node_zero_is_never_a_peer() {
        let tc = toolchain(1);
        let zero = fake("z", 0, 8, load(8, 0), Instant::now(), &[tc.fingerprint]);
        let me = fake(
            "self",
            ME[0],
            8,
            load(8, 0),
            Instant::now(),
            &[tc.fingerprint],
        );
        let ps = peers(vec![zero, me]);
        assert!(ps.connected().is_empty());
        assert!(ps.pick(&tc, None, GIB).is_none());
        for i in 0..100u32 {
            let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
            assert!(matches!(ps.owner(&prekey), Owner::Me));
        }
    }

    /// `owner` hands out the peer `rendezvous` picks among this node and the connected peers.
    #[test]
    fn owner_is_rendezvous_over_connected_nodes() {
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        let ps = peers(vec![p.clone()]);
        let mut mine = 0;
        for i in 0..200u32 {
            let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
            let want = rendezvous(&prekey, &[ME, [1; 16]]);
            match ps.owner(&prekey) {
                Owner::Me => {
                    assert_eq!(want, ME);
                    mine += 1;
                }
                Owner::Peer(h) => assert_eq!(h.node(), want),
                Owner::Down(h) => panic!("{h} is up"),
            }
        }
        assert!(mine > 0 && mine < 200, "{mine}");
        p.lock().up = false;
        for i in 0..200u32 {
            let prekey = *blake3::hash(&i.to_le_bytes()).as_bytes();
            assert!(matches!(ps.owner(&prekey), Owner::Me));
        }
    }

    /// A peer whose session went down stays a member for `member_grace`: its keys stay
    /// its own (a request to it fails at once: `Down`), and only after the grace do they move
    /// here.
    #[test]
    fn owner_set_keeps_a_down_peer_for_the_grace() {
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        let ps = peers(vec![p.clone()]);
        let theirs: Vec<Digest> = (0..200u32)
            .map(|i| *blake3::hash(&i.to_le_bytes()).as_bytes())
            .filter(|k| rendezvous(k, &[ME, [1; 16]]) == [1; 16])
            .collect();
        assert!(!theirs.is_empty());
        {
            let mut st = p.lock();
            st.up = false;
            st.down_at = Some(Instant::now());
        }
        for k in &theirs {
            assert!(
                matches!(ps.owner(k), Owner::Down(ref h) if h == "a"),
                "kept"
            );
        }
        assert!(ps.status()[0].member);
        p.lock().down_at = Instant::now().checked_sub(Duration::from_secs(31));
        for k in &theirs {
            assert!(matches!(ps.owner(k), Owner::Me), "moved after the grace");
        }
        assert!(!ps.status()[0].member);
        // Back up: its keys are its own again.
        p.lock().up = true;
        for k in &theirs {
            assert!(matches!(ps.owner(k), Owner::Peer(_)));
        }
    }

    /// The override (`test-hooks`): every pre-key owned by this node, or by the one
    /// peer, whatever the hash says; down, that peer is `Down`.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn owner_override_picks_me_or_the_peer() {
        use crate::daemon::hooks::{Hooks, OwnerPick};
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        let ps = peers(vec![p.clone()]);
        let hooks = Hooks::default();
        ps.lock().hooks = hooks.clone();
        hooks.set_owner(Arc::new(|_| Some(OwnerPick::Peer)));
        for i in 0..50u32 {
            let k = *blake3::hash(&i.to_le_bytes()).as_bytes();
            assert!(matches!(ps.owner(&k), Owner::Peer(ref h) if h.node() == [1; 16]));
        }
        p.lock().up = false;
        assert!(matches!(ps.owner(&[7; 32]), Owner::Down(_)));
        hooks.set_owner(Arc::new(|_| Some(OwnerPick::Me)));
        p.lock().up = true;
        assert!(matches!(ps.owner(&[7; 32]), Owner::Me));
    }

    /// The effective `peer_stale` is 6 × the p99 of the `Load` jitter, clamped to
    /// [floor, ceiling].
    #[test]
    fn effective_stale_is_six_p99_jitters_clamped() {
        use std::collections::VecDeque;
        let ms = Duration::from_millis;
        let (floor, ceiling) = (Duration::from_secs(10), Duration::from_secs(30));
        let eff = |j: &VecDeque<Duration>| effective_stale(floor, ceiling, j);
        assert_eq!(eff(&VecDeque::new()), floor);
        let small: VecDeque<Duration> = (0..200).map(|i| ms(i % 50)).collect();
        assert_eq!(eff(&small), floor);
        // 4 s of jitter at the p99 (the 198th of 200): 24 s.
        let mut big: VecDeque<Duration> = (0..197).map(|_| ms(10)).collect();
        big.extend([ms(4000), ms(4000), ms(4000)]);
        assert_eq!(eff(&big), Duration::from_secs(24));
        // An outlier or two in 200 are past the p99.
        let mut one: VecDeque<Duration> = (0..199).map(|_| ms(10)).collect();
        one.push_back(ms(60_000));
        assert_eq!(eff(&one), floor);
        // Never past the ceiling, however long the jitter.
        let huge: VecDeque<Duration> = (0..200).map(|_| ms(9000)).collect();
        assert_eq!(eff(&huge), ceiling);
        // A ceiling under the floor is the floor.
        assert_eq!(effective_stale(floor, ms(1), &huge), floor);
    }

    /// One early hiccup sets the effective `peer_stale` (it is the p99 of few
    /// samples, clamped) only until it ages out: above the p99 once 100 more `Load`s came, out
    /// of the window after [`JITTER_SAMPLES`].
    #[test]
    fn a_single_jitter_spike_ages_out() {
        let p = fake("a", 1, 8, load(8, 0), Instant::now(), &[]);
        let ms = Duration::from_millis;
        let floor = p.t.stale;
        assert_eq!(
            p.jittered(ms(9000)),
            p.t.stale_max,
            "one early spike: the ceiling"
        );
        let mut at = 1;
        while p.jittered(ms(5)) != floor {
            at += 1;
            assert!(at <= 100, "still raised after {at} samples");
        }
        assert!(at >= 99, "{at}");
        for _ in 0..JITTER_SAMPLES {
            assert_eq!(p.jittered(ms(5)), floor);
        }
        assert!(
            p.lock().jitters.iter().all(|j| *j == ms(5)),
            "the spike left the window"
        );
    }

    /// The `Welcome` of a peer with node `[node; 16]`.
    fn welcome(node: u8) -> Welcome {
        Welcome {
            metered: false,
            takes_commands: true,
            vpn: Default::default(),
            direct: Default::default(),
            protocol: crate::remote::proto::PEER_PROTOCOL,
            version: "0".into(),
            node: [node; 16],
            runs: Vec::new(),
            host_triple: "aarch64-apple-darwin".into(),
            cores: 8,
            slots: 8,
            link: Some(link("clang-1")),
            developer_dir: None,
            toolchains: Vec::new(),
        }
    }

    /// A configured peer with no session yet, with timeouts `t`.
    fn bare(host: &str, t: Timeouts) -> Arc<Peer> {
        Arc::new(Peer::new(spec(host), None, ME, t, shared()))
    }

    type PeerEnd = crate::sys::net::UnixStream;

    /// Serve a control session of `p` (from node `[node; 16]`) on a thread of its own; the
    /// test plays the peer on the returned stream. The thread returns `serve_session`'s
    /// verdict (reconnect at once).
    fn session(p: &Arc<Peer>, node: u8) -> (std::thread::JoinHandle<bool>, PeerEnd) {
        let (ours, theirs) = PeerEnd::pair().unwrap();
        // A fail-safe only: no read here waits this long unless the code under test is broken.
        theirs
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let p = p.clone();
        let t = std::thread::spawn(move || p.serve_session(Session::over(ours), welcome(node)));
        (t, theirs)
    }

    /// The next frame sent to the peer the test plays.
    fn next_msg(peer: &mut PeerEnd) -> PeerMsg {
        crate::protocol::read_frame(peer).unwrap()
    }

    /// Push a `Load` as the peer, and wait until it was taken (its `Alive` answer).
    fn push_load(peer: &mut PeerEnd) {
        crate::protocol::write_frame(peer, &PeerReply::Load(load(8, 0))).unwrap();
        while !matches!(next_msg(peer), PeerMsg::Alive { .. }) {}
    }

    /// Wait for `cond`, which another thread makes true (the bound is a fail-safe only).
    fn until(what: &str, cond: impl Fn() -> bool) {
        let give_up = Instant::now() + Duration::from_secs(60);
        while !cond() {
            assert!(Instant::now() < give_up, "never: {what}");
            std::thread::yield_now();
        }
    }

    /// Request ids never repeat across the control sessions to one peer, so a
    /// `Release` for a `Lead` granted on a lost session can't end a stand-in that another
    /// `Join` got on the next one (the peer ignores an id its session never granted).
    #[test]
    fn request_ids_unique_across_sessions() {
        let p = bare("ids", timeouts());
        let mut ids = Vec::new();
        for _ in 0..2 {
            let (t, mut peer) = session(&p, 1);
            push_load(&mut peer);
            let ctl = p.ctl().expect("session up");
            ids.push(ctl.register(false).unwrap().0);
            ids.push(ctl.register(true).unwrap().0);
            drop(peer);
            assert!(t.join().unwrap(), "a session that got a Load and ended");
        }
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "{ids:?}");
    }

    /// Audit loop: a session takes requests (a handle, ownership) only once its first `Load`
    /// came, so a peer that welcomes and then hangs gets none.
    #[test]
    fn no_requests_before_the_first_load() {
        let p = bare("first-load", timeouts());
        let (t, mut peer) = session(&p, 1);
        until("the session is up", || p.ctl().is_some());
        assert!(p.handle().is_none(), "welcomed, no Load yet");
        assert_eq!(p.membership(), None);
        assert_eq!(state_of(&p), "starting");
        push_load(&mut peer);
        assert!(p.handle().is_some());
        assert_eq!(p.membership(), Some(([1; 16], true)));
        assert_eq!(state_of(&p), "connected");
        drop(peer);
        assert!(t.join().unwrap());
    }

    /// Audit loop: a session that got `Load`s and then went silent (a hung peer) is not
    /// followed by an immediate reconnect: a peer that welcomes, reports and hangs is retried
    /// after the backoff, doubling. One that left (EOF) is reconnected at once, and so is one
    /// that had been up longer than the longest backoff.
    #[test]
    fn a_hung_session_is_retried_after_the_backoff() {
        let quick = Timeouts {
            stale: Duration::from_millis(200),
            ..timeouts()
        };
        let p = bare("hangs", quick);
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let lost = |p: &Peer| p.lost_job.lock().unwrap().take().is_some();
        assert!(!t.join().unwrap(), "hung after a Load: back off");
        assert!(lost(&p), "a silent session counts as a lost job");
        drop(peer);

        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        h.no_job_session();
        assert!(lost(&p), "no job session to one that is up");
        drop(peer);
        assert!(t.join().unwrap(), "left: reconnect at once");
        h.no_job_session();
        assert!(!lost(&p), "one that left lost nothing");

        // Left for being silent on its way: the peer hung unless it answers on another.
        for answers in [true, false] {
            p.lock().left_silent = true;
            p.answered(answers);
            assert_eq!(lost(&p), !answers);
            p.answered(false);
            assert!(!lost(&p), "told once");
        }

        let long = Timeouts {
            backoff_max: Duration::ZERO,
            ..quick
        };
        let p = bare("hangs-late", long);
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        assert!(t.join().unwrap(), "up longer than the longest backoff");
        drop(peer);
    }

    /// Each `Alive` says whether this machine builds, and as a build starts the peers are told out
    /// of turn, once. How recent a `Load` must be to place by it, and how late the next is, go by
    /// when the peer said it comes.
    #[test]
    fn peers_are_told_as_a_build_starts() {
        let p = bare("told", timeouts());
        let mut ps = peers(vec![p.clone()]);
        ps.shared = p.shared.clone();
        let (served, mut peer) = session(&p, 1);
        let building = |m: PeerMsg| match m {
            PeerMsg::Alive { building, .. } => Some(building),
            _ => None,
        };
        let push = |peer: &mut PeerEnd, every_ms: u32| {
            let l = Load {
                every_ms,
                ..load(8, 0)
            };
            crate::protocol::write_frame(peer, &PeerReply::Load(l)).unwrap();
            loop {
                if let Some(b) = building(next_msg(peer)) {
                    break b;
                }
            }
        };
        assert!(!push(&mut peer, 2000));
        for _ in 0..3 {
            ps.building();
        }
        assert_eq!(building(next_msg(&mut peer)), Some(true), "told at once");
        assert!(push(&mut peer, 500), "once: the next is the `Load`'s");
        drop(peer);
        served.join().unwrap();

        let own = Duration::from_millis(500);
        assert_eq!(gap_after(&load(8, 0), own), own);
        let slow = Load {
            every_ms: 2000,
            ..load(8, 0)
        };
        assert_eq!(gap_after(&slow, own), Duration::from_secs(2));
    }

    /// A silence the peer said to expect ends no session, however short this end's own limit.
    #[test]
    fn an_announced_silence_is_no_loss() {
        let short = Duration::from_millis(200);
        let t = Timeouts {
            stale: short,
            stale_max: short,
            ..timeouts()
        };
        let p = bare("seldom", t);
        let (served, mut peer) = session(&p, 1);
        let l = Load {
            every_ms: 3_600_000,
            ..load(8, 0)
        };
        crate::protocol::write_frame(&mut peer, &PeerReply::Load(l)).unwrap();
        while !matches!(next_msg(&mut peer), PeerMsg::Alive { .. }) {}
        std::thread::sleep(short * 4);
        assert!(!served.is_finished());
        // One that says nothing of its pace is lost by the limit.
        push_load(&mut peer);
        served.join().unwrap();
    }

    /// A peer whose `Load`s go on while it answers no question (its store's disk hangs) holds
    /// no unit: a question gives up after `peer_stale`, the ones after it at once, until it
    /// answers one again. A `Join` given up is released, should it have been granted.
    #[test]
    fn a_peer_that_answers_nothing_holds_no_unit() {
        let t = Timeouts {
            stale: Duration::from_secs(1),
            stale_max: Duration::from_secs(1),
            ..timeouts()
        };
        for join in [false, true] {
            let p = bare("stuck", t);
            let (served, mut peer) = session(&p, 1);
            push_load(&mut peer);
            let h = p.handle().unwrap();
            let ask = move |h: &PeerHandle| match join {
                true => (h.request_then_watch(|id| PeerMsg::Join {
                    id,
                    prekey: [1; 32],
                    key: [2; 32],
                }))
                .map(drop),
                false => h.lookup(&[1; 32]).map(drop),
            };
            let (tx, rx) = mpsc::channel();
            let h2 = h.clone();
            std::thread::spawn(move || tx.send(ask(&h2)));
            let (mut asked, mut released, mut answer) = (None, None, None);
            let began = Instant::now();
            while (answer.is_none() || (join && released.is_none()))
                && began.elapsed() < Duration::from_secs(20)
            {
                crate::protocol::write_frame(&mut peer, &PeerReply::Load(load(8, 0))).unwrap();
                loop {
                    match next_msg(&mut peer) {
                        PeerMsg::Lookup { id, .. } | PeerMsg::Join { id, .. } => asked = Some(id),
                        PeerMsg::Release { id, stored } => released = Some((id, stored)),
                        PeerMsg::Alive { .. } => break,
                        _ => {}
                    }
                }
                answer = answer.or(rx.recv_timeout(Duration::from_millis(50)).ok());
            }
            assert_eq!(answer, Some(Err(Lost)), "join {join}");
            assert_eq!(released, asked.filter(|_| join).map(|id| (id, false)));
            let again = Instant::now();
            assert_eq!(ask(&h), Err(Lost));
            assert!(again.elapsed() < Duration::from_millis(500));
            // Its late answer: it is asked again.
            let late = PeerReply::Manifests {
                id: asked.unwrap(),
                list: Vec::new(),
            };
            crate::protocol::write_frame(&mut peer, &late).unwrap();
            push_load(&mut peer);
            let h2 = h.clone();
            let asking = std::thread::spawn(move || h2.lookup(&[3; 32]));
            let id = loop {
                if let PeerMsg::Lookup { id, .. } = next_msg(&mut peer) {
                    break id;
                }
            };
            let list = Vec::new();
            crate::protocol::write_frame(&mut peer, &PeerReply::Manifests { id, list }).unwrap();
            assert_eq!(asking.join().unwrap(), Ok(Vec::new()));
            drop(peer);
            served.join().unwrap();
        }
    }

    /// Job sessions opened ahead and idle too long are closed though no job asks for one.
    #[test]
    fn idle_job_sessions_go_without_a_job() {
        use crate::remote::transport::WARM_IDLE;
        let s = spec("idle");
        let link = link_to(&s);
        let p = Arc::new(Peer::new(s, Some(link.clone()), ME, timeouts(), shared()));
        let (served, mut peer) = session(&p, 1);
        let (ours, _theirs) = PeerEnd::pair().unwrap();
        let old = Instant::now().checked_sub(WARM_IDLE).unwrap();
        link.set_ahead(vec![(Session::over(ours), old)]);
        let began = Instant::now();
        while link.ahead_open() > 0 && began.elapsed() < Duration::from_secs(20) {
            push_load(&mut peer);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(link.ahead_open(), 0);
        drop(peer);
        served.join().unwrap();
    }

    /// `status` asks for the local link identity (which may run `cc`, `ld` and
    /// `xcrun`) without holding the peer's lock, which its `Load`s and `pick` take.
    #[test]
    fn status_asks_local_link_outside_the_peer_lock() {
        let p = fake("s", 1, 8, load(8, 0), Instant::now(), &[]);
        let local = || {
            assert!(p.st.try_lock().is_ok(), "asked under the peer lock");
            Some(link("clang-1"))
        };
        assert_eq!(p.status(&local).linking, "same");
    }

    /// A `State` for registry tests, under `td`.
    fn test_state(td: &std::path::Path) -> Arc<State> {
        let paths = crate::config::Paths {
            dir: td.join("state"),
            socket: td.join("state/d.sock"),
            config_file: td.join("none.toml"),
        };
        let opts = Options::for_paths(&paths);
        Arc::new(State::new(&paths, Config::default(), opts))
    }

    /// A reload (and `stop_all`) stops peers without holding the registry lock,
    /// which every compile's `pick` and `owner` take: a link's stop may take a while.
    #[test]
    fn peers_stop_outside_the_registry_lock() {
        let td = tempfile::tempdir().unwrap();
        let st = test_state(td.path());
        for reload in [true, false] {
            let p = fake("gone", 1, 8, load(8, 0), Instant::now(), &[]);
            let ps = peers(vec![p.clone()]);
            ps.lock().state = Some(Arc::downgrade(&st));
            // The peer's stop blocks on this until the test lets it go (taken as a plain lock:
            // this thread reads the peer's state meanwhile).
            let slot = p.link.lock().unwrap();
            std::thread::scope(|s| {
                let stopping = s.spawn(|| {
                    if reload {
                        ps.reload(&Config::default());
                    } else {
                        ps.stop_all();
                    }
                });
                until("the peer is stopping", || p.lock().stopping);
                let free = ps.reg.try_lock().is_ok();
                drop(slot);
                stopping.join().unwrap();
                assert!(free, "registry locked across a stop (reload {reload})");
            });
            assert!(ps.lock().list.is_empty());
        }
    }

    /// The daemon's discovery announces this machine exactly while the config in force serves
    /// peers: from the moment it is handed over, then at each reload; `stop_all` drops it.
    #[test]
    fn announces_as_each_config_in_force_says() {
        #[derive(Clone, Default)]
        struct Fake(Arc<Mutex<Vec<&'static str>>>);
        impl Announce for Fake {
            fn announce(&self, on: bool) {
                self.0.lock().unwrap().push(if on { "on" } else { "off" });
            }
        }
        impl Drop for Fake {
            fn drop(&mut self) {
                if Arc::strong_count(&self.0) == 2 {
                    self.0.lock().unwrap().push("dropped");
                }
            }
        }
        let td = tempfile::tempdir().unwrap();
        let st = test_state(td.path());
        let ps = peers(Vec::new());
        ps.lock().state = Some(Arc::downgrade(&st));
        let log = Fake::default();
        let put = |c: Config| {
            st.set_config(c, None);
            ps.reload(&st.cfg());
        };
        put(Config {
            serve_peers: Some(false),
            ..Config::default()
        });
        ps.set_announcer(Box::new(log.clone()));
        put(Config::default());
        put(Config {
            serve_peers: Some(false),
            ..Config::default()
        });
        put(Config::default());
        ps.stop_all();
        assert_eq!(
            *log.0.lock().unwrap(),
            ["off", "on", "off", "on", "dropped"]
        );
    }

    /// Once `stop_all` ran (the daemon on its way out), a reload (a `mmrc setup`, a
    /// SIGHUP) starts no peer, and an announcer handed over is dropped unannounced:
    /// nothing started then would be stopped before the process exits.
    #[test]
    fn nothing_starts_after_stop_all() {
        #[derive(Clone, Default)]
        struct Fake(Arc<Mutex<Vec<&'static str>>>);
        impl Announce for Fake {
            fn announce(&self, on: bool) {
                self.0.lock().unwrap().push(if on { "on" } else { "off" });
            }
        }
        impl Drop for Fake {
            fn drop(&mut self) {
                if Arc::strong_count(&self.0) == 2 {
                    self.0.lock().unwrap().push("dropped");
                }
            }
        }
        let td = tempfile::tempdir().unwrap();
        let st = test_state(td.path());
        let ps = peers(Vec::new());
        ps.lock().state = Some(Arc::downgrade(&st));
        ps.stop_all();
        st.membership
            .add(crate::farm::members::Body::Member {
                key: spec("late").key,
                role: crate::farm::members::Role::Worker,
                how: crate::farm::members::How::Code,
            })
            .unwrap();
        ps.reload(&st.cfg());
        assert!(ps.status().is_empty(), "a peer started after stop_all");
        let log = Fake::default();
        ps.set_announcer(Box::new(log.clone()));
        ps.reload(&st.cfg());
        assert_eq!(*log.0.lock().unwrap(), ["dropped"]);
        assert!(ps.status().is_empty());
    }

    /// The client half of the server's bound on its answering threads: a
    /// session asks `HasToolchain` about a fingerprint once, however many units want it while
    /// it is asked, and not again once answered.
    #[test]
    fn one_ask_per_fingerprint_per_session() {
        let p = bare("asks-once", timeouts());
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let tc = Arc::new(toolchain(1));
        let h = p.handle().unwrap();
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..4 {
                        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
                    }
                });
            }
        });
        let PeerMsg::HasToolchain { id, .. } = next_msg(&mut peer) else {
            panic!("not a HasToolchain");
        };
        crate::protocol::write_frame(
            &mut peer,
            &PeerReply::ToolchainAnswer {
                id,
                have: true,
                link_tools: Vec::new(),
            },
        )
        .unwrap();
        until("answered", || {
            p.lock().toolchains.get(&tc.fingerprint) == Some(&ToolchainState::Ready)
        });
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready);
        peer.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let more = crate::protocol::read_frame::<_, PeerMsg>(&mut peer);
        assert!(more.is_err(), "asked again: {more:?}");
        drop(peer);
        assert!(t.join().unwrap());
    }

    /// A reload keeps a `Ready` answer in use (no local dip) while it asks
    /// the peer again, and the new answer replaces it. Other settled answers are forgotten;
    /// checks under way are kept.
    #[test]
    fn reload_keeps_ready_and_asks_again() {
        let s = spec("reask");
        let link = link_to(&s);
        let p = Arc::new(Peer::new(s, Some(link), ME, timeouts(), shared()));
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let tc = Arc::new(toolchain(1));
        let (gone, checking) = ([2; 32], [3; 32]);
        {
            let mut st = p.lock();
            st.toolchains.insert(tc.fingerprint, ToolchainState::Ready);
            st.toolchains
                .insert(gone, ToolchainState::Unavailable("no".into()));
            st.toolchains.insert(checking, ToolchainState::Checking);
        }
        p.forget_toolchains();
        {
            let st = p.lock();
            assert_eq!(st.toolchains.get(&gone), None);
            assert_eq!(
                st.toolchains.get(&checking),
                Some(&ToolchainState::Checking)
            );
        }
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready, "no dip");
        let id = loop {
            if let PeerMsg::HasToolchain {
                id, fingerprint, ..
            } = next_msg(&mut peer)
            {
                assert_eq!(fingerprint, tc.fingerprint);
                break id;
            }
        };
        assert_eq!(
            h.ensure_toolchain(&tc),
            ToolchainState::Ready,
            "while asked"
        );
        crate::protocol::write_frame(
            &mut peer,
            &PeerReply::ToolchainAnswer {
                id,
                have: false,
                link_tools: Vec::new(),
            },
        )
        .unwrap();
        // The install asked for (it installs nothing here), then asked again: still lacking.
        let id = loop {
            if let PeerMsg::HasToolchain { id, .. } = next_msg(&mut peer) {
                break id;
            }
        };
        crate::protocol::write_frame(
            &mut peer,
            &PeerReply::ToolchainAnswer {
                id,
                have: false,
                link_tools: Vec::new(),
            },
        )
        .unwrap();
        until("the new answer replaced Ready", || {
            matches!(
                p.lock().toolchains.get(&tc.fingerprint),
                Some(ToolchainState::Unavailable(_))
            )
        });
        drop(peer);
        assert!(t.join().unwrap());
    }

    /// A check waiting on a sync (which may hang) is released
    /// when its session is lost or the peer stops, not only when the sync ends.
    #[test]
    fn sync_waiters_released_by_session_loss_and_stop() {
        let fp = [4; 32];
        for stop in [false, true] {
            let p = bare("waits", timeouts());
            let (t, mut peer) = session(&p, 1);
            push_load(&mut peer);
            let session = {
                let mut st = p.lock();
                st.synced.insert(fp, SyncRec::Running);
                st.session
            };
            let (tx, rx) = mpsc::channel();
            let waiter = p.clone();
            std::thread::spawn(move || {
                let _ = tx.send(waiter.wait_sync(&fp, session));
            });
            until("the check waits", || {
                p.lock().toolchains.get(&fp) == Some(&ToolchainState::Syncing)
            });
            if stop {
                p.stop();
            } else {
                drop(peer);
            }
            let got = rx.recv_timeout(Duration::from_secs(60));
            assert_eq!(got, Ok(Some(None)), "stop {stop}");
            assert!(matches!(p.lock().synced.get(&fp), Some(SyncRec::Running)));
            let _ = t.join();
        }
    }

    /// Calls of [`complete_syncer`].
    static COMPLETE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn complete_syncer(_: &Link, _: NodeId, _: &Toolchain) -> Result<(), SyncFail> {
        COMPLETE_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// A peer whose copy of a toolchain lacks the component that brings this machine's linker
    /// pieces is asked for it once, in use meanwhile; not when no component here brings any.
    #[test]
    fn a_peer_is_given_the_linker_components_it_lacks() {
        let s = spec("complete");
        let link = link_to(&s);
        let sh = shared();
        *sh.syncer.lock().unwrap() = complete_syncer;
        let p = Arc::new(Peer::new(s, Some(link), ME, timeouts(), sh));
        let d = tempfile::tempdir().unwrap();
        let with = |fp: u8, components: &str| {
            let sysroot = d.path().join(fp.to_string());
            std::fs::create_dir_all(sysroot.join("lib/rustlib")).unwrap();
            std::fs::write(sysroot.join("lib/rustlib/components"), components).unwrap();
            Arc::new(Toolchain {
                sysroot,
                link_tools: [5; 32],
                ..toolchain(fp)
            })
        };
        let plain = with(1, "rustc\nclippy-preview\n");
        let tools = with(2, "rustc\nllvm-tools-preview\n");
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        let answer = |peer: &mut PeerEnd, pieces: u8| loop {
            if let PeerMsg::HasToolchain { id, .. } = next_msg(peer) {
                let link_tools = vec![[pieces; 32]];
                let reply = PeerReply::ToolchainAnswer {
                    id,
                    have: true,
                    link_tools,
                };
                crate::protocol::write_frame(peer, &reply).unwrap();
                return;
            }
        };
        let alike = |tc: &Arc<Toolchain>| h.links_alike(&Want::Toolchain(tc.clone()));
        let ready = |tc: &Arc<Toolchain>| {
            until("ready", || h.ensure_toolchain(tc) == ToolchainState::Ready);
        };
        h.ensure_toolchain(&plain);
        answer(&mut peer, 9);
        ready(&plain);
        h.ensure_toolchain(&tools);
        answer(&mut peer, 9);
        ready(&tools);
        answer(&mut peer, 5);
        until("completed", || alike(&tools));
        assert!(!alike(&plain));
        assert_eq!(COMPLETE_CALLS.load(Ordering::SeqCst), 1);
        // Asked again after a reload: still another answer, but no second request.
        p.forget_toolchains();
        h.ensure_toolchain(&tools);
        answer(&mut peer, 9);
        until("the new answer", || !alike(&tools));
        drop(peer);
        assert!(t.join().unwrap());
        assert_eq!(COMPLETE_CALLS.load(Ordering::SeqCst), 1);
    }

    /// Syncs of [`stale_syncs_run_again`]: calls, and whether they fail.
    static RESYNC_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static RESYNC_FAILS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    fn resync_syncer(_: &Link, _: NodeId, _: &Toolchain) -> Result<(), SyncFail> {
        RESYNC_CALLS.fetch_add(1, Ordering::SeqCst);
        if RESYNC_FAILS.load(Ordering::SeqCst) {
            Err(SyncFail::Fix("the peer is too old".into()))
        } else {
            Ok(())
        }
    }

    /// A failed sync, or one after which the peer still lacks the toolchain, is tried again
    /// once it is stale: after [`SYNC_RETRY`] on one session, after
    /// [`SYNC_RETRY_NEW_SESSION`] on a later one, and never before.
    #[test]
    fn stale_syncs_run_again() {
        let s = spec("resync");
        let link = link_to(&s);
        let sh = shared();
        *sh.syncer.lock().unwrap() = resync_syncer;
        let p = Arc::new(Peer::new(s, Some(link), ME, timeouts(), sh));
        let tc = Arc::new(toolchain(1));
        let fp = tc.fingerprint;
        let calls = || RESYNC_CALLS.load(Ordering::SeqCst);
        let failed = ToolchainState::Unavailable("the peer is too old".into());
        let answer = |peer: &mut PeerEnd, have: bool| loop {
            if let PeerMsg::HasToolchain { id, .. } = next_msg(peer) {
                crate::protocol::write_frame(
                    peer,
                    &PeerReply::ToolchainAnswer {
                        id,
                        have,
                        link_tools: Vec::new(),
                    },
                )
                .unwrap();
                return;
            }
        };
        let ended = || {
            matches!(
                p.lock().synced.get(&fp),
                Some(SyncRec::Failed(..) | SyncRec::Done(..))
            )
        };
        let settled_at = |s: &ToolchainState| {
            until("the answer", || p.lock().toolchains.get(&fp) == Some(s));
            until("the sync recorded", ended);
        };
        // The sync ended `d` before now.
        let ended_ago = |d: Duration| match p.lock().synced.get_mut(&fp) {
            Some(SyncRec::Failed(_, e) | SyncRec::Done(_, e)) => e.at = Instant::now() - d,
            other => panic!("{other:?}"),
        };

        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        answer(&mut peer, false);
        settled_at(&failed);
        assert_eq!(calls(), 1);
        ended_ago(SYNC_RETRY - Duration::from_secs(60));
        assert_eq!(h.ensure_toolchain(&tc), failed, "not stale yet");
        assert!(p.lock().synced.contains_key(&fp), "no sync again");

        // Stale on the same session: the answer stays shown while it is synced again.
        ended_ago(SYNC_RETRY);
        assert_eq!(h.ensure_toolchain(&tc), failed);
        assert!(!ended(), "the stale sync is forgotten");
        answer(&mut peer, false);
        until("synced again", || calls() == 2);
        settled_at(&failed);
        drop(peer);
        assert!(t.join().unwrap());

        // A later session: asked again, synced again only once the sync is old enough.
        ended_ago(Duration::ZERO);
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        answer(&mut peer, false);
        settled_at(&failed);
        assert_eq!(calls(), 2, "a sync just failed");
        ended_ago(SYNC_RETRY_NEW_SESSION);
        RESYNC_FAILS.store(false, Ordering::SeqCst);
        assert_eq!(h.ensure_toolchain(&tc), failed);
        assert!(!ended(), "the stale sync is forgotten");
        answer(&mut peer, false);
        answer(&mut peer, true);
        settled_at(&ToolchainState::Ready);
        assert_eq!(calls(), 3);

        // A sync that made it ready stands.
        ended_ago(SYNC_RETRY);
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready);
        assert!(p.lock().synced.contains_key(&fp));
        drop(peer);
        assert!(t.join().unwrap());
    }

    /// A toolchain a sync gave the peer and that it lost since is synced again, once the sync
    /// is old enough: the record of a sync that worked keeps no peer out.
    #[test]
    fn a_synced_toolchain_the_peer_lost_is_synced_again() {
        let ready = SyncRec::Done(Some(ToolchainState::Ready), Ended::now(1));
        let after = |d: Duration| Instant::now() + d;
        assert!(!ready.stale(1, after(SYNC_RETRY - Duration::from_secs(5))));
        assert!(ready.stale(1, after(SYNC_RETRY)));
        assert!(!ready.stale(2, after(Duration::ZERO)));
        assert!(ready.stale(2, after(SYNC_RETRY_NEW_SESSION)));
        assert!(!SyncRec::Running.stale(2, after(SYNC_RETRY)));
    }

    /// Only jobs show whether a way breaks them: one that broke most gets a unit now and then
    /// still, or a peer that restarted under its jobs would get none again.
    #[test]
    fn a_way_that_broke_its_jobs_is_probed_still() {
        let way = crate::remote::paths::Way::default();
        assert_eq!(probe_every(&way), Some(PROBE_EVERY));
        let broken = crate::remote::paths::Way { p_fail: 1.0, ..way };
        assert_eq!(probe_every(&broken), Some(PROBE_BROKEN_EVERY));
        let metered = crate::remote::paths::Way {
            metered: true,
            ..way
        };
        assert_eq!(probe_every(&metered), None);
        let degraded = crate::remote::paths::Way {
            degraded: true,
            ..broken
        };
        assert_eq!(probe_every(&degraded), None);
    }

    /// `status`, the transfer policy of a job and the planner's reads run at once on one
    /// connected peer, over and over, and all of them finish.
    #[test]
    fn status_and_job_policy_at_once_finish() {
        let p = fake("both-ways", 2, 8, load(8, 0), Instant::now(), &[]);
        *p.link_slot() = Some(link_to(&spec("both-ways")));
        let h = p.handle().expect("connected");
        let at: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
        let (tx, rx) = mpsc::channel();
        let until = Instant::now() + Duration::from_secs(2);
        for i in 0..6 {
            let (p, h, tx) = (p.clone(), h.clone(), tx.clone());
            std::thread::spawn(move || {
                let mut n = 0u64;
                while Instant::now() < until {
                    match i % 3 {
                        0 => drop(p.status(&|| None)),
                        1 => drop(h.policy(Some(at), 1, 1)),
                        _ => drop((h.finish(Duration::from_secs(1), Some(1)), h.costs())),
                    }
                    n += 1;
                }
                let _ = tx.send(n);
            });
        }
        drop(tx);
        for _ in 0..6 {
            let n = rx
                .recv_timeout(Duration::from_secs(30))
                .expect("a thread never finished: the peer's locks deadlocked");
            assert!(n > 0);
        }
    }

    /// A first session to a peer node whose toolchains were found `Ready` before (an
    /// earlier daemon's book, here put in by hand) uses them at once and asks about them
    /// again; another node's session does not get them.
    #[test]
    fn a_first_session_uses_the_toolchains_its_node_had_ready() {
        let p = bare("kept", timeouts());
        let tc = Arc::new(toolchain(1));
        let fp = tc.fingerprint;
        {
            let mut g = p.shared.ready.lock().unwrap();
            g.loaded = true;
            g.nodes
                .entry([1; 16])
                .or_default()
                .fps
                .insert(fp, now_secs());
        }
        let asked = |peer: &mut PeerEnd| loop {
            if let PeerMsg::HasToolchain { id, .. } = next_msg(peer) {
                let have = PeerReply::ToolchainAnswer {
                    id,
                    have: true,
                    link_tools: Vec::new(),
                };
                crate::protocol::write_frame(peer, &have).unwrap();
                return;
            }
        };
        let (t, mut peer) = session(&p, 2);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        asked(&mut peer);
        // Node 2's answer goes into the book.
        until("in the book", || {
            p.shared.kept_ready(&[2; 16], "").contains(&fp)
        });
        assert!(p.shared.kept_ready(&[1; 16], "").contains(&fp));
        drop(peer);
        t.join().unwrap();

        let p = bare("kept2", timeouts());
        {
            let mut g = p.shared.ready.lock().unwrap();
            g.loaded = true;
            g.nodes
                .entry([1; 16])
                .or_default()
                .fps
                .insert(fp, now_secs());
        }
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready, "no wait");
        asked(&mut peer);
        until("asked again, still ready", || {
            let st = p.lock();
            !st.recheck.contains(&fp) && st.toolchains.get(&fp) == Some(&ToolchainState::Ready)
        });
        drop(peer);
        t.join().unwrap();

        // What the node had ready under another build is not used: it is asked first, and
        // its answer replaces the book's.
        let p = bare("kept3", timeouts());
        {
            let mut g = p.shared.ready.lock().unwrap();
            g.loaded = true;
            let n = g.nodes.entry([1; 16]).or_default();
            n.build = "an older build".into();
            n.fps.insert(fp, now_secs());
        }
        assert!(p.shared.kept_ready(&[1; 16], "").is_empty());
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        asked(&mut peer);
        until("in the book under this build", || {
            p.shared.kept_ready(&[1; 16], "").contains(&fp)
        });
        assert!(p.shared.kept_ready(&[1; 16], "an older build").is_empty());
        drop(peer);
        t.join().unwrap();
    }

    /// The ready book written by one daemon is what the next one reads, each node's
    /// toolchains under the build it ran.
    #[test]
    fn the_ready_book_outlasts_a_restart_by_build() {
        let td = tempfile::tempdir().unwrap();
        let path = td.path().join(READY_FILE);
        let rows = vec![([1u8; 16], "b1".to_string(), [7u8; 32], now_secs())];
        crate::daemon::keep::save(&path, READY_KIND, &rows).unwrap();
        let back: Vec<(NodeId, String, Digest, u64)> =
            crate::daemon::keep::load(&path, READY_KIND).unwrap();
        assert_eq!(back, rows);
    }

    /// A new control session to the same peer (its daemon restarted) keeps its `Ready`
    /// toolchains in use while it asks about them again; a session from another node starts
    /// with none.
    #[test]
    fn ready_toolchains_outlast_a_new_session_to_the_same_peer() {
        let p = bare("again", timeouts());
        let tc = Arc::new(toolchain(1));
        let fp = tc.fingerprint;
        let answer = |peer: &mut PeerEnd| loop {
            if let PeerMsg::HasToolchain { id, .. } = next_msg(peer) {
                let have = PeerReply::ToolchainAnswer {
                    id,
                    have: true,
                    link_tools: Vec::new(),
                };
                crate::protocol::write_frame(peer, &have).unwrap();
                return;
            }
        };
        let settled = || {
            let st = p.lock();
            !st.recheck.contains(&fp) && st.toolchains.get(&fp) == Some(&ToolchainState::Ready)
        };
        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        answer(&mut peer);
        until("ready", settled);
        drop(peer);
        t.join().unwrap();

        let (t, mut peer) = session(&p, 1);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Ready);
        answer(&mut peer);
        until("asked again, still ready", settled);
        drop(peer);
        t.join().unwrap();

        let (t, mut peer) = session(&p, 2);
        push_load(&mut peer);
        let h = p.handle().unwrap();
        assert_eq!(h.ensure_toolchain(&tc), ToolchainState::Checking);
        answer(&mut peer);
        until("ready on the other node", settled);
        drop(peer);
        t.join().unwrap();
    }
}
