//! Wire protocol between the rustc wrapper and the daemon: a byte hello, then length-prefixed
//! postcard frames.
//!
//! Every connection to a daemon socket (wrapper, CLI, peer) starts with the client's [`Hello`]
//! and the daemon's reply. Its framing never changes, so builds of any age can tell they don't
//! speak the same protocol, and neither side ever waits for bytes the other does not send:
//! - hello: [`HELLO_MAGIC`], u8 [`Channel`], u16 BE length, then that many bytes of version;
//! - reply: u8 (0 accept, 1 mismatch), u16 BE length, then that many bytes of version (the
//!   daemon's).
//!
//! A version is u32 BE protocol, u16 BE build length, build, u64 BE wire hash, u64 BE build
//! time; a reader takes the fields its length holds (one missing reads as 0, or empty) and
//! skips any after them. The daemon accepts a hello whose protocol and wire are its own for
//! that channel; builds are informational. On a mismatch it closes the connection.

use crate::daemon::stats::StatsSnapshot;
use crate::remote::proto::PEER_PROTOCOL;
use crate::sys::net::UnixStream;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The wrapper↔daemon protocol, sent in the byte hello; a daemon refuses any other.
pub const PROTOCOL_VERSION: u32 = 1;
/// Largest accepted frame body (256 MiB).
pub const MAX_FRAME: usize = 256 * 1024 * 1024;
/// The first step a frame's buffer grows by as its body is read (it doubles after).
const FRAME_STEP: usize = 8 << 20;
/// First bytes of every hello. Never changes.
pub const HELLO_MAGIC: [u8; 4] = *b"MMRC";

/// Who is connecting, which selects the protocol the hello's version is compared with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    /// The wrapper and the CLI ([`PROTOCOL_VERSION`]).
    Local = 1,
    /// Another daemon ([`PEER_PROTOCOL`]).
    Peer = 2,
}

impl Channel {
    /// This build's protocol on the channel.
    pub fn protocol(self) -> u32 {
        match self {
            Channel::Local => PROTOCOL_VERSION,
            Channel::Peer => PEER_PROTOCOL,
        }
    }

    fn from_byte(b: u8) -> Option<Channel> {
        match b {
            1 => Some(Channel::Local),
            2 => Some(Channel::Peer),
            _ => None,
        }
    }
}

/// One side's hello: its channel, its protocol on that channel, its build
/// ([`crate::build()`]), its wire hash ([`crate::WIRE`]) and its build time
/// ([`crate::build_time`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub channel: Channel,
    pub protocol: u32,
    pub build: String,
    pub wire: u64,
    pub time: u64,
}

impl Hello {
    /// This build's hello on `channel`.
    pub fn ours(channel: Channel) -> Hello {
        Hello {
            channel,
            protocol: channel.protocol(),
            build: crate::build().to_string(),
            wire: crate::reexec::own_wire(),
            time: crate::build_time(),
        }
    }

    /// Whether the two sides can talk: the same protocol and the same wire.
    pub fn fits(&self, o: &Hello) -> bool {
        self.protocol == o.protocol && self.wire == o.wire
    }

    /// Whether this side's mmrc is newer than `o`'s ([`newer`]).
    pub fn newer_than(&self, o: &Hello) -> bool {
        newer(
            (self.protocol, &self.build, self.time),
            (o.protocol, &o.build, o.time),
        )
    }
}

/// Whether the first of two builds (protocol, identity, build time) is newer: a higher protocol;
/// else, of two releases, the higher version; else a later build time. Two of one identity are
/// the same build, whenever each machine compiled it (a machine that took the other's for older
/// would replace it, over and over), unless it says no more than that its sources were edited.
pub fn newer(a: (u32, &str, u64), b: (u32, &str, u64)) -> bool {
    use crate::farm::upgrade::compare;
    if a.0 != b.0 {
        return a.0 > b.0;
    }
    if a.1 == b.1 && !a.1.ends_with("-dirty") {
        return false;
    }
    match (release(a.1), release(b.1)) {
        (Some(x), Some(y)) => compare(x, y).is_gt(),
        _ => a.2 > b.2,
    }
}

/// The version build identity `build` is, for a release built without its git checkout: not
/// what `git describe` says (`1.2.0-0-gabc`, a bare hash).
fn release(build: &str) -> Option<&str> {
    let (core, pre) = build.split_once('-').unwrap_or((build, ""));
    let numbers = core.split('.').filter(|n| n.parse::<u64>().is_ok()).count();
    let whole = numbers == 3 && core.split('.').count() == 3;
    (whole && !pre.contains('-') && pre != "dirty").then_some(build)
}

impl std::fmt::Display for Hello {
    /// `<build> (protocol N)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (protocol {})", self.build, self.protocol)
    }
}

/// The daemon's answer to a hello.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelloReply {
    Accept,
    /// A different protocol or wire: the daemon's own hello. The daemon closes the connection.
    Mismatch(Hello),
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// A hello's version, as the hello and its reply end: its length (u16 BE), then the protocol
/// (u32 BE), the build (u16 BE length, bytes), the wire hash and the build time (u64 BE each).
fn put_version(b: &mut Vec<u8>, h: &Hello) -> io::Result<()> {
    let mut v = Vec::new();
    let len = u16::try_from(h.build.len()).map_err(|_| invalid("build name too long"))?;
    v.extend_from_slice(&h.protocol.to_be_bytes());
    v.extend_from_slice(&len.to_be_bytes());
    v.extend_from_slice(h.build.as_bytes());
    v.extend_from_slice(&h.wire.to_be_bytes());
    v.extend_from_slice(&h.time.to_be_bytes());
    let all = u16::try_from(v.len()).map_err(|_| invalid("build name too long"))?;
    b.extend_from_slice(&all.to_be_bytes());
    b.extend_from_slice(&v);
    Ok(())
}

/// Read a version written by [`put_version`] as a hello on `channel`: exactly the bytes its
/// length says. A field past them reads as 0 (the build as empty); bytes after the known
/// fields are skipped.
fn read_version<R: Read>(r: &mut R, channel: Channel) -> io::Result<Hello> {
    let mut len = [0u8; 2];
    r.read_exact(&mut len)?;
    let mut v = vec![0u8; u16::from_be_bytes(len) as usize];
    r.read_exact(&mut v)?;
    let mut rest = v.as_slice();
    let mut take = |n: usize| -> Option<&[u8]> {
        let (a, b) = rest.split_at_checked(n)?;
        rest = b;
        Some(a)
    };
    let u64_of = |b: Option<&[u8]>| b.map_or(0, |b| u64::from_be_bytes(b.try_into().expect("8")));
    let protocol = take(4).map_or(0, |b| u32::from_be_bytes(b.try_into().expect("4 bytes")));
    let build_len = take(2).map_or(0, |b| u16::from_be_bytes(b.try_into().expect("2 bytes")));
    let build = match take(build_len as usize) {
        Some(b) => String::from_utf8(b.to_vec()).map_err(|_| invalid("build name not UTF-8"))?,
        None => String::new(),
    };
    let wire = u64_of(take(8));
    let time = u64_of(take(8));
    Ok(Hello {
        channel,
        protocol,
        build,
        wire,
        time,
    })
}

/// Write `h` as a hello.
pub fn write_hello<W: Write>(w: &mut W, h: &Hello) -> io::Result<()> {
    let mut b = HELLO_MAGIC.to_vec();
    b.push(h.channel as u8);
    put_version(&mut b, h)?;
    w.write_all(&b)?;
    w.flush()
}

/// Read a hello written by [`write_hello`]. Anything else (another program, a client from
/// before the hello, an unknown channel) is `InvalidData`.
pub fn read_hello<R: Read>(r: &mut R) -> io::Result<Hello> {
    let mut head = [0u8; 5];
    r.read_exact(&mut head)?;
    if head[..4] != HELLO_MAGIC {
        return Err(invalid("not a mmrc hello"));
    }
    let channel = Channel::from_byte(head[4]).ok_or_else(|| invalid("unknown hello channel"))?;
    read_version(r, channel)
}

/// Write the daemon's reply: accept, or mismatch; either way with the daemon's hello `ours`.
pub fn write_hello_reply<W: Write>(w: &mut W, accept: bool, ours: &Hello) -> io::Result<()> {
    let mut b = vec![if accept { 0 } else { 1 }];
    put_version(&mut b, ours)?;
    w.write_all(&b)?;
    w.flush()
}

/// Read the reply to a hello sent on `channel`.
pub fn read_hello_reply<R: Read>(r: &mut R, channel: Channel) -> io::Result<HelloReply> {
    read_hello_answer(r, channel).map(|(reply, _)| reply)
}

/// [`read_hello_reply`], with the daemon's hello the reply carries, accepted or not.
pub fn read_hello_answer<R: Read>(r: &mut R, channel: Channel) -> io::Result<(HelloReply, Hello)> {
    let mut verdict = [0u8; 1];
    r.read_exact(&mut verdict)?;
    let theirs = read_version(r, channel)?;
    match verdict[0] {
        0 => Ok((HelloReply::Accept, theirs)),
        1 => Ok((HelloReply::Mismatch(theirs.clone()), theirs)),
        _ => Err(invalid("bad hello reply")),
    }
}

/// The client side: send this build's hello on `channel` ([`PROTOCOL_VERSION`] or
/// [`PEER_PROTOCOL`], [`crate::build()`]) and read the daemon's reply.
pub fn client_hello(s: &mut UnixStream, channel: Channel) -> io::Result<HelloReply> {
    write_hello(s, &Hello::ours(channel))?;
    read_hello_reply(s, channel)
}

/// The daemon side: read the client's hello and reply. `Some(theirs)` on a mismatch (the
/// caller closes the connection), `None` once accepted.
pub fn server_hello(s: &mut UnixStream) -> io::Result<Option<Hello>> {
    Ok(accept_hello(s)?.err())
}

/// [`server_hello`], with the accepted hello's channel: `Ok(channel)` once accepted,
/// `Err(theirs)` on a mismatch.
pub fn accept_hello(s: &mut UnixStream) -> io::Result<Result<Channel, Hello>> {
    accept_hello_as(s, None)
}

/// [`accept_hello`], claiming `local` as the [`Channel::Local`] protocol if given (a test
/// daemon standing in for an older or newer one).
pub fn accept_hello_as(
    s: &mut UnixStream,
    local: Option<u32>,
) -> io::Result<Result<Channel, Hello>> {
    accept_hello_claiming(s, local, None, None)
}

/// [`accept_hello_as`], also claiming `peer` as the [`Channel::Peer`] protocol and `time` as
/// the build time if given (a test peer standing in for an older or newer one).
pub fn accept_hello_claiming(
    s: &mut UnixStream,
    local: Option<u32>,
    peer: Option<u32>,
    time: Option<u64>,
) -> io::Result<Result<Channel, Hello>> {
    let theirs = read_hello(s)?;
    let mut ours = Hello::ours(theirs.channel);
    match (theirs.channel, local, peer) {
        (Channel::Local, Some(v), _) | (Channel::Peer, _, Some(v)) => ours.protocol = v,
        _ => {}
    }
    if let Some(t) = time {
        ours.time = t;
        // Another build than this one, whose identity it can't have.
        ours.build = format!("built-{t}");
    }
    let accept = theirs.fits(&ours);
    write_hello_reply(s, accept, &ours)?;
    Ok(if accept {
        Ok(theirs.channel)
    } else {
        Err(theirs)
    })
}

/// A daemon whose protocol differs from ours answered the hello. Carried inside
/// the `io::Error` that [`control`] returns; see `cli::version_mismatch`.
#[derive(Debug)]
pub struct VersionMismatch {
    /// The daemon's hello.
    pub daemon: Hello,
}

impl std::fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "daemon {} differs from this mmrc {}",
            self.daemon,
            Hello::ours(Channel::Local)
        )
    }
}

impl std::error::Error for VersionMismatch {}

/// How the running daemon was started (`status` reports it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartedBy {
    Launchd,
    Systemd,
    Autostart,
    Foreground,
    InProcess,
    /// The service's Task Scheduler task (Windows).
    TaskScheduler,
}

/// A configured peer as `status` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub host: String,
    /// `connected`, or what keeps the peer from being used (with its fix).
    pub state: String,
    /// The peer's node id (hex).
    pub node: Option<String>,
    pub build: Option<String>,
    pub cores: u32,
    /// The slots the peer lends to others: total and lent now. Its own compiles are in
    /// neither: they take of `slots_free`.
    pub slots_total: u32,
    pub slots_in_use: u32,
    /// The compiles of others it could start now.
    #[serde(default)]
    pub slots_free: u32,
    /// Its own compiles that wait for a slot there.
    #[serde(default)]
    pub own_waiting: u32,
    /// Milliseconds since the peer's last `Load`.
    pub load_age_ms: Option<u64>,
    /// `ready`, `checking`, `syncing`, or the reason with its fix.
    pub toolchain: String,
    /// What of this machine's compiles the peer takes by its host, and what stays here and
    /// why, with the fix ([`crate::remote::crossing::crossing_text`]); empty until connected.
    #[serde(default)]
    pub crossing: String,
    /// The toolchain is this machine's own, which no peer can install: set with
    /// `toolchain`'s `local only: ...`.
    #[serde(default)]
    pub local_only: Option<crate::toolchain::LocalOnly>,
    /// The peer's toolchains with their origins.
    pub toolchains: Vec<String>,
    /// The targets the peer compiles this machine's units that link nothing for, with a
    /// toolchain of the same tools on its own host (sorted).
    pub targets: Vec<String>,
    /// `same`, or `local: <local cc> vs <peer cc>`.
    pub linking: String,
    /// Our jobs running there now.
    pub running: u32,
    pub compiles: u64,
    pub fallbacks: u64,
    /// Bytes the sessions to the peer moved on the wire.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Plaintext bytes of the blobs those sessions moved.
    #[serde(default)]
    pub plain_sent: u64,
    #[serde(default)]
    pub plain_received: u64,
    /// The zstd level (0: raw) the last job asked the peer to send at.
    #[serde(default)]
    pub level: Option<u8>,
    // Doctor's per-peer report.
    /// The link: `up (<address>)`, `starting`, `down: <why>`, or `none`.
    pub connection: String,
    /// The control session: `welcome: ...`, `refused: <the peer's refusal>`, or why there is
    /// none.
    pub session: String,
    /// The developer dir the peer links under (macOS), if it has one.
    pub developer_dir: Option<String>,
    /// Control sessions to the peer lost so far (not counting stops).
    pub session_losses: u64,
    /// The control session's effective `peer_stale`: the floor, or 6 × the p99 of its
    /// `Load` jitter if that is more. Milliseconds.
    pub peer_stale_ms: u64,
    /// The peer takes part in pre-key ownership: its session is up, or went down less than
    /// `member_grace` ago.
    pub member: bool,
    /// The peer's mmrc against this one's, while a refusal at the hello (another protocol or
    /// wire) is why it has no session (`None` otherwise): an older peer may be upgraded from
    /// here, a newer one never.
    pub refused: Option<Age>,
    /// What a job there costs, learned from the jobs it ran.
    pub costs: PeerCosts,
    /// The link its control session (and so new jobs) went over, while it is up: `direct`,
    /// `local`, `vpn` or `routed`.
    pub link: Option<String>,
    /// The VPN that link is over, by name where known, and for Tailscale whether it relays
    /// (`Tailscale, relayed by DERP`, `ZeroTier`, `vpn`), while it is up over a VPN.
    #[serde(default)]
    pub vpn: Option<String>,
    /// How long a round trip to it takes now, µs, while it is up.
    #[serde(default)]
    pub rtt_us: Option<u64>,
    /// The ways to it measured so far.
    #[serde(default)]
    pub paths: Vec<PathStatus>,
}

/// One way to a peer as `status` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathStatus {
    /// The peer's address.
    pub at: String,
    /// `cable`, `wired`, `Wi-Fi`, `vpn`, `vpn (Tailscale peer relay)`, `vpn (Tailscale DERP)`
    /// or `routed`.
    pub kind: String,
    /// The p90 round trip, µs, once measured.
    pub rtt_p90_us: Option<u64>,
    /// Bytes retransmitted per million sent.
    pub loss_ppm: u32,
    /// Wire bytes per second it is taken to carry.
    pub bandwidth: u64,
    /// Why it is passed over, if it is.
    pub degraded: Option<String>,
    /// The control session is on it.
    pub active: bool,
}

/// One mmrc against another ([`Hello::newer_than`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Age {
    Older,
    Newer,
    /// Neither is newer: the same protocol and build time, another wire.
    Same,
}

/// A peer's learned job costs ([`crate::remote::estimate::PeerModel`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCosts {
    /// The fixed cost per job, milliseconds.
    pub fixed_ms: Option<u64>,
    /// The bandwidth a job's bytes moved at, bytes per second.
    pub bandwidth: Option<u64>,
    /// Its compile time over this machine's, thousandths (1000: the same).
    pub speed_permille: Option<u64>,
}

/// A control query (the CLI's `status`, `stats`, `stop`, `clean`, and reloads).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Control {
    Status,
    Stats,
    /// Stop the daemon; answered with `Done` first.
    Shutdown,
    /// `mmrc clean` emptied stores behind the daemon's back: walk them again.
    Recount,
    /// Re-read the config file and put it in force.
    Reload,
    /// Liveness: answered `Pong` at once, by a thread of its own.
    Ping,
    /// The farm monitor: the view, a machine's details, an action (`mmrc top`, `farm`).
    Farm(crate::farm::FarmControl),
    /// Placement rules (`mmrc send`, the menu bar item).
    Placement(crate::placement::control::PlacementControl),
    /// The machines a cargo command may run on.
    Machines,
    /// The idle machine a cargo command runs on while this one is busy.
    Room(crate::offload::Wish),
    /// The command `Room` named this machine for runs here after all.
    Unroom(String),
}

/// The daemon's answer to a [`Control`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ControlReply {
    Status(Box<Status>),
    Stats(Box<StatsSnapshot>),
    /// `Shutdown` and `Recount` are done.
    Done,
    /// The config was reloaded (`None`), or the file could not be used (its error) and the
    /// config in force is unchanged.
    Reloaded(Option<String>),
    /// The answer to `Ping`.
    Pong,
    /// The config was reloaded, but these keys changed and are read only at daemon start:
    /// they take effect at the next restart.
    ReloadedLater(Vec<String>),
    /// The answer to `Control::Farm`.
    Farm(crate::farm::FarmControlReply),
    /// The answer to `Control::Placement`.
    Placement(crate::placement::control::PlacementReply),
    /// The answer to `Control::Machines`.
    Machines(Vec<crate::platforms::Machine>),
    /// The answer to `Control::Room`; `None`: the command runs here.
    Room(Option<String>),
}

/// The running daemon, as `mmrc status` shows it (`--json`: these names).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub build: String,
    /// The daemon's [`PROTOCOL_VERSION`].
    pub protocol: u32,
    pub started_by: StartedBy,
    pub config_file: PathBuf,
    /// Why the config file could not be used (the daemon runs on the last good config).
    pub config_error: Option<String>,
    /// What the config gives this machine, whatever runs.
    pub slots_total: u32,
    pub slots_in_use: u32,
    /// Compiles queued for a slot.
    pub waiting: u32,
    pub flights: Vec<FlightStatus>,
    pub stores: Vec<StoreStatus>,
    /// Bytes in all open stores (their running totals).
    pub store_bytes: u64,
    /// Bytes in the target-dir pools as last measured; `None` until the daemon has measured
    /// them (it never walks them to answer).
    pub pool_bytes: Option<u64>,
    pub peers: Vec<PeerStatus>,
    /// The queued compiles in admission order.
    pub queue: Vec<QueuedStatus>,
    /// Slots are held until their rustc exits. False if the daemon has no process watcher:
    /// a slot then ends with its wrapper.
    pub slots_follow_rustc: bool,
    /// Swap in use and in all, bytes: shown, never an admission verdict.
    pub swap_used: u64,
    pub swap_total: u64,
    /// `"<configured> vs <this daemon's binary>"` when cargo's `build.rustc-wrapper` (in the
    /// daemon's `CARGO_HOME`) names another binary than the one running.
    pub wrapper_drift: Option<String>,
    /// Started by its service (launchd's `dev.mmrc.daemon`, systemd's socket unit), not on
    /// demand, by hand, or in a test.
    pub started_by_service: bool,
    /// What the daemon did on its own lately (reclaimed dirs, evictions),
    /// oldest first.
    pub maintenance: Vec<MaintenanceEvent>,
    /// Mount points of recent target dirs on a device with no store: restores there are plain
    /// copies.
    pub plain_copy_mounts: Vec<PathBuf>,
    /// The last rustc flag mmrc did not know (passed through uncached).
    pub last_unknown_flag: Option<String>,
    /// The builds with requests in the daemon now (`status --here` picks this checkout's).
    pub builds: Vec<BuildStatus>,
    /// The store's budget, free space and the week's tidying.
    pub storage: StorageStatus,
    /// Slots held by a rustc stopped for `stopped_for` (Ctrl-Z): apart from `slots_in_use`,
    /// their tokens back in the pool.
    pub slots_stopped: u32,
    /// Those of `slots_in_use` that compiles outside mmrc take.
    #[serde(default)]
    pub slots_outside: u32,
    /// Why the machine-wide jobserver is off (`None`: on): each rustc then gets its cargo's
    /// jobserver, so concurrent builds' codegen threads are not bounded together.
    pub jobserver_off: Option<String>,
    /// The liveness thread could not be started (the next compile tries again): meanwhile a
    /// stopped rustc keeps its slot and a stalled flight leader is not demoted.
    pub liveness_off: bool,
    /// This machine's placement when not the default (`local 0, send to office-mac`), with
    /// any `send_to` name that is no peer.
    #[serde(default)]
    pub placement: Option<String>,
    /// What keeps this machine apart from its farm: a farm port that could not be opened
    /// (`farm_port`), a farm that could not be read from the state dir (`farm_unreadable`).
    #[serde(default)]
    pub farm_problems: Vec<crate::farm::Problem>,
    /// What it says about the mmrc machines nearby: questions, hints, joins to acknowledge.
    #[serde(default)]
    pub farm_notes: Vec<FarmNote>,
    /// The VPNs this machine is on: `Tailscale (utun4: 100.80.1.2)`, `vpn (wg0: 10.8.0.2)`.
    #[serde(default)]
    pub vpns: Vec<String>,
    /// The placement rules in force, the units waiting for a chosen machine, and what the
    /// menu needs to offer rules.
    #[serde(default)]
    pub rules: crate::placement::live::Report,
    /// Crates whose outputs hold their checkout's or target dir's path, newest first: their
    /// compiles (and every dependent's) are shared with no other checkout or target dir.
    #[serde(default)]
    pub bound_crates: Vec<BoundCrate>,
    /// How far off placement's estimates were lately, each kind measured so far.
    #[serde(default)]
    pub estimates: Vec<Accuracy>,
    /// Build-script runs restored from the store and run, since the daemon started.
    #[serde(default)]
    pub build_scripts: ScriptCounts,
    /// Target dirs that builds of more than one checkout used lately, with those checkouts.
    #[serde(default)]
    pub shared_targets: Vec<(PathBuf, Vec<PathBuf>)>,
    /// What this machine counted on each of the last days with any work (requests, cache hits,
    /// time saved), oldest first ([`crate::daemon::daily`]).
    #[serde(default)]
    pub days: Vec<crate::daemon::daily::Counts>,
}

/// Build-script runs as `status` counts them ([`crate::daemon::scripts`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptCounts {
    /// Runs restored from this machine's store.
    pub hits: u64,
    /// Runs restored from a peer's store.
    pub remote_hits: u64,
    /// Runs of registry and git packages that found nothing stored and ran.
    pub misses: u64,
    /// Runs stored as verified, served from then on.
    pub verified: u64,
}

/// A crate whose compiled outputs hold its checkout's or target dir's path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundCrate {
    /// Its crate name.
    pub krate: String,
    /// Its package dir.
    pub package: PathBuf,
    /// Where its source first names such a path, if found: `<file>:<line>: <code>`, the file
    /// relative to the package dir.
    pub cause: Option<String>,
}

/// How far off one kind of placement's estimates were lately ([`crate::daemon::tune`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Accuracy {
    /// `compile`, `wait`, `link` or `peer`.
    pub estimate: String,
    /// Units measured.
    pub samples: u64,
    /// How far off its corrected estimates were lately, %.
    pub off_percent: u32,
    /// The correction it is scaled by now.
    pub factor: f64,
}

/// `compile within 1.1x (n 31), wait within 1.4x (scaled by 0.8, n 9)`: how far off each kind
/// of estimate was lately, either way, with its count and what corrects it; `None` before any
/// was measured.
pub fn accuracy_line(all: &[Accuracy]) -> Option<String> {
    let each: Vec<String> = (all.iter())
        .map(|a| {
            let off = 1.0 + f64::from(a.off_percent) / 100.0;
            let off = match off {
                x if x >= 100.0 => "over 100x".to_string(),
                x if x >= 10.0 => format!("within {x:.0}x"),
                x => format!("within {x:.1}x"),
            };
            let most = crate::daemon::tune::FACTOR_MAX;
            let limit = match a.factor {
                f if f <= 1.0 / most => ", its limit: still too high",
                f if f >= most => ", its limit: still too low",
                _ => "",
            };
            let scaled = if a.factor == 1.0 {
                String::new()
            } else {
                format!("scaled by {}{limit}, ", a.factor)
            };
            format!("{} {off} ({scaled}n {})", a.estimate, a.samples)
        })
        .collect();
    (!each.is_empty()).then(|| each.join(", "))
}

/// One build (a cargo and its target dir) with requests in the daemon now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildStatus {
    /// Its checkout (the workspace rustc runs in), else the target dir's parent.
    pub dir: PathBuf,
    pub target_dir: PathBuf,
    /// Crates compiling (or restoring) now.
    pub running: Vec<String>,
    /// Crates queued for a slot.
    pub queued: Vec<String>,
    /// Crates following an identical compile, with the leader's checkout.
    pub following: Vec<(String, PathBuf)>,
    /// Crates compiling on a peer, with the peer.
    pub remote: Vec<(String, String)>,
    /// The longest any of its requests has waited so far, in seconds.
    pub oldest_wait_secs: u32,
    /// Queued crates with why each was not sent to a peer.
    #[serde(default)]
    pub kept: Vec<(String, String)>,
    /// Crates a placement rule or `local_compiles` keeps off this machine, with the machines
    /// they wait for.
    #[serde(default)]
    pub waiting: Vec<(String, String)>,
    /// Its cargo command as `mmrc top` shows it (`test -p core --lib`); empty: not known.
    #[serde(default)]
    pub command: String,
    /// Units done so far.
    #[serde(default)]
    pub done: u32,
    /// How far it is, in percent, when its last runs say ([`crate::farm::progress`]).
    #[serde(default)]
    pub percent: Option<u8>,
    /// How long its cargo has been at it (0: not known).
    #[serde(default)]
    pub elapsed_ms: u64,
}

/// A note about the mmrc machines nearby: a question for an admin, a hint, a join to
/// acknowledge. Its text ([`std::fmt::Display`]) is what `status` and `doctor` print.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FarmNote {
    /// `machines` mmrc machines of no farm this one knows are on network `id` (`label`: its
    /// interface and gateway), which no admin has called private or not.
    NewNetwork {
        id: String,
        label: String,
        machines: usize,
    },
    /// `machines` mmrc machines of another farm are nearby, and this machine's farm has no
    /// other.
    OtherFarm { machines: usize },
    /// A machine joined over private network `network`, and no admin has acknowledged it.
    /// `member`: its fingerprint, which commands name it by (a machine chooses its own name);
    /// `label`: its name with the fingerprint in brackets, or the fingerprint alone.
    PrivateJoin {
        member: String,
        label: String,
        network: String,
    },
}

impl std::fmt::Display for FarmNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = |n: usize| if n == 1 { "" } else { "s" };
        match self {
            FarmNote::NewNetwork {
                label, machines, ..
            } => write!(
                f,
                "network {label}: {machines} mmrc machine{} here. Is it private? Use mmrc farm network \
                 private|not-private",
                s(*machines)
            ),
            FarmNote::OtherFarm { machines } => write!(
                f,
                "{machines} mmrc machine{} of another farm nearby: to join that farm, run mmrc \
                 farm join",
                s(*machines)
            ),
            FarmNote::PrivateJoin {
                member,
                label,
                network,
            } => write!(
                f,
                "{label} joined on network {network} (private network): mmrc farm ack to \
                 accept, mmrc farm remove {member} to remove"
            ),
        }
    }
}

/// Storage as `status` shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Bytes in all open stores.
    pub cache_bytes: u64,
    /// A store of these is still being counted (after a start): there is more than that.
    #[serde(default)]
    pub cache_counting: bool,
    /// What those stores may hold: their budgets, and the bytes they share with target dirs.
    pub cache_budget: u64,
    /// The budget is sized from the disk (`cache_size_gb` unset).
    pub auto: bool,
    /// Free bytes on the default store's volume, if they could be read.
    pub free_bytes: Option<u64>,
    /// What was tidied over the last week: bytes, target dirs reclaimed, units pruned.
    pub week_bytes: u64,
    pub week_dirs: u64,
    pub week_units: u64,
    /// The config's `tidy`.
    pub tidy: bool,
    /// Tidy passes in a row that ended with a volume short of `janitor_free`.
    pub short_passes: u32,
    /// The configured storage folder (`storage`), if any.
    pub folder: Option<PathBuf>,
    /// That folder is missing (its drive unplugged): compiles run uncached until it is back.
    pub folder_missing: bool,
    /// The drive of the storage folder (of the default store without one) hangs: it has not
    /// answered for this long, and compiles run uncached until it does.
    pub drive_hung_secs: Option<u64>,
    /// Bytes restores copied over the last week where a clone was not possible (a target dir
    /// on another drive than its store).
    pub copied_week_bytes: u64,
    /// The store is encrypted on disk (`encrypt_cache`).
    pub encrypt: bool,
    /// Stores are being converted to the switch in the background: sealed while it is on,
    /// opened while it is off.
    pub converting: bool,
    /// Why the cache key can't be had, while it is wanted (the switch on, or sealed files
    /// left): sealed entries miss, and nothing new is cached while the switch is on.
    pub key_problem: Option<String>,
    /// The storage folder's parts and budget, as the last budget pass left them (the store's
    /// bytes as of now); `None` without a folder, or before the first pass.
    #[serde(default)]
    pub usage: Option<FolderUsage>,
    /// A drive builds write to runs low, and fewer compiles run there at once for it
    /// ([`crate::daemon::room`]).
    #[serde(default)]
    pub drive_low: Option<String>,
}

/// The storage folder's parts and their one budget
/// ([`crate::daemon::budget`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderUsage {
    /// The budget of the store, pools and build dirs together.
    pub budget: u64,
    /// Sized from the drive.
    pub auto: bool,
    /// The most of its drive the budget may take, in percent (`storage_share`); 0 when it is
    /// not sized from the drive.
    #[serde(default)]
    pub share: u64,
    /// The drive's bytes (0: not known).
    #[serde(default)]
    pub drive: u64,
    /// Bytes in the folder's stores.
    pub store: u64,
    /// The cap the budget holds the store to (`None`: its own).
    pub store_cap: Option<u64>,
    /// Bytes in the target-dir pools.
    pub pools: u64,
    /// Bytes in the build dirs.
    pub build: u64,
    /// Build dirs and pool slots.
    pub workspaces: u64,
    /// Bytes in the target dirs elsewhere on the folder's drive, and how many those are.
    #[serde(default)]
    pub outside: u64,
    #[serde(default)]
    pub outside_dirs: u64,
    /// When the pools and build dirs were measured, in milliseconds since the epoch.
    pub measured_unix_ms: u64,
}

impl FolderUsage {
    /// The bytes of the parts together.
    pub fn total(&self) -> u64 {
        self.store + self.pools + self.build + self.outside
    }

    /// The bytes of the parts once the store is down to the cap the budget holds it to.
    pub fn held(&self) -> u64 {
        let store = self.store_cap.map_or(self.store, |c| self.store.min(c));
        store + self.pools + self.build + self.outside
    }

    /// How the budget is sized: `70% of drive`; `70% of drive, 15% kept free` when keeping
    /// the drive's free share holds it under that; `set` when it is not sized from the drive.
    pub fn sizing(&self) -> String {
        if !self.auto || self.share == 0 {
            return "set".into();
        }
        let share = format!("{}% of drive", self.share);
        if self.kept_free() {
            format!(
                "{share}, {}% kept free",
                crate::daemon::budget::RESERVE_PERCENT
            )
        } else {
            share
        }
    }

    /// Whether the budget, sized from the drive, is under its share of it: keeping the drive's
    /// free share holds it there.
    pub fn kept_free(&self) -> bool {
        self.auto && self.share > 0 && self.drive > 0 && self.budget < self.drive / 100 * self.share
    }

    /// In a line: `412/466 GiB (50% of drive): store 94 GiB (held to 40 GiB), pools 91 GiB, build
    /// 227 GiB in 44 workspaces`, and `, 60 GiB in 12 target dirs elsewhere` if there are any.
    pub fn line(&self) -> String {
        let gb = |b: u64| b >> 30;
        let outside = match self.outside_dirs {
            0 => String::new(),
            1 => format!(", {} GiB in 1 target dir elsewhere", gb(self.outside)),
            n => format!(", {} GiB in {n} target dirs elsewhere", gb(self.outside)),
        };
        let held = self
            .store_cap
            .map_or(String::new(), |c| format!(" (held to {} GiB)", gb(c)));
        format!(
            "{}/{} GiB ({}): store {} GiB{held}, pools {} GiB, build {} GiB in {} \
             workspaces{outside}",
            gb(self.total()),
            gb(self.budget),
            self.sizing(),
            gb(self.store),
            gb(self.pools),
            gb(self.build),
            self.workspaces
        )
    }
}

/// Something the daemon did on its own (`status`, `doctor`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceEvent {
    /// When, in milliseconds since the epoch.
    pub unix_ms: u64,
    /// What, in a line: `reclaimed <dir> (...)`.
    pub what: String,
}

/// A compile queued for a slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedStatus {
    /// Its crate.
    pub krate: String,
    /// `waiting on memory`, or `queued k of n`.
    pub state: String,
}

/// A compile in flight.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightStatus {
    /// The unit's key (hex).
    pub key: String,
    pub followers: u32,
}

/// An open store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStatus {
    pub root: PathBuf,
    /// Its running total.
    pub bytes: u64,
    pub cap: u64,
}

/// An error if another user listens on `s`, just connected to `socket`: neither `me` nor root
/// (launchd holds a service's socket). In a dir other users can write, one of them can listen
/// there first, and would be sent this user's environment and answer its compiles.
pub(crate) fn own_listener(s: &UnixStream, socket: &Path, me: crate::sys::Uid) -> io::Result<()> {
    match crate::daemon::server::foreign_peer(s, me) {
        None => Ok(()),
        Some(uid) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "uid {uid} listens on {}, not this user: not used",
                socket.display()
            ),
        )),
    }
}

/// A client for every control caller (CLI, tests): connect to the daemon at `socket`, say the
/// local hello, send `c` and read one reply, each step within `timeout`. A daemon of another
/// protocol is an error carrying [`VersionMismatch`].
pub fn control(socket: &Path, c: Control, timeout: Duration) -> io::Result<ControlReply> {
    let mut s = UnixStream::connect(socket)?;
    own_listener(&s, socket, crate::sys::euid())?;
    s.set_read_timeout(Some(timeout))
        .and_then(|()| s.set_write_timeout(Some(timeout)))
        .map_err(closed_meanwhile)?;
    if let HelloReply::Mismatch(daemon) = client_hello(&mut s, Channel::Local)? {
        return Err(io::Error::other(VersionMismatch { daemon }));
    }
    write_frame(&mut s, &ClientMsg::Control(c))?;
    match read_frame::<_, ServerMsg>(&mut s)? {
        ServerMsg::Control(r) => Ok(r),
        ServerMsg::Busy(why) => Err(io::Error::other(why)),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected reply {other:?}"),
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub tools: Vec<String>,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    /// The wrapper's parent, its cargo (`getppid()`): requests are queued per build, and a
    /// cargo that dies takes its queued requests and running rustc with it.
    /// Believed only if it is the connecting process's parent.
    pub cargo_pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    Request(Request),
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// rustc is done: its exit code (128 + n if signal n killed it) and its peak RSS in bytes
    /// (`wait4`'s rusage).
    Exit {
        code: i32,
        max_rss: u64,
    },
    Control(Control),
    /// The first frame of a peer daemon's connection.
    Peer(crate::remote::proto::PeerHello),
    /// rustc runs as `pid` (sent right after it is spawned): its slot is held until that pid
    /// exits. Believed only for the connecting process itself or its child;
    /// answered `Watching`. `threaded`: compiling again may give other metadata
    /// ([`crate::dev::several_threads`]).
    Started {
        pid: u32,
        threaded: bool,
    },
    /// Admit work that is not a compile: a build script, a test binary or rustdoc.
    /// Answered `Queued` (and heartbeats), then `Admitted`.
    Admit(AdmitRequest),
    /// Look a build script's run up in the store: answered `ScriptHit` (its `OUT_DIR` restored)
    /// or `ScriptMiss`.
    ScriptLookup {
        run: ScriptRun,
        /// Asked before, and the run still waits (for a slot, or for others of the same
        /// script): this machine's store alone is looked at, and nothing is counted but a hit.
        again: bool,
    },
    /// A build script ran and exited 0, having printed `stdout` in `ms` milliseconds; `fresh`:
    /// its `OUT_DIR` was empty when it started. Answered `IngestAck` once it is stored or
    /// refused.
    ScriptStore {
        run: ScriptRun,
        stdout: Vec<u8>,
        ms: u64,
        fresh: bool,
    },
    /// Run a cargo command on another machine of the farm. Answered `Remote` once it runs there,
    /// then its `Stdout` and `Stderr`, then `RunEnd`.
    Run(Box<crate::remote::run::RunRequest>),
    /// What that command reads on its stdin (after `Remote`); empty: its end.
    Stdin(Vec<u8>),
}

/// A build script's run as cargo starts it ([`ClientMsg::ScriptLookup`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRun {
    /// The real build script binary.
    pub script: String,
    /// The directory cargo runs it in (its package's).
    pub cwd: String,
    /// Its environment.
    pub env: Vec<(String, String)>,
}

/// What [`ClientMsg::Admit`] asks for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmitRequest {
    pub kind: AdmitKind,
    /// The client's parent, its cargo (`getppid()`): believed as for [`Request::cargo_pid`].
    pub cargo_pid: u32,
    /// The build's target dir, if known: the work is queued with that build (fair queuing).
    pub target_dir: Option<PathBuf>,
    /// What runs, for `status`: the crate, or the binary's name.
    pub krate: String,
    /// The process that does the work (the client itself, which then `exec`s it): the slot
    /// is held until it exits. Believed as for [`ClientMsg::Started`].
    pub pid: u32,
    /// The grant the client runs under (`MMRC_GRANT`: admitted work running more admitted
    /// work), if any. A live one admits this without core tokens.
    pub grant: Option<u64>,
    /// The process between the client and `cargo_pid`, when there is one: a build script's
    /// trampoline on Windows, which runs the client as its child. Then `cargo_pid` is believed
    /// only as this process's parent, and this one only as the client's.
    pub via: Option<u32>,
}

/// Work admitted with [`ClientMsg::Admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdmitKind {
    /// A build script's run, with the cc, make and cmake it starts.
    BuildScript,
    /// A test or bench binary (`cargo test`, `cargo bench`).
    Test,
    /// rustdoc (`cargo doc`).
    Rustdoc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Queued,
    /// The wrapper runs rustc itself (storing the result if `cache`). `jobserver` is the
    /// machine-wide jobserver (`fifo:<path>`) to point rustc at instead of cargo's. Also sent
    /// after `Follow`: to a follower re-elected leader (`cache: true`) or rerunning (`cache:
    /// false`); the artifact lines it relayed already are not printed again.
    RunLocal {
        cache: bool,
        jobserver: Option<String>,
    },
    Hit,
    Follow,
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    Done {
        code: i32,
    },
    IngestAck,
    Busy(String),
    Control(ControlReply),
    // Liveness signal, sent every 4 s while a wrapper waits (queued, following, restoring).
    Heartbeat,
    /// The daemon will not answer this request.
    GiveUp(GiveUpReason),
    /// The answer to `Admit`: the work may run with `tokens` (≥ 1) of the machine's tokens,
    /// held until its pid exits, and a test binary with `threads` (≥ `tokens`) test threads. `jobserver` is the machine-wide jobserver (`fifo:<path>`) the
    /// first token came from, if the daemon has one. `grant` names the grant for the work's
    /// environment (`MMRC_GRANT`): compiles under it are admitted without core tokens.
    /// `watching`: the daemon follows the pid and holds the tokens until it
    /// exits, so the client may `exec`; otherwise the client stays the work's parent and the
    /// tokens end with its connection. `lent`: `jobserver` is the work's own loan, holding its
    /// `tokens − 1` extra tokens, to which the daemon lends more while the machine has them free
    /// and from which it takes idle ones back while compiles wait.
    Admitted {
        tokens: u32,
        threads: u32,
        jobserver: Option<String>,
        grant: u64,
        watching: bool,
        lent: bool,
    },
    /// The answer to every `Started`: whether the daemon follows that pid, holding the slot
    /// until it exits (and stopping it if its cargo dies). If not, the wrapper stays rustc's
    /// parent and runs it in the wrapper's own process group.
    Watching(bool),
    /// The unit compiles on peer `host`: the wrapper relays as for `Follow`, and
    /// takes `RunLocal` if the peer fails (keeping the artifact lines it printed).
    Remote {
        host: String,
    },
    /// The request is blocked: the wrapper prints it as one stderr line
    /// ([`crate::notice::render`]). Never stored, never part of the compile's output.
    Notice(crate::notice::Notice),
    /// As `RunLocal { cache: false }`, rustc run with `-C incremental=<dir>` added: a
    /// workspace unit the cache missed in the `cache-first` mode ([`crate::incremental`]).
    RunIncremental {
        dir: std::path::PathBuf,
        jobserver: Option<String>,
    },
    /// The answer to `ScriptLookup`: the run's `OUT_DIR` is restored; `stdout` is what the
    /// script printed.
    ScriptHit {
        stdout: Vec<u8>,
    },
    /// The answer to `ScriptLookup`: no stored run. `store`: send the run's `ScriptStore` when
    /// it exits 0. `wait`: enough others run the same script now for its result to be stored;
    /// ask again in a while instead of running it too.
    ScriptMiss {
        store: bool,
        wait: bool,
    },
    /// The command of a `Run` is over.
    RunEnd(crate::remote::run::RunEnd),
}

/// Why the daemon gave up on a request ([`ServerMsg::GiveUp`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GiveUpReason {
    /// The daemon is draining for a restart: resubmit to the next one.
    Restarting,
    /// The request's handler made no progress for `stall`.
    Stalled,
    /// No thread could be started for the connection.
    Overloaded,
    /// The wrapper's cargo exited: its queued requests are dropped. A wrapper
    /// whose parent is indeed gone exits; one whose parent lives resubmits.
    CargoGone,
    /// Queued longer than the safety net (10 min): run through the fallback
    /// cap.
    QueueTimeout,
}

/// A postcard output that is a `Vec` holding whatever it started with, then the body.
struct Framed(Vec<u8>);

impl postcard::ser_flavors::Flavor for Framed {
    type Output = Vec<u8>;

    fn try_push(&mut self, b: u8) -> postcard::Result<()> {
        self.0.push(b);
        Ok(())
    }

    fn try_extend(&mut self, b: &[u8]) -> postcard::Result<()> {
        self.0.extend_from_slice(b);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Vec<u8>> {
        Ok(self.0)
    }
}

/// Write one frame: u32 big-endian length followed by the postcard body.
pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> io::Result<()> {
    let mut out =
        postcard::serialize_with_flavor(msg, Framed(vec![0u8; 4])).map_err(io::Error::other)?;
    let len = out.len() - 4;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    out[..4].copy_from_slice(&(len as u32).to_be_bytes());
    w.write_all(&out)?;
    w.flush()
}

/// Read one frame written by [`write_frame`]. Bodies over 256 MiB are rejected.
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> io::Result<T> {
    read_frame_within(r, MAX_FRAME)
}

/// [`read_frame`], rejecting a body over `max` bytes by its length alone.
pub fn read_frame_within<R: Read, T: DeserializeOwned>(r: &mut R, max: usize) -> io::Result<T> {
    let body = read_body(r, max)?;
    let (msg, rest) = postcard::take_from_bytes(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    whole(rest)?;
    Ok(msg)
}

/// [`read_frame_within`], also rejecting a frame whose value would take more than `decoded`
/// bytes of memory ([`crate::bounded`]): for frames from other machines.
pub fn read_frame_bounded<R: Read, T: DeserializeOwned>(
    r: &mut R,
    max: usize,
    decoded: usize,
) -> io::Result<T> {
    let body = read_body(r, max)?;
    let (msg, rest) = crate::bounded::take_from_bytes(&body, decoded)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    whole(rest)?;
    Ok(msg)
}

/// Nothing after a frame's value.
fn whole(rest: &[u8]) -> io::Result<()> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "trailing bytes in frame",
        ))
    }
}

/// A frame's body, at most `max` bytes (and [`MAX_FRAME`]).
fn read_body<R: Read>(r: &mut R, max: usize) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max.min(MAX_FRAME) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    // Grown as the bytes arrive, so a length alone allocates little; read into the spare
    // capacity, never zero-filled first.
    let mut body: Vec<u8> = Vec::new();
    while body.len() < len {
        let at = body.len();
        let next = len.min(at.max(FRAME_STEP / 2) * 2);
        body.reserve_exact(next - at);
        let got = r.by_ref().take((next - at) as u64).read_to_end(&mut body)?;
        if got < next - at {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(body)
}

/// Recognise a rustc `--json=artifacts` line: `{"artifact":"<path>","emit":"<kind>"}`.
pub fn is_artifact_line(line: &[u8]) -> Option<(PathBuf, String)> {
    #[derive(Deserialize)]
    struct Art {
        artifact: String,
        emit: String,
    }
    let a: Art = serde_json::from_slice(line.trim_ascii()).ok()?;
    Some((PathBuf::from(a.artifact), a.emit))
}

/// The error `e` of setting an option on a connected socket: macOS refuses that (`EINVAL`) once
/// the other end has closed, which is what it means here.
fn closed_meanwhile(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::InvalidInput {
        return io::Error::new(io::ErrorKind::ConnectionReset, "the other end closed");
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another end that closed before the connection was set up is a closed connection, on
    /// macOS too, which refuses its options.
    #[cfg(unix)]
    #[test]
    fn a_connection_closed_at_once_is_a_closed_one() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s");
        let l = crate::sys::net::UnixListener::bind(&p).unwrap();
        let s = UnixStream::connect(&p).unwrap();
        drop(l.accept().unwrap());
        let set = s.set_read_timeout(Some(Duration::from_secs(1)));
        if cfg!(target_os = "macos") {
            let e = closed_meanwhile(set.unwrap_err());
            assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        }
    }

    /// Each kind of estimate is given as a factor, with its own count and its correction, and
    /// one at its limit says which way it still errs.
    #[test]
    fn accuracy_reads_as_factors() {
        let of = |estimate: &str, samples, off_percent, factor| Accuracy {
            estimate: estimate.into(),
            samples,
            off_percent,
            factor,
        };
        assert_eq!(accuracy_line(&[]), None);
        assert_eq!(
            accuracy_line(&[
                of("compile", 38_667, 82, 0.7),
                of("wait", 34_021, 2872, 0.25),
                of("link", 12, 4, 1.0),
                of("peer", 9, 9999, 4.0),
            ])
            .unwrap(),
            "compile within 1.8x (scaled by 0.7, n 38667), wait within 30x (scaled by 0.25, its \
             limit: still too high, n 34021), link within 1.0x (n 12), peer over 100x (scaled by \
             4, its limit: still too low, n 9)"
        );
    }

    #[test]
    fn frame_roundtrip() {
        let msg = ClientMsg::Request(Request {
            tools: vec!["rustc".into()],
            args: vec!["--crate-name".into(), "x".into()],
            cwd: "/tmp".into(),
            env: vec![("A".into(), "b".into())],
            cargo_pid: 42,
        });
        let mut buf = vec![];
        write_frame(&mut buf, &msg).unwrap();
        write_frame(&mut buf, &ServerMsg::Done { code: 3 }).unwrap();
        let run = ServerMsg::RunLocal {
            cache: true,
            jobserver: Some("fifo:/x/jobserver.fifo".into()),
        };
        write_frame(&mut buf, &run).unwrap();
        let inc = ServerMsg::RunIncremental {
            dir: "/t/debug/incremental".into(),
            jobserver: None,
        };
        write_frame(&mut buf, &inc).unwrap();
        let mut r = &buf[..];
        assert_eq!(read_frame::<_, ClientMsg>(&mut r).unwrap(), msg);
        assert_eq!(
            read_frame::<_, ServerMsg>(&mut r).unwrap(),
            ServerMsg::Done { code: 3 }
        );
        assert_eq!(read_frame::<_, ServerMsg>(&mut r).unwrap(), run);
        assert_eq!(read_frame::<_, ServerMsg>(&mut r).unwrap(), inc);
    }

    /// A frame longer than one growth step arrives whole; one cut short is `UnexpectedEof`.
    #[test]
    fn long_and_cut_frames() {
        let big = vec![7u8; FRAME_STEP + 12345];
        let mut buf = vec![];
        write_frame(&mut buf, &big).unwrap();
        assert_eq!(read_frame::<_, Vec<u8>>(&mut &buf[..]).unwrap(), big);
        let cut = &buf[..buf.len() - 1];
        assert_eq!(
            read_frame::<_, Vec<u8>>(&mut &cut[..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    /// A peer's hello travels as the last `ClientMsg` variant, after every older variant, so their
    /// frames keep their tags.
    #[test]
    fn peer_hello_roundtrip() {
        use crate::remote::proto::{PeerHello, Purpose};
        let m = ClientMsg::Peer(PeerHello {
            metered: false,
            vpn: Default::default(),
            direct: Default::default(),
            version: "1.0.0".into(),
            node: [7; 16],
            purpose: Purpose::Job,
            port: 47811,
        });
        let mut b = vec![];
        write_frame(&mut b, &m).unwrap();
        assert_eq!(read_frame::<_, ClientMsg>(&mut &b[..]).unwrap(), m);
        let mut c = vec![];
        write_frame(&mut c, &ClientMsg::Control(Control::Status)).unwrap();
        assert_eq!(c[4], 4, "Control keeps its tag");
        assert_eq!(b[4], 5, "Peer keeps its tag");
    }

    /// `Started` and `Exit` keep their postcard tags; `Exit` carries the peak RSS.
    #[test]
    fn started_and_exit_carries_max_rss() {
        let mut b = vec![];
        let started = ClientMsg::Started {
            pid: 4242,
            threaded: true,
        };
        write_frame(&mut b, &started).unwrap();
        assert_eq!(b[4], 6, "Started comes last");
        assert_eq!(read_frame::<_, ClientMsg>(&mut &b[..]).unwrap(), started);
        let exit = ClientMsg::Exit {
            code: 137,
            max_rss: 1 << 30,
        };
        let mut e = vec![];
        write_frame(&mut e, &exit).unwrap();
        assert_eq!(e[4], 3, "Exit keeps its tag");
        assert_eq!(read_frame::<_, ClientMsg>(&mut &e[..]).unwrap(), exit);
    }

    /// `GiveUp` and the variants around it keep their postcard tags; its reasons
    /// round-trip.
    #[test]
    fn give_up_tags_and_roundtrips() {
        let tag = |m: &ServerMsg| {
            let mut b = vec![];
            write_frame(&mut b, m).unwrap();
            assert_eq!(read_frame::<_, ServerMsg>(&mut &b[..]).unwrap(), *m);
            b[4..].to_vec()
        };
        assert_eq!(tag(&ServerMsg::Heartbeat), [10], "Heartbeat keeps its tag");
        for (i, why) in [
            GiveUpReason::Restarting,
            GiveUpReason::Stalled,
            GiveUpReason::Overloaded,
            GiveUpReason::CargoGone,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(tag(&ServerMsg::GiveUp(why)), [11, i as u8]);
        }
        // `Remote` comes after `Admitted` (12) and `Watching` (13).
        let remote = tag(&ServerMsg::Remote {
            host: "peer.local".into(),
        });
        assert_eq!(remote[0], 14, "Remote keeps its tag");
    }

    /// `Admit` and `Admitted` keep their postcard tags; they round-trip.
    #[test]
    fn admit_tags_and_roundtrips() {
        let req = ClientMsg::Admit(AdmitRequest {
            kind: AdmitKind::Test,
            cargo_pid: 7,
            target_dir: Some("/t".into()),
            krate: "core_lib".into(),
            pid: 4242,
            grant: Some(9),
            via: Some(11),
        });
        let mut b = vec![];
        write_frame(&mut b, &req).unwrap();
        assert_eq!(b[4], 7, "Admit comes after Started");
        assert_eq!(read_frame::<_, ClientMsg>(&mut &b[..]).unwrap(), req);
        let ok = ServerMsg::Admitted {
            tokens: 2,
            threads: 9,
            jobserver: Some("fifo:/d/j".into()),
            grant: 3,
            watching: true,
            lent: false,
        };
        let mut b = vec![];
        write_frame(&mut b, &ok).unwrap();
        assert_eq!(b[4], 12, "Admitted comes after GiveUp");
        assert_eq!(read_frame::<_, ServerMsg>(&mut &b[..]).unwrap(), ok);
        let w = ServerMsg::Watching(false);
        let mut b = vec![];
        write_frame(&mut b, &w).unwrap();
        assert_eq!(b[4], 13, "Watching comes after Admitted");
        assert_eq!(
            postcard::to_stdvec(&GiveUpReason::QueueTimeout).unwrap(),
            [4],
            "QueueTimeout comes after CargoGone"
        );
        for (i, k) in [AdmitKind::BuildScript, AdmitKind::Test, AdmitKind::Rustdoc]
            .into_iter()
            .enumerate()
        {
            assert_eq!(postcard::to_stdvec(&k).unwrap(), [i as u8]);
        }
    }

    /// The byte hello: each channel's own protocol is accepted (builds are informational);
    /// any other protocol is answered with the daemon's own hello and reported to the caller.
    #[test]
    fn hello_roundtrip_and_mismatch() {
        use crate::sys::net::UnixStream;
        for (channel, protocol) in [
            (Channel::Local, PROTOCOL_VERSION),
            (Channel::Peer, crate::remote::proto::PEER_PROTOCOL),
        ] {
            // Wire format: magic, channel, u16 BE length, then u32 BE protocol, u16 BE build
            // length, build, u64 BE wire hash, u64 BE build time.
            let ours = Hello::ours(channel);
            assert_eq!(ours.protocol, protocol);
            assert_eq!(ours.build, crate::build());
            assert_eq!(ours.wire, crate::wire());
            assert_eq!(ours.time, crate::build_time());
            assert_ne!(ours.wire, 0);
            let mut b = vec![];
            write_hello(&mut b, &ours).unwrap();
            let n = crate::build().len();
            assert_eq!(&b[..4], b"MMRC");
            assert_eq!(b[4], channel as u8);
            assert_eq!(b[5..7], ((n + 22) as u16).to_be_bytes());
            assert_eq!(b[7..11], protocol.to_be_bytes());
            assert_eq!(b[11..13], (n as u16).to_be_bytes());
            assert_eq!(&b[13..13 + n], crate::build().as_bytes());
            assert_eq!(b[13 + n..21 + n], ours.wire.to_be_bytes());
            assert_eq!(b[21 + n..], ours.time.to_be_bytes());
            assert_eq!(read_hello(&mut &b[..]).unwrap(), ours);

            // Same protocol, another wire: refused, whatever the build time.
            let (mut c, mut d) = UnixStream::pair().unwrap();
            let rewired = Hello {
                wire: ours.wire ^ 1,
                build: "rewired".into(),
                ..ours.clone()
            };
            let server = std::thread::spawn(move || server_hello(&mut d).unwrap());
            write_hello(&mut c, &rewired).unwrap();
            assert_eq!(
                read_hello_reply(&mut c, channel).unwrap(),
                HelloReply::Mismatch(ours.clone())
            );
            assert_eq!(server.join().unwrap(), Some(rewired));

            // Same protocol, another build: accepted.
            let (mut c, mut d) = UnixStream::pair().unwrap();
            let theirs = Hello {
                build: "someone-else".into(),
                ..ours.clone()
            };
            let server = std::thread::spawn(move || server_hello(&mut d).unwrap());
            write_hello(&mut c, &theirs).unwrap();
            assert_eq!(
                read_hello_reply(&mut c, channel).unwrap(),
                HelloReply::Accept
            );
            assert_eq!(server.join().unwrap(), None);

            // `client_hello` sends ours and reads the reply.
            let (mut c, mut d) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || server_hello(&mut d).unwrap());
            assert_eq!(client_hello(&mut c, channel).unwrap(), HelloReply::Accept);
            assert_eq!(server.join().unwrap(), None);

            // Another protocol: refused with the daemon's hello, and the server learns theirs.
            let (mut c, mut d) = UnixStream::pair().unwrap();
            let newer = Hello {
                protocol: protocol + 1,
                build: "newer".into(),
                ..ours.clone()
            };
            let server = std::thread::spawn(move || server_hello(&mut d).unwrap());
            write_hello(&mut c, &newer).unwrap();
            assert_eq!(
                read_hello_reply(&mut c, channel).unwrap(),
                HelloReply::Mismatch(ours.clone())
            );
            assert_eq!(server.join().unwrap(), Some(newer));
        }
        // A refusal whose version ends after the build: wire hash and build time 0.
        let mut short = vec![1];
        short.extend_from_slice(&8u16.to_be_bytes());
        short.extend_from_slice(&7u32.to_be_bytes());
        short.extend_from_slice(&2u16.to_be_bytes());
        short.extend_from_slice(b"b7");
        assert_eq!(
            read_hello_reply(&mut &short[..], Channel::Peer).unwrap(),
            HelloReply::Mismatch(Hello {
                channel: Channel::Peer,
                protocol: 7,
                build: "b7".into(),
                wire: 0,
                time: 0,
            })
        );
        // Not a hello at all (a frame without one): an error, never a guess.
        let mut frame = vec![];
        write_frame(&mut frame, &ClientMsg::Control(Control::Status)).unwrap();
        let e = read_hello(&mut &frame[..]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let mut bad_channel = b"MMRC".to_vec();
        bad_channel.extend_from_slice(&[9, 0, 6, 0, 0, 0, 1, 0, 0]);
        let e = read_hello(&mut &bad_channel[..]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }

    /// A hello of another layout, shorter or longer, held open: the daemon answers it at once
    /// by the length it gives, with a mismatch for one it can't fit, and an accepted hello's
    /// unknown fields never reach the frames after it.
    #[test]
    fn hellos_of_other_layouts_are_answered_at_once() {
        use crate::sys::net::UnixStream;
        let ours = Hello::ours(Channel::Peer);
        let version = |fields: &[&[u8]]| {
            let body: Vec<u8> = fields.concat();
            let mut b = HELLO_MAGIC.to_vec();
            b.push(Channel::Peer as u8);
            b.extend_from_slice(&(body.len() as u16).to_be_bytes());
            b.extend_from_slice(&body);
            b
        };
        let n = (ours.build.len() as u16).to_be_bytes();
        let p = ours.protocol.to_be_bytes();
        // Ends after the build: no wire hash, so a mismatch, answered with the connection open.
        let short = version(&[&p, &n, ours.build.as_bytes()]);
        // Two fields more than this build knows, then a frame.
        let long = version(&[
            &p,
            &n,
            ours.build.as_bytes(),
            &ours.wire.to_be_bytes(),
            &ours.time.to_be_bytes(),
            b"later field",
        ]);
        for (hello, accept) in [(short, false), (long, true)] {
            let (mut c, mut d) = UnixStream::pair().unwrap();
            d.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let server = std::thread::spawn(move || {
                let r = accept_hello(&mut d).unwrap();
                let next = r
                    .is_ok()
                    .then(|| read_frame::<_, ClientMsg>(&mut d).unwrap());
                (r, next)
            });
            c.write_all(&hello).unwrap();
            let (reply, theirs) = read_hello_answer(&mut c, Channel::Peer).unwrap();
            assert_eq!(theirs, ours);
            assert_eq!(reply == HelloReply::Accept, accept);
            if accept {
                write_frame(&mut c, &ClientMsg::Control(Control::Status)).unwrap();
            }
            let (r, next) = server.join().unwrap();
            assert_eq!(r.is_ok(), accept);
            if accept {
                assert!(matches!(next, Some(ClientMsg::Control(Control::Status))));
            }
        }
    }

    /// One release compiled on two machines at two times is one build, on either side: each
    /// would else replace the other's for ever. Of two releases the version decides, whenever
    /// each was compiled; a build from a checkout goes by its commit's time.
    #[test]
    fn a_release_is_as_new_as_its_version() {
        let either = |a, b| newer(a, b) || newer(b, a);
        assert!(!either((2, "1.3.7", 100), (2, "1.3.7", 900)));
        assert!(!either((2, "4fbf0ca9b1d2", 100), (2, "4fbf0ca9b1d2", 900)));
        assert!(newer((2, "1.3.7", 100), (2, "1.3.6", 900)));
        assert!(!newer((2, "1.3.6", 900), (2, "1.3.7", 100)));
        assert!(newer((2, "1.10.0", 1), (2, "1.9.9", 2)));
        assert!(newer((2, "1.4.0", 1), (2, "1.4.0-rc.1", 2)));
        assert!(newer((3, "1.3.6", 1), (2, "1.3.7", 2)));
        for git in [
            "4fbf0ca9b1d2",
            "1.3.7-0-g4fbf0ca9b1d2",
            "v1.3.7-2-g4fbf0ca9b1d2",
        ] {
            assert!(newer((2, git, 900), (2, "1.3.7", 100)), "{git}");
            assert!(!newer((2, git, 100), (2, "1.3.6", 900)), "{git}");
        }
        let edited = "4fbf0ca9b1d2-dirty";
        assert!(newer((2, edited, 900), (2, edited, 100)));
    }

    /// A higher protocol is newer whatever the build times; the same protocol, the later
    /// build.
    #[test]
    fn newer_is_the_protocol_then_the_build_time() {
        assert!(newer((2, "a", 0), (1, "b", 9)));
        assert!(!newer((1, "a", 9), (2, "b", 0)));
        assert!(newer((1, "a", 9), (1, "b", 8)));
        assert!(!newer((1, "a", 8), (1, "b", 9)));
        assert!(!newer((1, "a", 8), (1, "b", 8)));
        let ours = Hello::ours(Channel::Peer);
        let later = Hello {
            build: "later".into(),
            time: ours.time + 1,
            wire: ours.wire ^ 1,
            ..ours.clone()
        };
        assert!(later.newer_than(&ours));
        assert!(!ours.newer_than(&later));
        assert!(!ours.fits(&later));
        assert!(ours.fits(&Hello {
            build: "other".into(),
            time: 1,
            ..ours.clone()
        }));
    }

    /// Every control reply travels typed (no JSON inside postcard).
    #[test]
    fn control_reply_roundtrip() {
        let status = Status {
            pid: 7,
            build: "b".into(),
            protocol: PROTOCOL_VERSION,
            started_by: StartedBy::Launchd,
            config_file: "/c.toml".into(),
            config_error: Some("/c.toml:2:1: unknown field `bogus`".into()),
            slots_total: 4,
            slots_in_use: 1,
            waiting: 3,
            flights: vec![FlightStatus {
                key: "ab".into(),
                followers: 2,
            }],
            stores: vec![StoreStatus {
                root: "/s".into(),
                bytes: 3,
                cap: 9,
            }],
            store_bytes: 3,
            pool_bytes: Some(5),
            peers: vec![PeerStatus {
                host: "peer.local".into(),
                ..PeerStatus::default()
            }],
            queue: vec![QueuedStatus {
                krate: "core_lib".into(),
                state: "waiting on memory".into(),
            }],
            slots_follow_rustc: false,
            swap_used: 9,
            swap_total: 10,
            wrapper_drift: Some("/a vs /b".into()),
            started_by_service: true,
            maintenance: vec![MaintenanceEvent {
                unix_ms: 5,
                what: "reclaimed /t".into(),
            }],
            plain_copy_mounts: vec!["/Volumes/x".into()],
            last_unknown_flag: Some("--frobnicate".into()),
            builds: vec![BuildStatus {
                dir: "/w".into(),
                target_dir: "/w/target".into(),
                running: vec!["app".into()],
                queued: vec!["gen".into()],
                following: vec![("macros".into(), "/w2".into())],
                remote: vec![("ext".into(), "build-box.local".into())],
                oldest_wait_secs: 7,
                kept: Vec::new(),
                waiting: vec![("big".into(), "office-mac only".into())],
                command: "test -p core".into(),
                done: 12,
                percent: Some(40),
                elapsed_ms: 9000,
            }],
            storage: StorageStatus {
                cache_bytes: 1,
                cache_counting: false,
                cache_budget: 2,
                auto: true,
                free_bytes: Some(3),
                week_bytes: 4,
                week_dirs: 5,
                week_units: 6,
                tidy: true,
                short_passes: 7,
                folder: Some("/mnt/ext/rf".into()),
                folder_missing: true,
                drive_hung_secs: Some(12),
                copied_week_bytes: 8,
                encrypt: true,
                converting: true,
                key_problem: Some("locked".into()),
                usage: Some(FolderUsage {
                    budget: 9,
                    auto: true,
                    share: 70,
                    drive: 16,
                    store: 10,
                    store_cap: Some(11),
                    pools: 12,
                    build: 13,
                    workspaces: 14,
                    outside: 16,
                    outside_dirs: 17,
                    measured_unix_ms: 15,
                }),
                drive_low: Some("9 GB free".into()),
            },
            slots_stopped: 1,
            slots_outside: 0,
            jobserver_off: Some("no tokens".into()),
            liveness_off: true,
            placement: Some("local 0".into()),
            farm_problems: vec![crate::farm::Problem {
                code: "farm_port".into(),
                text: "the farm port cannot be opened".into(),
                fix: "set farm_port to a free port".into(),
            }],
            farm_notes: vec![
                FarmNote::NewNetwork {
                    id: "0a1b2c3d4e5f".into(),
                    label: "en0 (gateway 1a:2b:…)".into(),
                    machines: 2,
                },
                FarmNote::OtherFarm { machines: 1 },
                FarmNote::PrivateJoin {
                    member: "ci-11".into(),
                    label: "ci-11 (3f2a 9c41)".into(),
                    network: "3f2a9c41d2e0".into(),
                },
            ],
            vpns: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            estimates: vec![Accuracy {
                estimate: "wait".into(),
                samples: 3,
                off_percent: 40,
                factor: 1.5,
            }],
            build_scripts: Default::default(),
        };
        let stats = crate::daemon::stats::Stats::default();
        stats.remote_fallback(crate::daemon::stats::FallbackReason::Scan);
        stats
            .served_toolchains
            .lock()
            .unwrap()
            .insert("0123456789ab".into(), 2);
        for r in [
            ControlReply::Status(Box::new(status)),
            ControlReply::Stats(Box::new(stats.snapshot())),
            ControlReply::Done,
            ControlReply::Reloaded(None),
            ControlReply::Reloaded(Some("bad".into())),
            ControlReply::Pong,
            ControlReply::ReloadedLater(vec!["discover".into()]),
        ] {
            let m = ServerMsg::Control(r);
            let mut b = vec![];
            write_frame(&mut b, &m).unwrap();
            assert_eq!(read_frame::<_, ServerMsg>(&mut &b[..]).unwrap(), m);
        }
    }

    /// `Notice` keeps its postcard tag; it round-trips.
    #[test]
    fn notice_tags_and_roundtrips() {
        use crate::notice::{Notice, WaitState};
        let m = ServerMsg::Notice(Notice {
            krate: "core_lib".into(),
            waited_secs: 5,
            state: WaitState::Queued {
                position: 2,
                of: 3,
                eta_secs: Some(9),
                busy: 1,
                total: 1,
                builds: 2,
            },
            closing: false,
        });
        let mut b = vec![];
        write_frame(&mut b, &m).unwrap();
        assert_eq!(b[4], 15, "Notice comes after Remote");
        assert_eq!(read_frame::<_, ServerMsg>(&mut &b[..]).unwrap(), m);
    }

    #[test]
    fn trailing_bytes_rejected() {
        let mut body = postcard::to_stdvec(&ServerMsg::Queued).unwrap();
        body.push(0);
        let mut buf = (body.len() as u32).to_be_bytes().to_vec();
        buf.extend_from_slice(&body);
        let err = read_frame::<_, ServerMsg>(&mut &buf[..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn bytes_encode_compactly() {
        let mut buf = vec![];
        write_frame(&mut buf, &ServerMsg::Stderr(vec![b'x'; 1000])).unwrap();
        assert!(buf.len() < 1100, "{}", buf.len());
    }

    #[test]
    fn oversized_frame_rejected() {
        let len = (MAX_FRAME as u32) + 1;
        let buf = len.to_be_bytes().to_vec();
        let err = read_frame::<_, ServerMsg>(&mut &buf[..]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let buf = 1001u32.to_be_bytes().to_vec();
        let err = read_frame_within::<_, ServerMsg>(&mut &buf[..], 1000).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn artifact_line_detected() {
        let line = br#"{"artifact":"/t/debug/deps/libfoo-abc.rmeta","emit":"metadata"}"#;
        assert_eq!(
            is_artifact_line(line),
            Some((
                PathBuf::from("/t/debug/deps/libfoo-abc.rmeta"),
                "metadata".to_string()
            ))
        );
        assert_eq!(
            is_artifact_line(b"{\"$message_type\":\"diagnostic\"}"),
            None
        );
        assert_eq!(is_artifact_line(b"not json"), None);
    }
}
