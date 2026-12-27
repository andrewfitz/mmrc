//! Peer protocol: the frames daemons exchange over a peer connection.
//!
//! A peer connection is one TLS connection to the peer daemon's farm port, proven at both ends
//! ([`crate::remote::transport::Link`]). Framing is the wrapper protocol's
//! (u32 big-endian length + postcard body, at most [`PEER_MAX_FRAME`] after the hello), after
//! the byte hello on [`Channel::Peer`](crate::protocol::Channel), which carries
//! [`PEER_PROTOCOL`]. The first
//! frame is `ClientMsg::Peer(PeerHello)`; the peer answers [`PeerReply::Welcome`] or
//! [`PeerReply::Refuse`], and from then on the client sends [`PeerMsg`] frames and the peer
//! [`PeerReply`] frames.
//!
//! Blobs travel as [`PeerMsg::Blob`] / [`PeerReply::Blob`] chunks of at most [`BLOB_CHUNK`]
//! plaintext bytes, each at its plaintext offset and encoded on its own ([`Enc`]); the last
//! chunk of a blob has `last: true` (an empty blob is one empty last chunk). Consecutive small
//! whole blobs may come together as one [`PeerMsg::Blobs`] / [`PeerReply::Blobs`] frame. The
//! receiver verifies the digest before storing anything ([`crate::remote::xfer`]).
//!
//! Coordination requests on a control session ([`PeerMsg::HasToolchain`], [`PeerMsg::HasTarget`],
//! [`PeerMsg::Lookup`], [`PeerMsg::Get`], [`PeerMsg::Join`]) each carry their own id, echoed by
//! their reply. Each is answered, or fails when the session is lost; `Lookup`, `Get` and `Join`,
//! which a unit waits for, also when no answer came within the asker's `peer_stale`.

use crate::Digest;
use crate::depinfo::DepInfo;
use crate::farm::{FarmReply, FarmRequest, Summary};
use crate::remote::basis::Proof;
use crate::remote::linkid::LinkIdentity;
use crate::store::Entry;
#[cfg(test)]
use crate::store::OutputRef;
use crate::toolchain::{ToolchainId, ToolchainOrigin};
use serde::{Deserialize, Serialize};

/// Version of the peer protocol, sent in the byte hello; a peer refuses any other. Raised when
/// a machine does something else with a message that looks the same: a message that looks
/// different is told by the wire hash ([`crate::WIRE`]), and builds that agree on both work
/// together, whatever else changed between them.
pub const PEER_PROTOCOL: u32 = 2;
/// Largest blob chunk in one frame.
pub const BLOB_CHUNK: usize = 4 << 20;
/// Largest frame body either side of a peer session reads (32 MiB): a blob chunk, a job, or a
/// farm's records at their caps fit; a member can't make the other machine hold more for one
/// frame.
pub const PEER_MAX_FRAME: usize = 32 << 20;
// However big each record is, a farm's records fit a peer frame twice over.
const _: () = assert!(2 * crate::farm::members::TOTAL_BYTES_MAX + 1024 < PEER_MAX_FRAME);

/// Most memory a peer frame's value may take decoded ([`crate::bounded`]): 4 times
/// [`PEER_MAX_FRAME`]; a farm's records at their caps take less than half.
pub const PEER_MAX_DECODED: usize = 4 * PEER_MAX_FRAME;

/// Largest rmeta a peer streams ([`PeerReply::Rmeta`] and its [`PeerReply::RmetaMore`] parts).
pub const RMETA_MAX: u64 = 1 << 30;

/// Whether a [`PeerReply::Rmeta`] with a `path` of that many bytes, a `.d` of `dep_info` bytes
/// and `data` bytes of rmeta fits one peer frame ([`PEER_MAX_FRAME`]), with 1 KiB to spare
/// for its encoding.
pub fn rmeta_fits(path: usize, dep_info: usize, data: u64) -> bool {
    let rest = (path as u64).saturating_add(dep_info as u64);
    data.saturating_add(rest).saturating_add(1024) <= PEER_MAX_FRAME as u64
}
/// Largest first frame (the hello) of a connection from another machine.
pub const PEER_HELLO_MAX: usize = 64 << 10;
/// Most memory that first frame may take decoded.
pub const PEER_HELLO_DECODED: usize = 1 << 20;

/// How a frame of blob data is encoded.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enc {
    Raw,
    /// One zstd frame of `raw` plaintext bytes.
    Zstd {
        raw: u32,
    },
    /// No data: `len` plaintext bytes that are blob `base`'s from offset `at`, a blob the
    /// receiver holds.
    Ref {
        base: Digest,
        at: u64,
        len: u32,
    },
    /// One zstd frame of `raw` plaintext bytes compressed with `len` bytes of blob `base` from
    /// offset `at` as its prefix (an earlier version the receiver holds).
    Delta {
        base: Digest,
        at: u64,
        len: u32,
        raw: u32,
    },
}

/// The encoding a client asks for on the blobs a peer sends it: the zstd level (0: raw), and
/// the most threads the peer may spend compressing them.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Wire {
    pub level: i8,
    pub threads: u8,
}

/// A daemon's stable identity among its peers.
pub type NodeId = [u8; 16];

/// What a peer connection is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Purpose {
    Control,
    Job,
    Pull,
    /// Install a toolchain ([`PeerMsg::InstallToolchain`]).
    Install,
    /// Time the way to the peer: it answers the hello and the session ends.
    Probe,
    /// Send blobs ahead to the peer's store ([`PeerMsg::Offer`]).
    Push,
    /// Run a cargo command there, on a copy of the client's checkout ([`PeerMsg::Run`]).
    Run,
}

/// The first frame on a peer connection (sent as `ClientMsg::Peer`), after the byte hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHello {
    pub version: String,
    pub node: NodeId,
    pub purpose: Purpose,
    /// The client's own farm port (0: not listening): where it may be reached back.
    pub port: u16,
    /// Where the client may be reached over a VPN (at `port`).
    pub vpn: crate::net::vpn::Endpoints,
    /// Where the client's direct listeners may be reached.
    pub direct: Vec<std::net::SocketAddr>,
    /// The client's end of this connection is metered.
    pub metered: bool,
}

/// A peer's answer to a hello it accepts.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Welcome {
    pub protocol: u32,
    pub version: String,
    pub node: NodeId,
    pub host_triple: String,
    /// The other hosts whose toolchains the peer runs, emulated (an arm64 Mac with Rosetta 2
    /// runs `x86_64-apple-darwin`): it takes a client of such a host as one of its own host.
    pub runs: Vec<String>,
    pub cores: u32,
    pub slots: u32,
    /// How the peer links, if it can link at all.
    pub link: Option<LinkIdentity>,
    /// The toolchains the peer can run, by their cheap identity: the fingerprint is
    /// asked for with [`PeerMsg::HasToolchain`].
    pub toolchains: Vec<ToolchainInfo>,
    /// The developer dir the peer links under (macOS), if it has one (doctor shows it).
    pub developer_dir: Option<String>,
    /// Where the peer may be reached over a VPN (at the port the client dialed).
    pub vpn: crate::net::vpn::Endpoints,
    /// Where the peer's direct listeners may be reached.
    pub direct: Vec<std::net::SocketAddr>,
    /// The peer's end of this connection is metered.
    pub metered: bool,
    /// The peer runs cargo commands for the client ([`Purpose::Run`]).
    pub takes_commands: bool,
}

/// A toolchain a peer has: its cheap identity and where it was installed from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainInfo {
    pub id: ToolchainId,
    pub origin: ToolchainOrigin,
}

/// A peer's load, pushed on its control session every 500 ms while the client builds, else
/// every 2 s.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Load {
    /// Its serve slots, and how many of them peers' jobs hold.
    pub slots_total: u32,
    pub slots_in_use: u32,
    /// Compiles of its own waiting for a token: it refuses jobs meanwhile.
    pub queued: u32,
    /// Jobs of other clients waiting for a slot there; `None` while it takes no job at all
    /// (its store takes nothing new, it serves none, or `pin_needed`). While it says a number,
    /// some of the client's jobs may wait there too, so that its slots don't run dry.
    pub others_waiting: Option<u32>,
    pub served_jobs_running: u32,
    /// Remote compiles it could admit now: free tokens, at most what is left of its serve
    /// slots (`Admission::remote_available`, which counts its own compiles). 0 while
    /// its store takes nothing new (emergency).
    pub free: u32,
    /// Memory a compile could be admitted into there, in MiB: available − outstanding − reserve
    /// (the gate), the reserve too while little runs there
    /// ([`crate::daemon::slots::Admission::mem_for_peers`]).
    pub mem_headroom_mb: u64,
    /// The peer's machine summary (the farm monitor).
    pub summary: Option<Box<Summary>>,
    /// The summaries of the machines it knows directly, one hop on: at most every 5 s and
    /// only when changed (`None`: unchanged).
    pub relayed: Option<Vec<Summary>>,
    /// The digest of the peer's farm records: a client holding other records sends them all
    /// ([`PeerMsg::Records`]).
    pub farm: [u8; 32],
    /// The peer has its PIN on and the client hasn't proved it: it takes no work, lookups or
    /// requests from the client.
    pub pin_needed: bool,
    /// The session is metered at either end: `Load`s come every
    /// [`crate::remote::metered::METERED_LOAD_EVERY`].
    pub metered: bool,
    /// The next `Load` comes this many ms after this one at the latest (0: every
    /// `load_every`): seldom while the client builds nothing
    /// ([`crate::remote::metered::load_gap`]).
    pub every_ms: u32,
    /// This `Load`'s number: the client's `Alive` echoes it.
    pub seq: u32,
    /// The round trip the peer measured from a `Load` to its echo since its last `Load`, µs (0:
    /// none).
    pub rtt_us: u32,
}

/// One input file of a remote job, by its path on the client.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InputFile {
    pub path: String,
    pub digest: Digest,
    pub executable: bool,
    /// Its length in bytes: a peer whose blob for `digest` has another length (cut short by
    /// a crash) needs it again (`Store::has_blob_sized`).
    pub size: u64,
    /// The client's proof that it holds the blob. A peer that holds it asks for it all the
    /// same, as if it lacked it, unless the proof holds or the blob came with this job.
    pub proof: Proof,
}

/// A unit to compile on a peer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    /// The toolchain's fingerprint: the peer runs its own rustc with this one (unless the
    /// job is `cross`).
    pub toolchain: Digest,
    /// The toolchain's cheap identity, so the peer fingerprints only matching candidates.
    pub toolchain_id: ToolchainId,
    pub clippy: bool,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub inputs: Vec<InputFile>,
    pub dirs: Vec<String>,
    pub roots: Vec<String>,
    pub links: bool,
    /// The client's link identity, for linking units.
    pub link: Option<LinkIdentity>,
    /// The client toolchain's linker pieces ([`crate::toolchain::Toolchain::link_tools`]), for
    /// linking units: the peer's must be the same.
    pub link_tools: Option<crate::Digest>,
    /// A job that doesn't link, run with the peer's toolchain of the same tools on whatever
    /// host it has, for the target named.
    pub cross: Option<CrossJob>,
    /// How the peer encodes the rmeta and the outputs it sends.
    pub wire: Wire,
    /// This attempt's id, random (all zero: none). A job with an id runs on when its session
    /// ends after `Ready`, for [`PeerMsg::Reattach`]; a `Job` naming one the peer runs
    /// already is taken as a reattach.
    pub job: [u8; 16],
    /// Sent speculatively: the client compiles it too unless this copy finishes first. It
    /// runs only on a free slot, and gives its slot up to the peer's
    /// own compiles and to other jobs ([`Refusal::Preempted`]).
    pub speculative: bool,
    /// After `Outputs`, the peer sends [`PeerReply::Pushed`] and then the outputs it names
    /// (those under [`crate::store::PARTIAL_STEP`]), without waiting for a `Pull`.
    pub push: bool,
    /// Inputs (digests of `inputs`, each once) the client sends right behind this frame, in
    /// this order, each whole as `Blob`/`Blobs` frames, before the peer's first `Need`: those it
    /// predicts the peer lacks. The peer answers [`PeerReply::Had`] once they came.
    pub ahead: Vec<Digest>,
    /// Output paths whose earlier version (the blob named) the client holds: the peer may
    /// send the output against it ([`Enc::Delta`], [`Enc::Ref`]) once `proofs` proves it.
    pub earlier: Vec<(String, Digest)>,
    /// Blobs besides `inputs` the client holds, each with its proof. These, the inputs whose
    /// proof holds and the blobs sent in the job are the only ones the peer sends the outputs
    /// against and takes the client's frames against: a blob that comes against any other is
    /// dropped, and asked for again.
    pub proofs: Vec<(Digest, Proof)>,
    /// Variables of `env` whose value stays the client's own, a path of the client: the crate
    /// keeps it as a string (`env!("CARGO_MANIFEST_DIR")`). The peer drops the result of a
    /// compile that read a file by such a path: it would be the peer's own.
    pub own_env: Vec<String>,
}

impl JobSpec {
    /// A short name for this job, the same on the client and the peer: 8 hex digits of the
    /// BLAKE3 hash of its encoding.
    pub fn id(&self) -> String {
        let bytes = postcard::to_stdvec(self).unwrap_or_default();
        crate::hashcache::hex(blake3::hash(&bytes).as_bytes())[..8].to_string()
    }
}

/// The toolchain of a [`JobSpec::cross`] job: the peer runs its toolchain with the client's
/// release, commit and tools whose std for `target` is the client's ([`identity`]), with
/// `--target target` given, so it writes what the client's own rustc would.
///
/// [`identity`]: crate::toolchain::target_identity
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CrossJob {
    pub target: String,
    pub identity: Digest,
}

/// A cargo command to run on a peer, on a copy of the client's checkout ([`crate::remote::run`]).
/// Paths in it are the client's as they are in that copy ([`crate::away::mirrored`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RunSpec {
    /// The directories of the client the files come from: in the copy, and as the client writes
    /// them, for what is printed.
    pub roots: Vec<(String, String)>,
    /// Every file of the copy.
    pub files: Vec<RunFile>,
    pub cwd: String,
    /// Cargo's arguments, without a `+toolchain`.
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The rustup toolchain (without its host) and its components the client builds with.
    pub toolchain: Option<(String, Option<Vec<String>>)>,
    /// The commit that toolchain's rustc was built from (`rustc -vV`), empty if it says none:
    /// `nightly` names another one on every machine.
    pub commit: String,
    /// The target it builds for.
    pub target: String,
    /// The client's target dir, as it writes it: cargo's messages name the files built there.
    pub target_dir: String,
    /// What the client gets of the files built.
    pub back: Back,
}

/// What a client gets of the files a [`RunSpec`] builds.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Back {
    /// None: the command ran them.
    Nothing,
    /// Those cargo leaves in the profile's dir, and its test binaries. `json`: cargo's messages,
    /// which name them, are the client's too.
    Built { json: bool },
    /// None, but the client hears which files of its checkout the command changed there: it is
    /// one that could as well run on the client ([`crate::offload`]).
    Changed,
}

/// One file of a [`RunSpec`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RunFile {
    pub path: String,
    pub what: crate::away::What,
    /// Its content's digest and length (none for a link).
    pub digest: Digest,
    pub size: u64,
}

/// One output of a remote job, by its path on the client.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RemoteOutput {
    pub path: String,
    pub digest: Digest,
    pub executable: bool,
    pub size: u64,
    /// Its bytes are those of another output (its digest) from this offset: a loose object
    /// that is a member of the unit's rlib. The client cuts it from that output rather than
    /// pulling it, and pulls it only if the cut does not hash to `digest`.
    pub within: Option<(Digest, u64)>,
}

/// Client → peer, after the `ClientMsg::Peer` hello frame.
// A frame is decoded, handled and dropped one at a time: `Job`'s size costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum PeerMsg {
    /// The manifests the peer stores under `prekey` (control session). Answered by
    /// [`PeerReply::Manifests`].
    Lookup {
        id: u64,
        prekey: Digest,
    },
    /// The peer's entry for `key`, if it has one (control session). Answered by
    /// [`PeerReply::EntryReply`].
    Get {
        id: u64,
        key: Digest,
    },
    /// Join the flight for `key` (pre-key `prekey`) at its owner (control session). Answered
    /// by [`PeerReply::Joined`]; after [`JoinRole::Wait`], also by [`PeerReply::Finished`].
    Join {
        id: u64,
        prekey: Digest,
        key: Digest,
    },
    /// End the `Lead` that `Join` `id` gave; `stored` says whether the result is in the
    /// leader's store. No reply.
    Release {
        id: u64,
        stored: bool,
    },
    Job(JobSpec),
    /// Send these blobs, in this order, each from the plaintext offset given: each as
    /// [`PeerReply::Blob`] chunks (small whole ones possibly together as [`PeerReply::Blobs`]),
    /// or as one [`PeerReply::BlobMissing`] if the peer lacks it, encoded as `wire` asks. Parts
    /// of a blob may come as [`Enc::Ref`]s to blobs the client holds and as [`Enc::Delta`]s
    /// against them. A
    /// missing blob does not end the request (the rest follow) or the session (further `Pull`s
    /// are served).
    Pull {
        list: Vec<(Digest, u64)>,
        wire: Wire,
    },
    /// Does the peer have a toolchain with this fingerprint (control session)? Answered by
    /// [`PeerReply::ToolchainAnswer`].
    HasToolchain {
        id: u64,
        fingerprint: Digest,
        toolchain: ToolchainId,
    },
    /// Blob `digest`'s plaintext from `offset`, encoded as `enc`.
    Blob {
        digest: Digest,
        offset: u64,
        enc: Enc,
        #[serde(with = "bytes")]
        data: Vec<u8>,
        last: bool,
    },
    /// Whole blobs, each a digest and its length, their plaintexts one after another, encoded
    /// as `enc` (at most [`BLOB_CHUNK`] plaintext bytes in all).
    Blobs {
        enc: Enc,
        items: Vec<(Digest, u32)>,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    Done,
    Cancel,
    /// Blobs, each a digest and its size, the client may send ahead (push session): answered
    /// by [`PeerReply::Need`] for those the peer's store lacks, or `proofs` does not prove the
    /// client holds (each with the plaintext bytes of it the client sent before), which the
    /// client then sends as `Blob`/`Blobs` frames. Those go against only the blobs `proofs`
    /// proves, as for [`JobSpec::proofs`]; a blob that comes against another is dropped.
    Offer {
        list: Vec<(Digest, u64)>,
        proofs: Vec<(Digest, Proof)>,
    },
    /// Take up job `job` again (the first frame of a job session): the peer answers `Ready`,
    /// then the job's replies after its `Ready` but its first `stdout_from` stdout lines and
    /// `stderr_from` stderr lines, then the replies to come, and serves its pulls.
    Reattach {
        job: [u8; 16],
        stdout_from: u64,
        stderr_from: u64,
    },
    /// The client is alive (control session): sent for each `Load` it gets. A peer holding
    /// stand-in leases for the client ends a session silent for its effective `peer_stale`.
    /// No reply. It carries the client's machine summary and,
    /// at most every 5 s when changed, the summaries it relays (the farm monitor).
    Alive {
        summary: Option<Box<Summary>>,
        relayed: Option<Vec<Summary>>,
        /// The client's end of the session is metered.
        metered: bool,
        /// The client builds, or did a moment ago: its `Load`s come often. One is sent out of
        /// turn as a build starts.
        building: bool,
        /// The `seq` of the `Load` it answers.
        seq: u32,
        /// Microseconds from that `Load` arriving to this leaving.
        held_us: u32,
    },
    /// A farm request (details, log, doctor, an action): client to server only. Answered
    /// by [`PeerReply::Farm`].
    Farm {
        id: u64,
        req: FarmRequest,
    },
    /// The client's farm records (control session), all of them: sent when a `Load`'s digest
    /// still differs from its own after a [`PeerMsg::Sums`] and [`PeerMsg::Share`]. Answered by
    /// [`PeerReply::Records`] when the peer's records still differ.
    Records(
        Vec<crate::farm::members::Record>,
        Option<crate::farm::secret::FarmSecret>,
    ),
    /// Install rustup toolchain `toolchain` (as `rustup toolchain install` names it) with
    /// `components` (install session's first frame). Answered by [`PeerReply::Installed`].
    InstallToolchain {
        toolchain: String,
        components: Option<Vec<String>>,
    },
    /// Does the peer have a toolchain of `toolchain`'s release and commit (any host) whose
    /// tools (`[clippy-driver, rustc]` if `clippy`, else `[rustc]`) and std for `target` give
    /// `identity` ([`crate::toolchain::target_identity`]) (control session)? Answered by
    /// [`PeerReply::ToolchainAnswer`].
    HasTarget {
        id: u64,
        toolchain: ToolchainId,
        clippy: bool,
        target: String,
        identity: Digest,
    },
    /// Install rustup toolchain `toolchain` with `components`, as `InstallToolchain` does, then
    /// add `target`'s std to it (install session's first frame). Answered by
    /// [`PeerReply::Installed`].
    InstallTarget {
        toolchain: String,
        components: Option<Vec<String>>,
        target: String,
    },
    /// A `Load`'s farm digest differs from the client's: the sums of its records' groups
    /// ([`crate::farm::members::sums`]) (control session). Answered by [`PeerReply::Hashes`].
    Sums(Vec<u64>),
    /// Farm records the peer lacks (just signed, or found by [`PeerReply::Hashes`]), and those
    /// the client wants (control session). Answered by [`PeerReply::Records`].
    Share {
        records: Vec<crate::farm::members::Record>,
        want: Vec<u64>,
        secret: Option<crate::farm::secret::FarmSecret>,
    },
    /// Run a cargo command (run session's first frame): the peer answers with `Need`s until it
    /// has every file, `Ready` when cargo starts, its `Stdout` and `Stderr`, `Exit`, and
    /// `Outputs`, which the client `Pull`s, then `Done`.
    Run(RunSpec),
    /// What the command of a run session reads on its stdin; empty: its end.
    Stdin(#[serde(with = "bytes")] Vec<u8>),
}

/// Why a peer refused a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// The peer speaks peer protocol `peer` or another wire than ours: its build and build
    /// time.
    Protocol { peer: u32, build: String, time: u64 },
    /// The peer does not serve peers (`serve_peers = false`).
    Disabled,
    /// The peer has no toolchain with this fingerprint.
    NoToolchain(Digest),
    /// The peer's toolchain has no clippy.
    NoClippy,
    /// The peer links differently: both link identities, as text.
    Link { local: String, peer: String },
    /// The peer has compiles of its own queued, or its store takes nothing new: the job runs
    /// on the client, not counted as a fallback.
    Busy,
    /// A clippy job would read a `clippy.toml` of the peer's own (at this path, above its
    /// scratch dir), not the client's: its lints would differ.
    ClippyConfig(String),
    /// The farm refused the connection (not a member, a PIN needed, a role that may not).
    Farm(String),
    /// The peer serves `cap` sessions already: from this machine (`per_member`), or in all.
    Sessions { cap: u32, per_member: bool },
    /// The job to reattach to is not running there (any more).
    NoJob,
    /// The speculative job's slot went to the peer's own compiles or another job.
    Preempted,
    /// The job broke on the peer after its `Ready` (a full disk, a rustc that didn't start):
    /// why.
    Failed(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Protocol { peer, build, .. } if *peer == PEER_PROTOCOL => write!(
                f,
                "the peer runs mmrc {build}, which cannot talk to this one ({})",
                crate::build()
            ),
            Refusal::Protocol { peer, .. } => write!(
                f,
                "the peer speaks peer protocol {peer}, this mmrc {PEER_PROTOCOL}"
            ),
            Refusal::Disabled => f.write_str("the peer does not serve peers (serve_peers = false)"),
            Refusal::NoToolchain(d) => {
                write!(f, "the peer has no toolchain {}", crate::hashcache::hex(d))
            }
            Refusal::NoClippy => f.write_str("the peer's toolchain has no clippy"),
            Refusal::Link { local, peer } => {
                write!(f, "the peer links with {peer}, this machine with {local}")
            }
            Refusal::Busy => f.write_str("the peer is busy with compiles of its own"),
            Refusal::ClippyConfig(p) => write!(
                f,
                "the peer's clippy would read its own config {p}, not this machine's"
            ),
            Refusal::Farm(why) => f.write_str(why),
            Refusal::NoJob => f.write_str("the peer has no such job running"),
            Refusal::Preempted => f.write_str("the peer needed the slot for other work"),
            Refusal::Failed(why) => write!(f, "the job failed on the peer: {why}"),
            Refusal::Sessions { cap, per_member } => write!(
                f,
                "the peer serves {cap} sessions {} already, its most: it takes more once some end",
                if *per_member {
                    "from this machine"
                } else {
                    "in all"
                }
            ),
        }
    }
}

/// What a [`PeerMsg::Join`] makes of the requester.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinRole {
    /// Compile it, then `Release`.
    Lead,
    /// Someone else compiles it: wait for [`PeerReply::Finished`].
    Wait,
    /// This peer does not own the pre-key: nothing is coordinated here.
    NotOwner,
}

/// Peer → client.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum PeerReply {
    Welcome(Welcome),
    Refuse(Refusal),
    Load(Load),
    Heartbeat,
    /// The answer to [`PeerMsg::Join`].
    Joined {
        id: u64,
        role: JoinRole,
    },
    /// The flight a [`JoinRole::Wait`] waited on ended; `holder` has the result, if anyone.
    Finished {
        id: u64,
        holder: Option<NodeId>,
    },
    Manifests {
        id: u64,
        list: Vec<DepInfo>,
    },
    EntryReply {
        id: u64,
        entry: Option<Entry>,
    },
    /// The answer to [`PeerMsg::HasToolchain`].
    ToolchainAnswer {
        id: u64,
        have: bool,
        /// For a `HasToolchain` it has: the linker pieces
        /// ([`crate::toolchain::Toolchain::link_tools`]) of each toolchain of that fingerprint
        /// it has (two installs of one release may differ in them), one of which a linking
        /// job's must match.
        link_tools: Vec<Digest>,
    },
    /// The input blobs the peer needs, each with the plaintext bytes of it the client sent
    /// before in a transfer that broke: the client sends each from there.
    Need(Vec<(Digest, u64)>),
    /// Of a job's [`JobSpec::ahead`] blobs, received, those the peer's store held already
    /// (before its first `Need`).
    Had(Vec<Digest>),
    /// The job has its slot, which it waited `queued_us` µs for: its rustc starts.
    Ready {
        queued_us: u64,
    },
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    /// The unit's rmeta, `size` plaintext bytes (at most [`RMETA_MAX`]): `data` is its first
    /// part, encoded as `enc`, and [`PeerReply::RmetaMore`] frames carry the rest in order.
    /// Each part is at most [`BLOB_CHUNK`] plaintext bytes.
    Rmeta {
        path: String,
        #[serde(with = "bytes")]
        dep_info: Vec<u8>,
        size: u64,
        enc: Enc,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// The next part of the rmeta a [`PeerReply::Rmeta`] began.
    RmetaMore {
        enc: Enc,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    Exit {
        code: i32,
    },
    Outputs(Vec<RemoteOutput>),
    /// Right after `Outputs` to a job with [`JobSpec::push`]: the output blobs that follow
    /// now, whole, in this order, as a `Pull` of them from offset 0 would bring them.
    Pushed(Vec<Digest>),
    Discarded(String),
    /// Blob `digest`'s plaintext from `offset`, encoded as `enc`.
    Blob {
        digest: Digest,
        offset: u64,
        enc: Enc,
        #[serde(with = "bytes")]
        data: Vec<u8>,
        last: bool,
    },
    /// Whole blobs, as [`PeerMsg::Blobs`].
    Blobs {
        enc: Enc,
        items: Vec<(Digest, u32)>,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// A blob a `Pull` asked for that the peer lacks (in its place in the stream).
    BlobMissing(Digest),
    /// The answer to a frame this session does not take (its kind, such as `"Job"` on a
    /// control session): an error rather than silence. The session goes on.
    Unexpected(String),
    /// The answer to [`PeerMsg::Farm`].
    Farm {
        id: u64,
        reply: FarmReply,
    },
    /// The answer to [`PeerMsg::InstallToolchain`]: `Err` says why, with its fix.
    Installed(Result<(), String>),
    /// The peer's farm records, after merging a [`PeerMsg::Records`] that lacked some; or
    /// those a [`PeerMsg::Share`] wanted.
    Records(
        Vec<crate::farm::members::Record>,
        Option<crate::farm::secret::FarmSecret>,
    ),
    /// The answer to [`PeerMsg::Sums`]: for each group of records whose sum differs, the
    /// peer's records in it ([`crate::farm::members::short`]).
    Hashes(Vec<(u8, Vec<u64>)>),
}

/// `Vec<u8>` fields as one byte string (`serialize_bytes`): postcard writes the same length
/// and bytes a sequence of `u8` would, copied whole rather than one element at a time.
mod bytes {
    use serde::de::{Deserializer, SeqAccess, Visitor};
    use serde::ser::Serializer;

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct Bytes;
        impl<'de> Visitor<'de> for Bytes {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }

            fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }

            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(v)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut v = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
                while let Some(b) = seq.next_element()? {
                    v.push(b);
                }
                Ok(v)
            }
        }
        d.deserialize_byte_buf(Bytes)
    }
}

impl PeerMsg {
    /// The blob frame this is, if it is one.
    pub fn into_frame(self) -> Result<crate::remote::xfer::Frame, Box<PeerMsg>> {
        use crate::remote::xfer::Frame;
        match self {
            PeerMsg::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            } => Ok(Frame::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            }),
            PeerMsg::Blobs { enc, items, data } => Ok(Frame::Blobs { enc, items, data }),
            other => Err(Box::new(other)),
        }
    }

    /// Blob frame `f` as a message ([`crate::remote::xfer::Frame::Missing`] has none).
    pub fn of_frame(f: crate::remote::xfer::Frame) -> Option<PeerMsg> {
        use crate::remote::xfer::Frame;
        match f {
            Frame::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            } => Some(PeerMsg::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            }),
            Frame::Blobs { enc, items, data } => Some(PeerMsg::Blobs { enc, items, data }),
            Frame::Missing(_) => None,
        }
    }
}

impl PeerReply {
    /// The blob frame this is, if it is one.
    pub fn into_frame(self) -> Result<crate::remote::xfer::Frame, Box<PeerReply>> {
        use crate::remote::xfer::Frame;
        match self {
            PeerReply::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            } => Ok(Frame::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            }),
            PeerReply::Blobs { enc, items, data } => Ok(Frame::Blobs { enc, items, data }),
            PeerReply::BlobMissing(d) => Ok(Frame::Missing(d)),
            other => Err(Box::new(other)),
        }
    }

    /// Blob frame `f` as a reply.
    pub fn of_frame(f: crate::remote::xfer::Frame) -> PeerReply {
        use crate::remote::xfer::Frame;
        match f {
            Frame::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            } => PeerReply::Blob {
                digest,
                offset,
                enc,
                data,
                last,
            },
            Frame::Blobs { enc, items, data } => PeerReply::Blobs { enc, items, data },
            Frame::Missing(d) => PeerReply::BlobMissing(d),
        }
    }
}

/// Lowercase hex spelling of a node id (32 digits).
pub fn node_hex(n: &NodeId) -> String {
    n.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, write_frame};
    use std::io;

    /// A farm at its record caps, each record naming a member after two parents, fits a peer
    /// frame twice over.
    #[test]
    fn a_farm_at_its_record_caps_fits_a_peer_frame() {
        use crate::farm::members::{Body, How, Record, Role, TOTAL_MAX};
        let me = crate::net::identity::Identity::generate();
        let body = Body::Member {
            key: me.public(),
            role: Role::Worker,
            how: How::Code,
        };
        let r = Record::sign(&me, [1; 32], vec![[2; 32], [3; 32]], body);
        let one = postcard::to_stdvec(&r).unwrap().len();
        assert!(2 * one * TOTAL_MAX < PEER_MAX_FRAME, "{one} bytes a record");
    }

    /// A farm's records at their caps decode within half of [`PEER_MAX_DECODED`], in the
    /// smallest records (the most memory for their bytes) and in larger ones.
    #[test]
    fn a_farm_at_its_record_caps_decodes_within_half_the_budget() {
        use crate::farm::members::{Body, How, Record, Role, TOTAL_BYTES_MAX, TOTAL_MAX};
        use crate::protocol::read_frame_bounded;
        let me = crate::net::identity::Identity::generate();
        let member = Body::Member {
            key: me.public(),
            role: Role::Worker,
            how: How::Code,
        };
        for (parents, body) in [(vec![], Body::Left), (vec![[2; 32], [3; 32]], member)] {
            let r = Record::sign(&me, [1; 32], parents, body);
            let one = postcard::to_stdvec(&r).unwrap().len();
            let n = TOTAL_MAX.min(TOTAL_BYTES_MAX / one);
            let m = PeerMsg::Records(vec![r; n], None);
            let mut b = vec![];
            write_frame(&mut b, &m).unwrap();
            let got: PeerMsg =
                read_frame_bounded(&mut &b[..], PEER_MAX_FRAME, PEER_MAX_DECODED / 2).unwrap();
            assert_eq!(got, m, "{n} records of {one} bytes");
        }
    }

    /// The largest rmeta that fits by [`rmeta_fits`] is read by a client; one byte more does
    /// not fit.
    #[test]
    fn largest_fitting_rmeta_is_read() {
        use crate::protocol::read_frame_bounded;
        let (path, dep_info) = ("/t/debug/deps/libx.rmeta".to_string(), vec![b'x'; 300]);
        let n = (PEER_MAX_FRAME - path.len() - dep_info.len() - 1024) as u64;
        assert!(rmeta_fits(path.len(), dep_info.len(), n));
        assert!(!rmeta_fits(path.len(), dep_info.len(), n + 1));
        assert!(!rmeta_fits(usize::MAX, 0, 0));
        let m = PeerReply::Rmeta {
            path,
            dep_info,
            size: n,
            enc: Enc::Raw,
            data: vec![7; n as usize],
        };
        let mut b = vec![];
        write_frame(&mut b, &m).unwrap();
        let got = read_frame_bounded::<_, PeerReply>(&mut &b[..], PEER_MAX_FRAME, PEER_MAX_DECODED);
        assert!(got.unwrap() == m);
    }

    /// A peer frame of empty strings, small on the wire and large decoded, is refused.
    #[test]
    fn a_peer_frame_too_big_decoded_is_refused() {
        use crate::protocol::read_frame_bounded;
        let m = PeerReply::Installed(Err(String::new()));
        let mut b = vec![];
        write_frame(&mut b, &m).unwrap();
        assert_eq!(
            read_frame_bounded::<_, PeerReply>(&mut &b[..], PEER_MAX_FRAME, PEER_MAX_DECODED)
                .unwrap(),
            m
        );
        // As many empty strings as fit a frame, written by hand: a count, then a zero length
        // each.
        let n = PEER_MAX_FRAME - 8;
        let mut body = postcard::to_stdvec(&(n as u64)).unwrap();
        body.resize(body.len() + n, 0);
        let mut b = (body.len() as u32).to_be_bytes().to_vec();
        b.extend_from_slice(&body);
        assert!(body.len() <= PEER_MAX_FRAME);
        let e = read_frame_bounded::<_, Vec<String>>(&mut &b[..], PEER_MAX_FRAME, PEER_MAX_DECODED)
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("more than 128 MiB"), "{e}");
    }

    fn roundtrip<T>(v: &T)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let mut b = vec![];
        write_frame(&mut b, v).unwrap();
        assert_eq!(&read_frame::<_, T>(&mut &b[..]).unwrap(), v);
        let bounded = crate::protocol::read_frame_bounded::<_, T>(
            &mut &b[..],
            PEER_MAX_FRAME,
            PEER_MAX_DECODED,
        );
        assert_eq!(&bounded.unwrap(), v, "decoded within the budget");
    }

    #[test]
    fn postcard_roundtrip_peer_messages() {
        let link = LinkIdentity {
            cc: "clang-2100.4.1.1".into(),
            ld: "ld-1230".into(),
            sdk_version: "27.2".into(),
            os_build: "27C100".into(),
        };
        let entry = Entry {
            outputs: vec![OutputRef {
                path: "@MMRC_TARGET@/debug/libx.rlib".into(),
                digest: [3; 32],
                exec: false,
                size: 10,
            }],
            stdout: b"o".to_vec(),
            stderr: b"e".to_vec(),
            manifest: DepInfo {
                files: vec!["src/lib.rs".into()],
                env: vec![("A".into(), Some("1".into())), ("B".into(), None)],
            },
            dir_bound: false,
            compile_ms: 12,
            prekey: Some([4; 32]),
            unit: None,
            remote: true,
        };
        let tc_id = ToolchainId {
            release: "1.100.1".into(),
            commit: "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf".into(),
            host: "aarch64-apple-darwin".into(),
        };
        let spec = JobSpec {
            toolchain: [1; 32],
            toolchain_id: tc_id.clone(),
            clippy: true,
            args: vec!["--crate-name".into(), "x".into()],
            cwd: "/w".into(),
            env: vec![("K".into(), "V".into())],
            inputs: vec![InputFile {
                path: "/w/src/lib.rs".into(),
                digest: [2; 32],
                executable: false,
                size: 14,
                proof: [7; 16],
            }],
            dirs: vec!["/t/debug/deps".into()],
            roots: vec!["/w".into(), "/t".into()],
            links: true,
            link: Some(link.clone()),
            link_tools: Some([4; 32]),
            cross: None,
            wire: Wire {
                level: 3,
                threads: 2,
            },
            job: [7; 16],
            speculative: true,
            push: true,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let cross = JobSpec {
            links: false,
            link: None,
            link_tools: None,
            cross: Some(CrossJob {
                target: "x86_64-apple-darwin".into(),
                identity: [6; 32],
            }),
            ..spec.clone()
        };
        for m in [
            PeerMsg::Job(spec),
            PeerMsg::Job(cross),
            PeerMsg::HasTarget {
                id: 7,
                toolchain: tc_id.clone(),
                clippy: false,
                target: "x86_64-apple-darwin".into(),
                identity: [6; 32],
            },
            PeerMsg::InstallTarget {
                toolchain: "1.100.1".into(),
                components: Some(vec!["rust-src".into()]),
                target: "x86_64-apple-darwin".into(),
            },
            PeerMsg::Pull {
                list: vec![([7; 32], 0), ([8; 32], 4 << 20)],
                wire: Wire {
                    level: 6,
                    threads: 1,
                },
            },
            PeerMsg::HasToolchain {
                id: 6,
                fingerprint: [1; 32],
                toolchain: tc_id.clone(),
            },
            PeerMsg::Blob {
                digest: [9; 32],
                offset: 8 << 20,
                enc: Enc::Zstd { raw: 9 },
                data: vec![1, 2, 3],
                last: true,
            },
            PeerMsg::Blobs {
                enc: Enc::Raw,
                items: vec![([1; 32], 1), ([2; 32], 2)],
                data: vec![1, 2, 3],
            },
            PeerMsg::Done,
            PeerMsg::Cancel,
            PeerMsg::Offer {
                list: vec![([1; 32], 7)],
                proofs: vec![([2; 32], [3; 16])],
            },
            PeerMsg::Alive {
                metered: false,
                building: false,
                summary: None,
                relayed: None,
                seq: 0,
                held_us: 0,
            },
            PeerMsg::Alive {
                seq: 7,
                held_us: 300,
                metered: true,
                building: true,
                summary: Some(Box::new(crate::farm::Summary {
                    host: "mac".into(),
                    cpu_cores: Some(vec![1, 2]),
                    ..crate::farm::Summary::default()
                })),
                relayed: Some(vec![crate::farm::Summary::default()]),
            },
            PeerMsg::Farm {
                id: 9,
                req: crate::farm::FarmRequest::Act {
                    action: crate::farm::Action::Serve(false),
                    by: "mac".into(),
                    from: "mmrc top, pid 7".into(),
                },
            },
            PeerMsg::Farm {
                id: 10,
                req: crate::farm::FarmRequest::Log { lines: 50 },
            },
        ] {
            roundtrip(&m);
        }
        let welcome = Welcome {
            metered: false,
            takes_commands: true,
            vpn: Default::default(),
            direct: Default::default(),
            protocol: PEER_PROTOCOL,
            version: "1.0.0".into(),
            node: [5; 16],
            host_triple: "aarch64-apple-darwin".into(),
            runs: vec!["x86_64-apple-darwin".into()],
            cores: 16,
            slots: 14,
            link: Some(link),
            toolchains: vec![
                ToolchainInfo {
                    id: tc_id.clone(),
                    origin: ToolchainOrigin::Rustup {
                        toolchain: "1.100.1-aarch64-apple-darwin".into(),
                    },
                },
                ToolchainInfo {
                    id: tc_id,
                    origin: ToolchainOrigin::Homebrew {
                        formula: "rust".into(),
                        version: "1.100.1".into(),
                    },
                },
            ],
            developer_dir: Some("/Library/Developer/CommandLineTools".into()),
        };
        for r in [
            PeerReply::Welcome(welcome),
            PeerReply::Refuse(Refusal::Protocol {
                peer: 2,
                build: "b".into(),
                time: 3,
            }),
            PeerReply::Refuse(Refusal::Disabled),
            PeerReply::Refuse(Refusal::NoToolchain([1; 32])),
            PeerReply::Refuse(Refusal::NoClippy),
            PeerReply::Refuse(Refusal::Link {
                local: "clang-1".into(),
                peer: "clang-2".into(),
            }),
            PeerReply::Refuse(Refusal::Busy),
            PeerReply::Refuse(Refusal::ClippyConfig("/home/alice/clippy.toml".into())),
            PeerReply::Load(Load {
                metered: true,
                every_ms: 5000,
                seq: 12,
                rtt_us: 3400,
                farm: [9; 32],
                pin_needed: true,
                slots_total: 14,
                slots_in_use: 3,
                queued: 2,
                others_waiting: Some(1),
                served_jobs_running: 1,
                free: 11,
                mem_headroom_mb: 9000,
                summary: Some(Box::new(crate::farm::Summary {
                    host_triple: "x86_64-unknown-linux-gnu".into(),
                    ..crate::farm::Summary::default()
                })),
                relayed: None,
            }),
            PeerReply::Farm {
                id: 9,
                reply: crate::farm::FarmReply::Details(Box::new(crate::farm::Details {
                    jobs: vec![crate::farm::JobRow {
                        target: String::new(),
                        krate: "core".into(),
                        origin: "mac:core".into(),
                        ..crate::farm::JobRow::default()
                    }],
                    ..crate::farm::Details::default()
                })),
            },
            PeerReply::Farm {
                id: 10,
                reply: crate::farm::FarmReply::Refused("view-only".into()),
            },
            PeerReply::Heartbeat,
            PeerReply::Manifests {
                id: 3,
                list: vec![entry.manifest.clone()],
            },
            PeerReply::EntryReply {
                id: 4,
                entry: Some(entry),
            },
            PeerReply::EntryReply { id: 5, entry: None },
            PeerReply::ToolchainAnswer {
                id: 6,
                have: true,
                link_tools: vec![[2; 32], [3; 32]],
            },
            PeerReply::Need(vec![([1; 32], 0), ([2; 32], 4 << 20)]),
            PeerReply::Ready { queued_us: 7 },
            PeerReply::Stdout(b"{}\n".to_vec()),
            PeerReply::Stderr(b"warning\n".to_vec()),
            PeerReply::Rmeta {
                path: "/t/debug/deps/libx.rmeta".into(),
                dep_info: b"x: a.rs\n".to_vec(),
                size: 20,
                enc: Enc::Raw,
                data: vec![0; 10],
            },
            PeerReply::RmetaMore {
                enc: Enc::Raw,
                data: vec![1; 10],
            },
            PeerReply::Exit { code: 1 },
            PeerReply::Outputs(vec![RemoteOutput {
                path: "/t/debug/deps/libx.rlib".into(),
                digest: [2; 32],
                executable: false,
                size: 10,
                within: None,
            }]),
            PeerReply::Discarded("scratch path in libx.rlib".into()),
            PeerReply::Blob {
                digest: [3; 32],
                offset: 0,
                enc: Enc::Raw,
                data: vec![],
                last: true,
            },
            PeerReply::Blobs {
                enc: Enc::Zstd { raw: 3 },
                items: vec![([1; 32], 3)],
                data: vec![1, 2],
            },
            PeerReply::BlobMissing([4; 32]),
            PeerReply::Unexpected("Job".into()),
        ] {
            roundtrip(&r);
        }
    }

    /// The coordination frames, each with its id (without `Entry` or `DepInfo` values,
    /// which other tasks change).
    #[test]
    fn coordination_frames_roundtrip() {
        for m in [
            PeerMsg::Lookup {
                id: 1,
                prekey: [1; 32],
            },
            PeerMsg::Get {
                id: 2,
                key: [2; 32],
            },
            PeerMsg::Join {
                id: 3,
                prekey: [3; 32],
                key: [4; 32],
            },
            PeerMsg::Release {
                id: 3,
                stored: true,
            },
            PeerMsg::Release {
                id: 4,
                stored: false,
            },
        ] {
            roundtrip(&m);
        }
        for r in [
            PeerReply::Manifests {
                id: 1,
                list: vec![],
            },
            PeerReply::EntryReply { id: 2, entry: None },
            PeerReply::Joined {
                id: 3,
                role: JoinRole::Lead,
            },
            PeerReply::Joined {
                id: 4,
                role: JoinRole::Wait,
            },
            PeerReply::Joined {
                id: 5,
                role: JoinRole::NotOwner,
            },
            PeerReply::Finished {
                id: 4,
                holder: Some([9; 16]),
            },
            PeerReply::Finished {
                id: 6,
                holder: None,
            },
        ] {
            roundtrip(&r);
        }
    }

    /// A blob's data is encoded as a sequence of bytes would be: same wire bytes.
    #[test]
    fn blob_data_encodes_as_a_byte_sequence() {
        #[derive(Serialize)]
        struct Seq {
            digest: Digest,
            offset: u64,
            enc: Enc,
            data: Vec<u8>,
            last: bool,
        }
        let data: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
        let ours = postcard::to_stdvec(&PeerReply::Blob {
            digest: [3; 32],
            offset: 7,
            enc: Enc::Raw,
            data: data.clone(),
            last: true,
        })
        .unwrap();
        let seq = postcard::to_stdvec(&Seq {
            digest: [3; 32],
            offset: 7,
            enc: Enc::Raw,
            data,
            last: true,
        })
        .unwrap();
        let tag = postcard::to_stdvec(&PeerReply::BlobMissing([0; 32])).unwrap()[0] - 2;
        assert_eq!(ours[0], tag, "Blob comes two before BlobMissing");
        assert_eq!(&ours[1..], &seq[..]);
    }
}
