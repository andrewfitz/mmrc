//! Test hooks: points where a test makes the daemon wait or act, and
//! overrides of what the daemon measures (link identity, free space, store cap).
//!
//! Product code calls these methods unconditionally. Without the `test-hooks` feature `Hooks`
//! is empty, every method is a no-op or `None`, and nothing can set a hook, so installed
//! binaries contain none.

use crate::remote::linkid::LinkIdentity;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(feature = "test-hooks")]
use std::{collections::HashMap, sync::Mutex};

/// Where a hook can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HookPoint {
    /// A leader's handler, after its rustc succeeded, right before it ingests.
    BeforeIngest,
    /// A leader's handler, after its flight is finished, right before `IngestAck`.
    AfterRetire,
    /// A peer's job server, after rustc exits and before it sends `Outputs`.
    BeforeJobOutput,
    /// A peer's job server, once its rustc has exited, before it reaps it.
    JobRustcDone,
    /// A peer's job session, once its job counts in `served_jobs_running` and before it runs.
    JobStarted,
    /// A peer's job server, once its job's ticket for a token is queued (counted in the
    /// admission's `waiting`) and before it waits.
    JobQueued,
    /// A peer's job server, once its job was told `Ready` and before its rustc runs.
    JobRunning,
    /// A remote leader, after it picked its peer and prepared the job, right before it opens
    /// the job session.
    BeforeOpenJob,
    /// A control session's farm request, on its own thread, before it is answered.
    FarmRequest,
    /// A control session's toolchain ask, on a thread of its own, before it is answered.
    ToolchainAsked,
    /// A follower's handler, after its wait on the flight gave up (its wrapper is gone, or it
    /// is borrowed and its leader queued), before it looks at why.
    FollowerGaveUp,
    /// A follower's handler, after it restored its leader's stored entry, before it delivers.
    FollowerRestored,
    /// A request that found no stored result, right before it joins its unit's flight.
    BeforeJoin,
    /// The thread that asks whether the storage's drive answers, right before it asks: a hook
    /// that blocks is a drive that hangs.
    DriveAsked,
    /// A command that is to run elsewhere, before the files it takes along are read.
    BeforeRunRead,
    /// Such a command, once those files are read and before any is sent.
    BeforeRunSend,
}

/// A hook: run on the daemon's thread at its [`HookPoint`].
pub type HookFn = Arc<dyn Fn() + Send + Sync>;

/// Who owns a pre-key instead of the rendezvous hash (`test-hooks` only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerPick {
    /// This node.
    Me,
    /// This daemon's one configured peer.
    Peer,
    /// That node.
    Node(crate::remote::proto::NodeId),
}

/// A test's owner of a pre-key (`None`: the rendezvous hash decides).
pub type OwnerFn = Arc<dyn Fn(&crate::Digest) -> Option<OwnerPick> + Send + Sync>;

/// Free bytes on the volume holding a store root, standing in for `statvfs`.
pub type FreeBytesFn = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// The hooks of one daemon. Clones share them, so a test can set hooks on a running daemon
/// through `state.opts.hooks`.
#[derive(Clone, Default)]
pub struct Hooks {
    #[cfg(feature = "test-hooks")]
    inner: Arc<Mutex<Inner>>,
}

#[cfg(feature = "test-hooks")]
#[derive(Default)]
struct Inner {
    on: HashMap<HookPoint, HookFn>,
    link_identity: Option<LinkIdentity>,
    free_bytes: Option<FreeBytesFn>,
    cap_bytes: Option<u64>,
    refusal_age: std::time::Duration,
    protocol: Option<u32>,
    peer_protocol: Option<u32>,
    build_time: Option<u64>,
    pause_crate: Option<String>,
    always_send: bool,
    always_offloads: bool,
    speculate_any: bool,
    shared_codegen: bool,
    no_ahead: bool,
    overhead_seed: Option<std::time::Duration>,
    owner: Option<OwnerFn>,
    load_jitter: Option<std::time::Duration>,
    upgrade_runner: Option<Arc<dyn crate::farm::upgrade::Runner>>,
    host: Option<String>,
    host_triple: Option<String>,
    wire_level: Option<i8>,
    path_kinds: HashMap<std::net::SocketAddr, (crate::remote::paths::PathKind, bool)>,
    networks: Option<Vec<crate::net::netid::Network>>,
    stationary: Option<bool>,
    bonjour: Option<PathBuf>,
    vpn_clis: Vec<(crate::net::vpn::Kind, PathBuf)>,
    vpn_ports: Option<Vec<u16>>,
    cache_key_locked: bool,
    unmanaged_under: Option<PathBuf>,
    counts: HashMap<std::borrow::Cow<'static, str>, u64>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hooks")
    }
}

impl Hooks {
    /// Run the hook set for `p`, if any (outside the hooks' lock: a hook may block).
    pub fn fire(&self, p: HookPoint) {
        #[cfg(feature = "test-hooks")]
        {
            let f = self.lock().on.get(&p).cloned();
            if let Some(f) = f {
                f();
            }
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = p;
    }

    /// This machine's link identity as a peer, instead of the one it computes.
    pub fn link_identity(&self) -> Option<LinkIdentity> {
        #[cfg(feature = "test-hooks")]
        return self.lock().link_identity.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Free bytes on the volume holding `root` instead of `statvfs`'s: `None` means no
    /// override, `Some(None)` an unreadable volume.
    pub fn free_bytes(&self, root: &Path) -> Option<Option<u64>> {
        #[cfg(feature = "test-hooks")]
        {
            let f = self.lock().free_bytes.clone();
            f.map(|f| f(root))
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            let _ = root;
            None
        }
    }

    /// Store cap in bytes, instead of the config's.
    pub fn cap_bytes(&self) -> Option<u64> {
        #[cfg(feature = "test-hooks")]
        return self.lock().cap_bytes;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Added to the age of every put refused for free space (zero: none).
    pub fn refusal_age(&self) -> std::time::Duration {
        #[cfg(feature = "test-hooks")]
        return self.lock().refusal_age;
        #[cfg(not(feature = "test-hooks"))]
        std::time::Duration::ZERO
    }

    /// The wrapper protocol this daemon claims in its hello replies, instead of
    /// [`crate::protocol::PROTOCOL_VERSION`] (an older or newer daemon).
    pub fn protocol(&self) -> Option<u32> {
        #[cfg(feature = "test-hooks")]
        return self.lock().protocol;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The peer protocol this daemon claims in its hello replies, instead of
    /// [`crate::remote::proto::PEER_PROTOCOL`] (an older or newer peer).
    pub fn peer_protocol(&self) -> Option<u32> {
        #[cfg(feature = "test-hooks")]
        return self.lock().peer_protocol;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The build time this daemon claims in its hello replies, instead of
    /// [`crate::build_time`] (an older or newer build).
    pub fn build_time(&self) -> Option<u64> {
        #[cfg(feature = "test-hooks")]
        return self.lock().build_time;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Whether a unit goes to a peer whatever its expected compile time and the peer's
    /// overhead (the planner off): tests that decide placement by slots alone, whatever
    /// the machine's load.
    pub fn always_send(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().always_send;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// Whether a cargo command goes to an idle machine though no compile waits here.
    pub fn always_offloads(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().always_offloads;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// Whether compiles' codegen threads draw on the jobserver's FIFO instead of loans of their
    /// own: benches comparing the two.
    pub fn shared_codegen(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().shared_codegen;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// Whether nothing is sent ahead to peers ([`crate::daemon::prefetch`]): measurements
    /// that compare with and without it.
    pub fn no_ahead(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().no_ahead;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// Whether a queued unit may go to a peer speculatively whatever its expected gain: tests
    /// of what happens to a speculative copy, with the planner keeping units here.
    pub fn speculate_any(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().speculate_any;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// An overhead every peer starts with as if measured (a test's inflated sample).
    pub fn overhead_seed(&self) -> Option<std::time::Duration> {
        #[cfg(feature = "test-hooks")]
        return self.lock().overhead_seed;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Count one `what` (tests read it with `counted`): how often the daemon did something a
    /// test bounds, such as computing a link identity.
    pub fn count(&self, what: &'static str) {
        #[cfg(feature = "test-hooks")]
        {
            *self.lock().counts.entry(what.into()).or_default() += 1;
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = what;
    }

    /// Add `n` to `what()`'s count (built only with the test hooks): bytes a session
    /// carried, for the farm's scale test.
    pub fn count_bytes(&self, what: impl FnOnce() -> String, n: impl FnOnce() -> u64) {
        #[cfg(feature = "test-hooks")]
        {
            let (k, n) = (what(), n());
            *self.lock().counts.entry(k.into()).or_default() += n;
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = (what, n);
    }

    /// Whether the daemon looks for compiles outside mmrc, and under which dir only:
    /// `Some(None)`, everywhere. Test daemons look only with `MMRC_TEST_UNMANAGED_UNDER`, and
    /// only under that dir: other tests' compiles run on the same machine.
    pub fn unmanaged_scan(&self) -> Option<Option<PathBuf>> {
        #[cfg(feature = "test-hooks")]
        return self.lock().unmanaged_under.clone().map(Some);
        #[cfg(not(feature = "test-hooks"))]
        Some(None)
    }

    /// The host name this daemon's farm summary gives instead of the machine's (two test
    /// daemons in one process are two machines).
    pub fn host(&self) -> Option<String> {
        #[cfg(feature = "test-hooks")]
        return self.lock().host.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The networks this machine is on, instead of the ones it reads.
    pub fn networks(&self) -> Option<Vec<crate::net::netid::Network>> {
        #[cfg(feature = "test-hooks")]
        return self.lock().networks.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Whether this machine is stationary, instead of what its battery says.
    pub fn stationary(&self) -> Option<bool> {
        #[cfg(feature = "test-hooks")]
        return self.lock().stationary;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// A directory shared by test daemons that stands in for Bonjour.
    pub fn bonjour(&self) -> Option<std::path::PathBuf> {
        #[cfg(feature = "test-hooks")]
        return self.lock().bonjour.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The command of VPN `kind` this daemon runs (`tailscale`, `netbird`, `zerotier-cli`;
    /// test builds run none unless a test names one).
    pub fn vpn_cli(&self, kind: crate::net::vpn::Kind) -> Option<std::path::PathBuf> {
        #[cfg(feature = "test-hooks")]
        return (self.lock().vpn_clis.iter())
            .find(|(k, _)| *k == kind)
            .map(|(_, p)| p.clone());
        #[cfg(not(feature = "test-hooks"))]
        {
            let _ = kind;
            None
        }
    }

    /// The farm ports a machine on a VPN is asked at, instead of this machine's own.
    pub fn vpn_ports(&self) -> Option<Vec<u16>> {
        #[cfg(feature = "test-hooks")]
        return self.lock().vpn_ports.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The zstd level (0: raw) this daemon's remote jobs send their inputs at and ask their
    /// outputs at, whatever the link (`MMRC_TEST_WIRE_LEVEL` for a separately started
    /// daemon).
    pub fn wire_level(&self) -> Option<i8> {
        #[cfg(feature = "test-hooks")]
        return self.lock().wire_level;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The kind of the path to member address `at`, and whether it is metered, as a test
    /// set it (every test address is on 127.0.0.1).
    pub fn path_kind(
        &self,
        at: std::net::SocketAddr,
    ) -> Option<(crate::remote::paths::PathKind, bool)> {
        #[cfg(feature = "test-hooks")]
        return self.lock().path_kinds.get(&at).copied();
        #[cfg(not(feature = "test-hooks"))]
        {
            let _ = at;
            None
        }
    }

    /// The host triple this daemon's farm summary and `Welcome` give instead of its own (the
    /// mixed-farm tests: a Linux peer on a Mac, a peer of another architecture). A separately
    /// started daemon takes its whole host triple from `MMRC_TEST_HOST_TRIPLE`
    /// ([`crate::remote::server::host_triple`]).
    pub fn host_triple(&self) -> Option<String> {
        #[cfg(feature = "test-hooks")]
        return self.lock().host_triple.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// Count one `what()` (built only with the test hooks): [`Hooks::count`] for a key that
    /// names something, such as a crate.
    pub fn count_named(&self, what: impl FnOnce() -> String) {
        #[cfg(feature = "test-hooks")]
        {
            *self.lock().counts.entry(what().into()).or_default() += 1;
        }
        #[cfg(not(feature = "test-hooks"))]
        let _ = what;
    }

    /// Who owns `prekey` instead of the rendezvous hash: `None` without the feature
    /// or an override.
    pub fn owner(&self, prekey: &crate::Digest) -> Option<OwnerPick> {
        #[cfg(feature = "test-hooks")]
        {
            let f = self.lock().owner.clone();
            f.and_then(|f| f(prekey))
        }
        #[cfg(not(feature = "test-hooks"))]
        {
            let _ = prekey;
            None
        }
    }

    /// Each `Load` a control session pushes is delayed by a random time up to this, ramping
    /// up to it over the session's first 60 `Load`s (a session's effective
    /// `peer_stale` adapts from the gaps it has seen, so a jitter past the floor from the
    /// first `Load` would end it before it could).
    pub fn load_jitter(&self) -> Option<std::time::Duration> {
        #[cfg(feature = "test-hooks")]
        return self.lock().load_jitter;
        #[cfg(not(feature = "test-hooks"))]
        None
    }

    /// The cache key's store won't give the key, as a locked Keychain.
    pub fn cache_key_locked(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.lock().cache_key_locked;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    /// What runs this machine's upgrade of itself (tests: never a real `cargo install`).
    pub fn upgrade_runner(&self) -> Option<Arc<dyn crate::farm::upgrade::Runner>> {
        #[cfg(feature = "test-hooks")]
        return self.lock().upgrade_runner.clone();
        #[cfg(not(feature = "test-hooks"))]
        None
    }
}

#[cfg(feature = "test-hooks")]
impl Hooks {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` at `p` (replacing any hook set there).
    pub fn on(&self, p: HookPoint, f: HookFn) -> &Self {
        self.lock().on.insert(p, f);
        self
    }

    /// The counts of everything named `prefix` and more, together.
    pub fn counted_all(&self, prefix: &str) -> u64 {
        let g = self.lock();
        (g.counts.iter())
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(_, n)| n)
            .sum()
    }

    /// How many `what` were counted ([`Hooks::count`]).
    pub fn counted(&self, what: &str) -> u64 {
        self.lock().counts.get(what).copied().unwrap_or(0)
    }

    pub fn set_link_identity(&self, id: LinkIdentity) -> &Self {
        self.lock().link_identity = Some(id);
        self
    }

    pub fn set_free_bytes(&self, f: FreeBytesFn) -> &Self {
        self.lock().free_bytes = Some(f);
        self
    }

    pub fn set_refusal_age(&self, d: std::time::Duration) -> &Self {
        self.lock().refusal_age = d;
        self
    }

    pub fn set_cap_bytes(&self, b: u64) -> &Self {
        self.lock().cap_bytes = Some(b);
        self
    }

    pub fn set_host(&self, h: &str) -> &Self {
        self.lock().host = Some(h.to_string());
        self
    }

    pub fn set_networks(&self, n: Vec<crate::net::netid::Network>) -> &Self {
        self.lock().networks = Some(n);
        self
    }

    pub fn set_stationary(&self, on: bool) -> &Self {
        self.lock().stationary = Some(on);
        self
    }

    pub fn set_bonjour(&self, dir: &Path) -> &Self {
        self.lock().bonjour = Some(dir.to_path_buf());
        self
    }

    pub fn set_vpn_cli(&self, kind: crate::net::vpn::Kind, cli: &Path) -> &Self {
        let mut g = self.lock();
        g.vpn_clis.retain(|(k, _)| *k != kind);
        g.vpn_clis.push((kind, cli.to_path_buf()));
        drop(g);
        self
    }

    pub fn set_vpn_ports(&self, ports: &[u16]) -> &Self {
        self.lock().vpn_ports = Some(ports.to_vec());
        self
    }

    pub fn set_host_triple(&self, t: &str) -> &Self {
        self.lock().host_triple = Some(t.to_string());
        self
    }

    pub fn set_wire_level(&self, level: i8) -> &Self {
        self.lock().wire_level = Some(level);
        self
    }

    pub fn set_path_kind(
        &self,
        at: std::net::SocketAddr,
        kind: crate::remote::paths::PathKind,
        metered: bool,
    ) -> &Self {
        self.lock().path_kinds.insert(at, (kind, metered));
        self
    }

    pub fn set_upgrade_runner(&self, r: Arc<dyn crate::farm::upgrade::Runner>) -> &Self {
        self.lock().upgrade_runner = Some(r);
        self
    }

    pub fn set_peer_protocol(&self, v: u32) -> &Self {
        self.lock().peer_protocol = Some(v);
        self
    }

    pub fn set_build_time(&self, t: u64) -> &Self {
        self.lock().build_time = Some(t);
        self
    }

    pub fn set_protocol(&self, v: u32) -> &Self {
        self.lock().protocol = Some(v);
        self
    }

    /// Who owns each pre-key, instead of the rendezvous hash.
    pub fn set_owner(&self, f: OwnerFn) -> &Self {
        self.lock().owner = Some(f);
        self
    }

    /// Lock (or unlock) the cache key's store ([`Hooks::cache_key_locked`]).
    pub fn set_cache_key_locked(&self, locked: bool) -> &Self {
        self.lock().cache_key_locked = locked;
        self
    }

    pub fn set_always_send(&self) -> &Self {
        self.lock().always_send = true;
        self
    }

    /// A request handler whose `--crate-name` is the one set hangs (an hour) right after it
    /// is counted, making no progress: the watchdog's case.
    pub fn pause_request(&self, args: &[String]) {
        let Some(name) = self.lock().pause_crate.clone() else {
            return;
        };
        let named = args
            .windows(2)
            .any(|w| w[0] == "--crate-name" && w[1] == name);
        if named {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }

    /// For separately started daemons, from doc-hidden environment variables (`getenv` reads
    /// one):
    /// - `MMRC_TEST_LINK_CC`: this machine's link identity as a peer, with this `cc`;
    /// - `MMRC_TEST_JOB_OUTPUT_MARKER`: at [`HookPoint::BeforeJobOutput`], write this file,
    ///   then hang (a peer that stops mid-job);
    /// - `MMRC_TEST_PROTOCOL`: the wrapper protocol claimed in hello replies;
    /// - `MMRC_TEST_PEER_PROTOCOL`: the peer protocol claimed in hello replies;
    /// - `MMRC_TEST_PAUSE_CRATE`: requests for this crate hang in their handler;
    /// - `MMRC_TEST_ALWAYS_SEND`: [`Hooks::always_send`] (not with `0`);
    /// - `MMRC_TEST_ALWAYS_OFFLOAD`: [`Hooks::always_offloads`] (not with `0`);
    /// - `MMRC_TEST_DRIVE_HANGS=<file>`: the storage's drive hangs while this file exists
    ///   ([`HookPoint::DriveAsked`], [`HookPoint::BeforeRunRead`]);
    /// - `MMRC_TEST_MOVES=<file>`: at [`HookPoint::BeforeRunSend`], the file its first line names
    ///   is removed, or has the lines after it put in it; then `<file>` is removed;
    /// - `MMRC_TEST_PEER_OVERHEAD_MS`: [`Hooks::overhead_seed`];
    /// - `MMRC_TEST_SPECULATE_ANY`: [`Hooks::speculate_any`] (not with `0`);
    /// - `MMRC_TEST_SHARED_CODEGEN`: [`Hooks::shared_codegen`] (not with `0`);
    /// - `MMRC_TEST_NO_AHEAD`: [`Hooks::no_ahead`] (not with `0`);
    /// - `MMRC_TEST_JOB_PARK=<p>`: the first job to reach [`HookPoint::BeforeJobOutput`]
    ///   parks there ([`park_once`]), holding its serve slot;
    /// - `MMRC_TEST_PAUSE_BEFORE_JOB=<p>`: the first remote leader to reach
    ///   [`HookPoint::BeforeOpenJob`] parks there ([`park_once`]);
    /// - `MMRC_TEST_ARMED=<file>`: the three above do nothing until this file exists (a test's
    ///   warm-up build may send units too);
    /// - `MMRC_TEST_OWNER`: `self` (this node owns every pre-key) or `peer` (its one peer
    ///   does) ([`Hooks::owner`]);
    /// - `MMRC_TEST_LOAD_JITTER_MS`: [`Hooks::load_jitter`];
    /// - `MMRC_TEST_TAILSCALE`, `MMRC_TEST_NETBIRD`, `MMRC_TEST_ZEROTIER`: [`Hooks::vpn_cli`];
    /// - `MMRC_TEST_VPN_PORTS`: [`Hooks::vpn_ports`], comma separated.
    /// - `MMRC_TEST_CACHE_KEY_LOCKED`: [`Hooks::cache_key_locked`] (not with `0`).
    /// - `MMRC_TEST_UNMANAGED_UNDER`: [`Hooks::unmanaged_scan`].
    pub fn from_env(getenv: &dyn Fn(&str) -> Option<String>) -> Hooks {
        let h = Hooks::default();
        if let Some(cc) = getenv("MMRC_TEST_LINK_CC")
            && let Some((_, mut id)) = crate::remote::platform::current().peer_link_identity(None)
        {
            id.cc = cc;
            h.set_link_identity(id);
        }
        let armed = getenv("MMRC_TEST_ARMED").map(PathBuf::from);
        let armed = move || armed.as_ref().is_none_or(|f| f.exists());
        if let Some(marker) = getenv("MMRC_TEST_JOB_OUTPUT_MARKER") {
            let armed = armed.clone();
            h.on(
                HookPoint::BeforeJobOutput,
                Arc::new(move || {
                    if !armed() {
                        return;
                    }
                    let _ = std::fs::write(&marker, b"");
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }),
            );
        }
        for (var, point) in [
            ("MMRC_TEST_JOB_PARK", HookPoint::BeforeJobOutput),
            ("MMRC_TEST_PAUSE_BEFORE_JOB", HookPoint::BeforeOpenJob),
        ] {
            if let Some(p) = getenv(var) {
                let p = PathBuf::from(p);
                let armed = armed.clone();
                h.on(
                    point,
                    Arc::new(move || {
                        if armed() {
                            park_once(&p);
                        }
                    }),
                );
            }
        }
        if let Some(f) = getenv("MMRC_TEST_DRIVE_HANGS").map(PathBuf::from) {
            let hangs: HookFn = Arc::new(move || {
                while f.exists() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            h.on(HookPoint::DriveAsked, hangs.clone());
            h.on(HookPoint::BeforeRunRead, hangs);
        }
        if let Some(f) = getenv("MMRC_TEST_MOVES").map(PathBuf::from) {
            let moves: HookFn = Arc::new(move || {
                let Ok(says) = std::fs::read_to_string(&f) else {
                    return;
                };
                let _ = match says.split_once('\n') {
                    Some((p, text)) => std::fs::write(p, text),
                    None => std::fs::remove_file(says),
                };
                let _ = std::fs::remove_file(&f);
            });
            h.on(HookPoint::BeforeRunSend, moves);
        }
        if let Some(v) = getenv("MMRC_TEST_PROTOCOL").and_then(|v| v.trim().parse().ok()) {
            h.set_protocol(v);
        }
        // It stands for an older or newer build, which the daemon it hands over to is not.
        h.lock().peer_protocol = getenv("MMRC_TEST_PEER_PROTOCOL")
            .filter(|_| crate::daemon::handoff::predecessor().is_none())
            .and_then(|v| v.trim().parse().ok());
        h.lock().pause_crate = getenv("MMRC_TEST_PAUSE_CRATE");
        h.lock().always_send = getenv("MMRC_TEST_ALWAYS_SEND").is_some_and(|v| v != "0");
        h.lock().always_offloads = getenv("MMRC_TEST_ALWAYS_OFFLOAD").is_some_and(|v| v != "0");
        h.lock().speculate_any = getenv("MMRC_TEST_SPECULATE_ANY").is_some_and(|v| v != "0");
        h.lock().shared_codegen = getenv("MMRC_TEST_SHARED_CODEGEN").is_some_and(|v| v != "0");
        h.lock().no_ahead = getenv("MMRC_TEST_NO_AHEAD").is_some_and(|v| v != "0");
        h.lock().overhead_seed = getenv("MMRC_TEST_PEER_OVERHEAD_MS")
            .and_then(|v| v.trim().parse().ok())
            .map(std::time::Duration::from_millis);
        let pick = match getenv("MMRC_TEST_OWNER").as_deref().map(str::trim) {
            Some("self") => Some(OwnerPick::Me),
            Some("peer") => Some(OwnerPick::Peer),
            _ => None,
        };
        if let Some(p) = pick {
            h.set_owner(Arc::new(move |_| Some(p)));
        }
        h.lock().cache_key_locked = getenv("MMRC_TEST_CACHE_KEY_LOCKED").is_some_and(|v| v != "0");
        h.lock().load_jitter = getenv("MMRC_TEST_LOAD_JITTER_MS")
            .and_then(|v| v.trim().parse().ok())
            .map(std::time::Duration::from_millis);
        for (var, kind) in [
            ("MMRC_TEST_TAILSCALE", crate::net::vpn::Kind::Tailscale),
            ("MMRC_TEST_NETBIRD", crate::net::vpn::Kind::NetBird),
            ("MMRC_TEST_ZEROTIER", crate::net::vpn::Kind::ZeroTier),
        ] {
            if let Some(p) = getenv(var) {
                h.set_vpn_cli(kind, Path::new(&p));
            }
        }
        h.lock().unmanaged_under = getenv("MMRC_TEST_UNMANAGED_UNDER").map(PathBuf::from);
        h.lock().vpn_ports = getenv("MMRC_TEST_VPN_PORTS")
            .map(|v| v.split(',').filter_map(|p| p.trim().parse().ok()).collect());
        h
    }
}

/// The first caller writes `marker`, then waits for `<marker>.go` ([`wait_go`]); later callers
/// (the marker is there) go on at once.
#[cfg(feature = "test-hooks")]
pub fn park_once(marker: &Path) {
    static PARKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    {
        let mut p = PARKED.lock().unwrap_or_else(|e| e.into_inner());
        if p.iter().any(|m| m == marker) {
            return;
        }
        p.push(marker.to_path_buf());
    }
    let _ = std::fs::write(marker, b"");
    let mut go = marker.as_os_str().to_owned();
    go.push(".go");
    wait_go(Path::new(&go));
}

/// Wait until the test lets this process go on through `go`: on Unix, until it opens the FIFO
/// `go` (which must exist) for writing, with no timer; on Windows, until the file `go` exists.
#[cfg(feature = "test-hooks")]
pub fn wait_go(go: &Path) {
    #[cfg(unix)]
    {
        let _ = std::fs::File::open(go);
    }
    #[cfg(windows)]
    while !go.exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Set by the integration-test harness to the temp roots (a `PATH`-style list) that every
/// mmrc it runs must keep its state under: see [`outside_test_roots`].
#[cfg(feature = "test-hooks")]
pub const TEST_ROOTS_VAR: &str = "MMRC_TEST_ROOTS";

/// The variables that place the user's state: mmrc's state dir, config and socket, the
/// service files and agent instructions under `HOME`, Windows's `APPDATA` and `LOCALAPPDATA`
/// (the config and the default state dir), the cargo home, and zsh's login profile
/// (`ZDOTDIR`, where setup and uninstall edit the PATH block).
#[cfg(feature = "test-hooks")]
const STATE_VARS: [&str; 12] = [
    "HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "ZDOTDIR",
    "CARGO_HOME",
    "MMRC_DIR",
    "MMRC_CONFIG",
    "MMRC_SOCKET",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// With [`TEST_ROOTS_VAR`] set, the first state variable of `getenv` ([`STATE_VARS`]; `HOME`
/// must be set) whose path is not inside one of those roots, as `NAME=path`. `None` when all
/// are inside, or when the variable is not set (not run by the harness).
#[cfg(feature = "test-hooks")]
pub fn outside_test_roots(getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Option<String> {
    let roots: Vec<PathBuf> = std::env::split_paths(&getenv(TEST_ROOTS_VAR)?)
        .filter(|r| r.is_absolute())
        .flat_map(|r| {
            let canonical = r.canonicalize().ok();
            [Some(r), canonical]
        })
        .flatten()
        .collect();
    let under = |p: &Path| roots.iter().any(|r| p.starts_with(r));
    let inside = |p: &Path| {
        p.is_absolute()
            && !p.components().any(|c| c == std::path::Component::ParentDir)
            && (under(p) || p.canonicalize().is_ok_and(|c| under(&c)))
    };
    if getenv("HOME").is_none_or(|h| h.is_empty()) {
        return Some("HOME= (unset)".to_string());
    }
    STATE_VARS.iter().find_map(|k| {
        let v = PathBuf::from(getenv(k).filter(|v| !v.is_empty())?);
        (!inside(&v)).then(|| format!("{k}={}", v.display()))
    })
}

/// A `test-hooks` mmrc run by the harness ([`TEST_ROOTS_VAR`] set) whose environment
/// points outside the test's temp roots exits at once, before it reads or writes anything:
/// no test may touch a developer's real state (`HOME`, config, state dir, cargo home).
#[cfg(feature = "test-hooks")]
pub fn guard_test_roots() {
    if let Some(bad) = outside_test_roots(&|k| std::env::var_os(k)) {
        eprintln!(
            "mmrc (test-hooks build): {bad} is outside the test's temp roots ({}): \
             refusing to run, so no test touches real state",
            std::env::var_os(TEST_ROOTS_VAR)
                .unwrap_or_default()
                .to_string_lossy()
        );
        std::process::exit(70);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without `test-hooks` nothing can set a hook: every method is a no-op or `None`.
    #[cfg(not(feature = "test-hooks"))]
    #[test]
    fn hooks_are_noops_without_feature() {
        let h = Hooks::default();
        assert_eq!(h.cap_bytes(), None);
        h.fire(HookPoint::BeforeIngest);
        h.fire(HookPoint::AfterRetire);
        h.fire(HookPoint::BeforeJobOutput);
        assert_eq!(h.link_identity(), None);
        assert_eq!(h.free_bytes(std::path::Path::new("/")), None);
        assert_eq!(h.protocol(), None);
        assert_eq!(std::mem::size_of::<Hooks>(), 0);
        assert_eq!(format!("{h:?}"), "Hooks");
    }

    /// Hooks set through one clone are seen through every other, and fire where they are set.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn hooks_shared_by_clones_and_fired_at_their_point() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let h = Hooks::default();
        let seen = h.clone();
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        h.on(
            HookPoint::BeforeIngest,
            Arc::new(move || {
                m.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .set_cap_bytes(7)
        .set_free_bytes(Arc::new(|p| (p == Path::new("/full")).then_some(0)));
        seen.fire(HookPoint::AfterRetire);
        assert_eq!(n.load(Ordering::SeqCst), 0);
        seen.fire(HookPoint::BeforeIngest);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        assert_eq!(seen.cap_bytes(), Some(7));
        assert_eq!(seen.free_bytes(Path::new("/full")), Some(Some(0)));
        assert_eq!(seen.free_bytes(Path::new("/other")), Some(None));
        assert_eq!(Hooks::default().free_bytes(Path::new("/full")), None);
    }

    /// The harness guard: with `MMRC_TEST_ROOTS` set, every state variable must lie inside
    /// one of the roots, and `HOME` must be set; without it nothing is checked.
    #[cfg(unix)]
    #[cfg(feature = "test-hooks")]
    #[test]
    fn state_outside_test_roots_is_refused() {
        let check = |vars: &[(&str, &str)]| {
            let env: HashMap<String, std::ffi::OsString> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.into()))
                .collect();
            outside_test_roots(&|k| env.get(k).cloned())
        };
        let roots = ("MMRC_TEST_ROOTS", "/t/a:/t/b");
        assert_eq!(
            check(&[("HOME", "/home/alice")]),
            None,
            "not under the harness"
        );
        assert_eq!(
            check(&[roots, ("HOME", "/t/a/h"), ("MMRC_DIR", "/t/b/s")]),
            None
        );
        assert_eq!(
            check(&[
                roots,
                ("HOME", "/t/a/h"),
                ("XDG_CONFIG_HOME", "/home/alice/.config")
            ]),
            Some("XDG_CONFIG_HOME=/home/alice/.config".to_string())
        );
        // zsh's login profile, where setup and uninstall edit the PATH block.
        assert_eq!(
            check(&[roots, ("HOME", "/t/a/h"), ("ZDOTDIR", "/home/alice/.zsh")]),
            Some("ZDOTDIR=/home/alice/.zsh".to_string())
        );
        assert_eq!(
            check(&[roots, ("HOME", "/home/alice")]),
            Some("HOME=/home/alice".to_string())
        );
        assert_eq!(
            check(&[roots, ("HOME", "/t/a/../../home/alice")]),
            Some("HOME=/t/a/../../home/alice".to_string())
        );
        assert_eq!(
            check(&[roots, ("HOME", "rel")]),
            Some("HOME=rel".to_string())
        );
        assert_eq!(check(&[roots]), Some("HOME= (unset)".to_string()));
        assert_eq!(check(&[roots, ("HOME", "/t/a"), ("CARGO_HOME", "")]), None);
    }

    /// A daemon run as a separate process takes its hooks from doc-hidden variables.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn hooks_from_env() {
        let td = tempfile::tempdir().unwrap();
        let none = Hooks::from_env(&|_| None);
        assert_eq!(none.link_identity(), None);
        let marker = td.path().join("job-output.marker");
        let env: HashMap<&str, String> = HashMap::from([
            ("MMRC_TEST_LINK_CC", "clang 1.0".to_string()),
            (
                "MMRC_TEST_JOB_OUTPUT_MARKER",
                marker.to_str().unwrap().to_string(),
            ),
            ("MMRC_TEST_PROTOCOL", "1".to_string()),
            ("MMRC_TEST_PEER_PROTOCOL", "0".to_string()),
            ("MMRC_TEST_TAILSCALE", "/fake/tailscale".to_string()),
            ("MMRC_TEST_ZEROTIER", "/fake/zerotier-cli".to_string()),
            ("MMRC_TEST_VPN_PORTS", "5000, 6000".to_string()),
        ]);
        let h = Hooks::from_env(&|k| env.get(k).cloned());
        use crate::net::vpn::Kind;
        assert_eq!(
            h.vpn_cli(Kind::Tailscale),
            Some(PathBuf::from("/fake/tailscale"))
        );
        assert_eq!(
            h.vpn_cli(Kind::ZeroTier),
            Some(PathBuf::from("/fake/zerotier-cli"))
        );
        assert_eq!(h.vpn_cli(Kind::NetBird), None);
        assert_eq!(h.vpn_ports(), Some(vec![5000, 6000]));
        assert_eq!(none.vpn_cli(Kind::Tailscale), None);
        assert_eq!(none.vpn_ports(), None);
        assert_eq!(h.protocol(), Some(1));
        assert_eq!(none.protocol(), None);
        assert_eq!(none.owner(&[1; 32]), None);
        let owned = |v: &str| {
            let env = HashMap::from([("MMRC_TEST_OWNER", v.to_string())]);
            Hooks::from_env(&|k| env.get(k).cloned()).owner(&[1; 32])
        };
        assert_eq!(owned("self"), Some(OwnerPick::Me));
        assert_eq!(owned("peer"), Some(OwnerPick::Peer));
        assert_eq!(owned("other"), None);
        assert_eq!(h.peer_protocol(), Some(0));
        assert_eq!(none.peer_protocol(), None);
        // `MMRC_TEST_LINK_CC` replaces only the cc of this machine's link identity.
        assert_eq!(
            h.link_identity(),
            crate::remote::platform::current()
                .peer_link_identity(None)
                .map(|(_, mut id)| {
                    id.cc = "clang 1.0".into();
                    id
                })
        );
        // The job-output hook writes its marker, then hangs (here on a thread left behind).
        std::thread::spawn(move || h.fire(HookPoint::BeforeJobOutput));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !marker.exists() {
            assert!(std::time::Instant::now() < deadline, "marker never written");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
