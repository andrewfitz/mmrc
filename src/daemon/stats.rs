//! Daemon counters.

use crate::daemon::procwatch::StallCause;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Why a compile went straight to rustc, uncached. A fixed set, so `stats.json` has bounded keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassthroughReason {
    /// `-C incremental`.
    Incremental,
    /// The crate is in the config's `local_only`.
    LocalOnly,
    /// Packed split debuginfo (`-C split-debuginfo=packed`, or an Apple target's default):
    /// the `.dSYM` / `.dwp` is not an output we store.
    PackedDebuginfo,
    /// An option writes files beside the outputs (`-C save-temps`, `-Z self-profile`, ...),
    /// which are not stored.
    SideFiles,
    /// A `RUSTC_WORKSPACE_WRAPPER` other than clippy-driver.
    WorkspaceWrapper,
    /// No dep-info is emitted (nothing to key the compile's inputs by).
    NoDepInfo,
    /// The command line, or what it writes, can't be worked out.
    Unparseable,
    /// A flag mmrc does not know.
    UnknownFlag,
    /// Output to stdout (`-o -`, `--print`).
    Stdout,
    /// The request carried `MMRC_DISABLE=1`. mmrc's wrapper never sends one (it runs
    /// plain rustc without asking), so compiles under that switch are not counted here.
    Disabled,
    /// The configured storage folder is missing (its drive unplugged): nothing is cached until
    /// it is back.
    StorageMissing,
}

impl PassthroughReason {
    /// Every reason, in index order.
    pub const ALL: [PassthroughReason; 11] = [
        PassthroughReason::Incremental,
        PassthroughReason::LocalOnly,
        PassthroughReason::PackedDebuginfo,
        PassthroughReason::SideFiles,
        PassthroughReason::WorkspaceWrapper,
        PassthroughReason::NoDepInfo,
        PassthroughReason::Unparseable,
        PassthroughReason::UnknownFlag,
        PassthroughReason::Stdout,
        PassthroughReason::Disabled,
        PassthroughReason::StorageMissing,
    ];

    /// The reason's key in `stats.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            PassthroughReason::Incremental => "incremental",
            PassthroughReason::LocalOnly => "local_only",
            PassthroughReason::PackedDebuginfo => "packed_debuginfo",
            PassthroughReason::SideFiles => "side_files",
            PassthroughReason::WorkspaceWrapper => "workspace_wrapper",
            PassthroughReason::NoDepInfo => "no_dep_info",
            PassthroughReason::Unparseable => "unparseable",
            PassthroughReason::UnknownFlag => "unknown_flag",
            PassthroughReason::Stdout => "stdout",
            PassthroughReason::Disabled => "disabled",
            PassthroughReason::StorageMissing => "storage_missing",
        }
    }
}

/// Why a remote compile ended in a local one. A fixed set, so `stats.json` has bounded keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackReason {
    /// No connection to the peer.
    Connect,
    /// The peer refused the job.
    Refuse,
    /// The peer has no toolchain with this fingerprint.
    Toolchain,
    /// An input changed while the job ran.
    Changed,
    /// The remote rustc exited non-zero.
    Exit,
    /// An output failed the path scan.
    Scan,
    /// The peer went silent.
    Silence,
    /// Transferring inputs or outputs failed.
    Transfer,
}

impl FallbackReason {
    /// Every reason, in index order.
    pub const ALL: [FallbackReason; 8] = [
        FallbackReason::Connect,
        FallbackReason::Refuse,
        FallbackReason::Toolchain,
        FallbackReason::Changed,
        FallbackReason::Exit,
        FallbackReason::Scan,
        FallbackReason::Silence,
        FallbackReason::Transfer,
    ];

    /// The reason's key in `stats.json`.
    pub fn as_str(self) -> &'static str {
        match self {
            FallbackReason::Connect => "connect",
            FallbackReason::Refuse => "refuse",
            FallbackReason::Toolchain => "toolchain",
            FallbackReason::Changed => "changed",
            FallbackReason::Exit => "exit",
            FallbackReason::Scan => "scan",
            FallbackReason::Silence => "silence",
            FallbackReason::Transfer => "transfer",
        }
    }
}

/// A counter kind in [`Stats`], and its value in [`StatsSnapshot`].
pub trait Counter: Default {
    type Value: Serialize + DeserializeOwned + Default + Clone + std::fmt::Debug + PartialEq;
    /// The current value.
    fn read(&self) -> Self::Value;
    /// Put what it counted, as counts that add up across daemons, in `out`: under `name`, or
    /// `name.key` for each key. Nothing for a value that is not such a count.
    fn tally(&self, _name: &str, _out: &mut BTreeMap<String, u64>) {}
    /// Add what `t` holds for it ([`Counter::tally`]'s names).
    fn add_tally(&self, _name: &str, _t: &BTreeMap<String, u64>) {}
}

impl Counter for AtomicU64 {
    type Value = u64;
    fn read(&self) -> u64 {
        self.load(Ordering::Relaxed)
    }
    fn tally(&self, name: &str, out: &mut BTreeMap<String, u64>) {
        out.insert(name.to_string(), self.read());
    }
    fn add_tally(&self, name: &str, t: &BTreeMap<String, u64>) {
        if let Some(&n) = t.get(name) {
            self.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// `name.key`: a key's name in a tally.
fn keyed(name: &str, key: &str) -> String {
    format!("{name}.{key}")
}

impl Counter for AtomicU32 {
    type Value = u32;
    fn read(&self) -> u32 {
        self.load(Ordering::Relaxed)
    }
}

impl Counter for Mutex<BTreeMap<String, u64>> {
    type Value = BTreeMap<String, u64>;
    fn read(&self) -> BTreeMap<String, u64> {
        self.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    fn tally(&self, name: &str, out: &mut BTreeMap<String, u64>) {
        for (k, n) in self.read() {
            out.insert(keyed(name, &k), n);
        }
    }
    fn add_tally(&self, name: &str, t: &BTreeMap<String, u64>) {
        let prefix = keyed(name, "");
        let mut g = self.lock().unwrap_or_else(|p| p.into_inner());
        for (k, n) in t.range(prefix.clone()..) {
            let Some(key) = k.strip_prefix(&prefix) else {
                break;
            };
            *g.entry(key.to_string()).or_default() += n;
        }
    }
}

/// A fixed set of reasons, counted by [`ByReason`].
pub trait Reason: Copy + std::fmt::Debug + 'static {
    /// Every reason, in index order.
    const ALL: &'static [Self];
    /// The reason's index in [`Reason::ALL`].
    fn index(self) -> usize;
    /// The reason's key in `stats.json`.
    fn key(self) -> &'static str;
}

impl Reason for PassthroughReason {
    const ALL: &'static [Self] = &PassthroughReason::ALL;
    fn index(self) -> usize {
        self as usize
    }
    fn key(self) -> &'static str {
        self.as_str()
    }
}

impl Reason for StallCause {
    const ALL: &'static [Self] = &StallCause::ALL;
    fn index(self) -> usize {
        self as usize
    }
    fn key(self) -> &'static str {
        self.as_str()
    }
}

impl Reason for FallbackReason {
    const ALL: &'static [Self] = &FallbackReason::ALL;
    fn index(self) -> usize {
        self as usize
    }
    fn key(self) -> &'static str {
        self.as_str()
    }
}

/// One counter per reason of `R`; its snapshot has a key per reason (bounded keys).
#[derive(Debug)]
pub struct ByReason<R: Reason> {
    counts: Vec<AtomicU64>,
    reason: PhantomData<R>,
}

impl<R: Reason> Default for ByReason<R> {
    fn default() -> Self {
        ByReason {
            counts: R::ALL.iter().map(|_| AtomicU64::new(0)).collect(),
            reason: PhantomData,
        }
    }
}

impl<R: Reason> ByReason<R> {
    /// Count one `r`.
    pub fn bump(&self, r: R) {
        self.counts[r.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// How many `r` were counted.
    pub fn get(&self, r: R) -> u64 {
        self.counts[r.index()].load(Ordering::Relaxed)
    }
}

impl<R: Reason> Counter for ByReason<R> {
    type Value = BTreeMap<String, u64>;
    fn read(&self) -> BTreeMap<String, u64> {
        R::ALL
            .iter()
            .map(|&r| (r.key().to_string(), self.get(r)))
            .collect()
    }
    fn tally(&self, name: &str, out: &mut BTreeMap<String, u64>) {
        for &r in R::ALL {
            out.insert(keyed(name, r.key()), self.get(r));
        }
    }
    fn add_tally(&self, name: &str, t: &BTreeMap<String, u64>) {
        for &r in R::ALL {
            if let Some(&n) = t.get(&keyed(name, r.key())) {
                self.counts[r.index()].fetch_add(n, Ordering::Relaxed);
            }
        }
    }
}

/// A counter the daemon never counts: what the wrapper events (`<dir>/wrapper-events`, the
/// single source) tally, summed in by `State::stats_snapshot`. Read here, it is
/// the value's default.
#[derive(Debug)]
pub struct FromEvents<V>(PhantomData<V>);

impl<V> Default for FromEvents<V> {
    fn default() -> Self {
        FromEvents(PhantomData)
    }
}

impl<V> Counter for FromEvents<V>
where
    V: Serialize + DeserializeOwned + Default + Clone + std::fmt::Debug + PartialEq,
{
    type Value = V;
    fn read(&self) -> V {
        V::default()
    }
}

/// A counter admission keeps (`Admission::counters`), filled in by `State::stats_snapshot`.
pub type FromAdmission = FromEvents<u64>;

/// The warnings [`crate::log::limited`] suppressed in this process, by kind. Read here,
/// it is the limiter's tally.
#[derive(Debug, Default)]
pub struct LogSuppressed;

impl Counter for LogSuppressed {
    type Value = BTreeMap<String, u64>;
    fn read(&self) -> BTreeMap<String, u64> {
        crate::log::suppressed_all()
    }
}

/// What `now` counts beyond `before` (two [`Stats::tally`]s of one daemon), without the
/// counts that did not grow.
pub fn tally_since(
    now: &BTreeMap<String, u64>,
    before: &BTreeMap<String, u64>,
) -> BTreeMap<String, u64> {
    (now.iter())
        .map(|(k, &n)| {
            (
                k.clone(),
                n.saturating_sub(before.get(k).copied().unwrap_or(0)),
            )
        })
        .filter(|&(_, n)| n > 0)
        .collect()
}

/// Declares every counter once: the [`Stats`] field, its [`StatsSnapshot`] field (the
/// [`Counter::Value`] of its type) and its name in [`COUNTERS`].
macro_rules! stats {
    ($($(#[$doc:meta])* $name:ident: $ty:ty,)*) => {
        /// Monotonic counters reported by the `stats` control message.
        #[derive(Debug, Default)]
        pub struct Stats {
            $($(#[$doc])* pub $name: $ty,)*
        }

        /// The counters at one moment: the `stats` reply and `<dir>/stats.json`.
        #[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
        pub struct StatsSnapshot {
            $($(#[$doc])* pub $name: <$ty as Counter>::Value,)*
        }

        impl Stats {
            /// Current counter values.
            pub fn snapshot(&self) -> StatsSnapshot {
                StatsSnapshot {
                    $($name: self.$name.read(),)*
                }
            }

            /// What the counters that add up across daemons hold now, by name
            /// ([`Counter::tally`]).
            pub fn tally(&self) -> BTreeMap<String, u64> {
                let mut out = BTreeMap::new();
                $(self.$name.tally(stringify!($name), &mut out);)*
                out
            }

            /// Add `t` (a [`Stats::tally`], or the difference of two) to the counters; names
            /// it does not know are left out.
            pub fn add_tally(&self, t: &BTreeMap<String, u64>) {
                $(self.$name.add_tally(stringify!($name), t);)*
            }
        }

        /// Every counter's name (its key in `stats.json`), in declaration order.
        pub const COUNTERS: &[&str] = &[$(stringify!($name)),*];
    };
}

stats! {
    requests: AtomicU64,
    hits: AtomicU64,
    follows: AtomicU64,
    local_cached: AtomicU64,
    local_uncached: AtomicU64,
    /// Every passthrough (see [`Stats::passthrough_reasons`]).
    passthrough: AtomicU64,
    /// Passthroughs by reason.
    passthrough_reasons: ByReason<PassthroughReason>,
    /// Passthroughs of `-C split-debuginfo=packed`.
    passthrough_packed_debuginfo: AtomicU64,
    /// Passthroughs for a `RUSTC_WORKSPACE_WRAPPER`.
    passthrough_workspace_wrapper: AtomicU64,
    store_errors: AtomicU64,
    /// Results not stored because the store's volume is short of free space.
    store_no_room: AtomicU64,
    racy_skips: AtomicU64,
    follower_reruns: AtomicU64,
    /// Followers that asked again because their leader compiled other sources (an edit).
    follower_rekeys: AtomicU64,
    /// Compile time (ms) cache hits and followers saved here ([`crate::daemon::saved`]).
    cpu_ms_saved: AtomicU64,
    /// Connections whose hello named another protocol.
    version_mismatch: AtomicU64,
    /// Compiles keyed dir-bound because the user's own argv remaps a root mmrc would.
    /// Nothing else binds a unit (`key::bound_to_roots`), so this counts every bound compile.
    bound_by_user_remap: AtomicU64,
    /// Units compiled on a peer.
    remote_compiles: AtomicU64,
    /// Units answered from a peer's store.
    remote_hits: AtomicU64,
    /// Units that waited on an identical compile running on a peer.
    remote_waits: AtomicU64,
    /// Remote compiles that ended in a local one (see [`Stats::fallback_reasons`]).
    remote_fallbacks: AtomicU64,
    /// Remote fallbacks by reason.
    fallback_reasons: ByReason<FallbackReason>,
    /// Of the remote fallbacks, those after a session broke and no new one could go on with
    /// the job in time.
    remote_fallbacks_transient: AtomicU64,
    /// Remote compiles that went on over a new session after theirs broke.
    remote_resumed: AtomicU64,
    /// Units waiting here sent to a peer speculatively, keeping their place in the queue.
    speculative_sent: AtomicU64,
    /// Speculative jobs served here that gave their slot up to other work.
    served_preempted: AtomicU64,
    /// Of those, the ones whose copy there finished first.
    speculative_won: AtomicU64,
    /// Of those, the ones whose local copy was the result.
    speculative_lost: AtomicU64,
    /// Speculative jobs kept on their peer when their local queue place got a slot, the copy
    /// there expected to finish first (the slot went to the next waiting unit).
    speculative_kept: AtomicU64,
    /// Speculative jobs cancelled on their peer when their local queue place got a slot.
    speculative_cancelled: AtomicU64,
    /// Plaintext bytes of finished units' outputs sent ahead to peers working in a build.
    sent_ahead: AtomicU64,
    /// Plaintext bytes peers sent ahead into this machine's store.
    received_ahead: AtomicU64,
    /// Units that failed on a peer with compile errors of their own, which were the result:
    /// not compiled here again.
    remote_failures: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    /// Jobs this daemon ran for peers, and how many of them linked.
    served_jobs: AtomicU64,
    served_link_jobs: AtomicU64,
    /// Peers' jobs running here now.
    served_jobs_running: AtomicU32,
    /// Peers' jobs run here, by toolchain fingerprint (first 12 hex digits).
    served_toolchains: Mutex<BTreeMap<String, u64>>,
    /// Store lookups peers made here, and how many found an entry.
    served_lookups: AtomicU64,
    served_hits: AtomicU64,
    /// Compiles wrappers ran through the fallback cap, outside this daemon's admission.
    /// Tallied from `<dir>/wrapper-events` when the counters are read.
    wrapper_fallbacks: FromEvents<u64>,
    /// Wrapper fallbacks by reason (every
    /// [`crate::wrapper::events::WrapperFallback`]; from the wrapper events).
    wrapper_fallback_reasons: FromEvents<BTreeMap<String, u64>>,
    /// Requests that reached a daemon after the one they were sent to went away (from the
    /// wrapper events).
    reconnects: FromEvents<u64>,
    /// Wrapper waits of 5 s or more for a fallback slot (from the wrapper events).
    fallback_cap_waits: FromEvents<u64>,
    /// Connections refused for want of a handler thread (`GiveUp(Overloaded)`).
    spawn_failures: AtomicU64,
    /// Compiles that waited on memory to be admitted (kept by admission).
    memory_waits: FromAdmission,
    /// Jobserver epochs started because a rustc died, maybe holding codegen tokens (kept by
    /// admission).
    rotations_on_death: FromAdmission,
    /// Cargos that died with requests here (kept by admission).
    cargo_deaths: FromAdmission,
    /// Build-script runs, test binaries and rustdoc runs admitted (`Admit`).
    admitted_build_scripts: AtomicU64,
    admitted_tests: AtomicU64,
    admitted_rustdoc: AtomicU64,
    /// `cargo run` binaries the runner ran without admission (from the wrapper events).
    unadmitted_runs: FromEvents<u64>,
    /// Uncached compiles whose wrapper `exec`ed rustc (it reported itself as rustc).
    exec_uncached: AtomicU64,
    /// Workspace units of the `cache-first` mode found in the cache (here or on a peer).
    cache_first_hits: AtomicU64,
    /// Workspace units of the `cache-first` mode the cache missed: compiled here
    /// incrementally, not stored.
    cache_first_misses: AtomicU64,
    /// Workspace units of the `cache-first` mode with population on, seen for the first time
    /// and missed: compiled without incremental and stored ([`crate::daemon::cold`]).
    cache_first_cold: AtomicU64,
    /// Plain `cargo` runs the cargo shim sent through the target-dir pool (from the wrapper
    /// events).
    pool_runs: FromEvents<u64>,
    /// Warnings logged once a minute instead of each time, by kind.
    log_suppressed: LogSuppressed,
    /// Target dirs the janitor reclaimed, and their bytes.
    janitor_reclaimed_dirs: AtomicU64,
    janitor_reclaimed_bytes: AtomicU64,
    /// Temp files and stamps of dead daemons removed from target dirs.
    leftovers_removed: AtomicU64,
    /// Blobs the scrubber found corrupt (removed with their entries).
    scrub_corrupt: AtomicU64,
    /// Times a store's volume went into emergency (under `emergency_free`).
    emergency_entered: AtomicU64,
    /// Eviction passes that stopped because deletes freed almost nothing (shared blocks).
    eviction_stopped_shared: AtomicU64,
    /// Units a peer refused `Busy` (compiles of its own queued, or its store full), built
    /// locally instead. Not fallbacks.
    remote_busy: AtomicU64,
    /// Remote jobs given back, compiled here instead: the peer lacked more than was worth
    /// sending; a slot here freed while sending the rest would have taken longer.
    remote_not_worth: AtomicU64,
    remote_taken_back: AtomicU64,
    /// Notices sent to blocked requests.
    notices: AtomicU64,
    /// Tidy passes run: the watchdog's, and the one after the first build.
    tidy_passes: AtomicU64,
    /// Superseded units the tidy passes pruned.
    tidy_units_pruned: AtomicU64,
    /// Bytes the tidy passes freed: pruned units and reclaimed target dirs.
    tidy_bytes: AtomicU64,
    /// Target dirs the tidy passes reclaimed without disk pressure.
    tidy_dirs_reclaimed: AtomicU64,
    /// Toolchains mmrc installed that the tidy passes uninstalled.
    tidy_toolchains_removed: AtomicU64,
    /// Target dirs a tidy pass left for a held cargo lock or a file in use (retried next pass).
    tidy_skipped_locked: AtomicU64,
    /// Budget passes over the storage folder.
    budget_passes: AtomicU64,
    /// Superseded units budget passes pruned with the folder over its budget.
    budget_units_pruned: AtomicU64,
    /// Workspaces (build dirs, pool slots) budget passes reclaimed.
    budget_dirs_reclaimed: AtomicU64,
    /// Bytes budget passes freed.
    budget_bytes: AtomicU64,
    /// Flight leaders demoted because their rustc stopped or made no CPU progress (by
    /// cause in [`Stats::leader_demotion_causes`]).
    leader_demotions: AtomicU64,
    /// Leader demotions by cause.
    leader_demotion_causes: ByReason<StallCause>,
    /// Followers of a demoted or abandoned flight that became its new leader.
    reelections: AtomicU64,
    /// Compile time (ms) compiles on peers saved here ([`crate::daemon::saved::remote`]).
    remote_ms_saved: AtomicU64,
    /// Compile time (ms) of the jobs this daemon ran for peers.
    served_ms: AtomicU64,
    /// Build-script runs restored from this machine's store ([`crate::daemon::scripts`]).
    script_hits: AtomicU64,
    /// Build-script runs restored from a peer's store.
    script_remote_hits: AtomicU64,
    /// Build-script runs of registry and git packages that found nothing to restore and ran.
    script_misses: AtomicU64,
    /// Runs stored as a first, unverified result.
    script_candidates: AtomicU64,
    /// Runs that matched a stored result made in another `OUT_DIR`: verified, served from
    /// then on.
    script_verified: AtomicU64,
    /// Runs whose result differed from one stored for the same key: that key runs from then on.
    script_nondeterministic: AtomicU64,
    /// Runs not stored: an output names the `OUT_DIR` in a way that can't be moved, or the
    /// script named a path outside the package, the target dir and `CARGO_HOME`.
    script_unstorable: AtomicU64,
    /// Run time (ms) build-script hits saved.
    script_ms_saved: AtomicU64,
    /// Requests that waited for the daemon this one took over from to finish compiling their
    /// unit, then looked in the store again ([`crate::daemon::handoff`]).
    predecessor_waits: AtomicU64,
}

impl Stats {
    /// Count a compile passed through to rustc uncached.
    pub fn passthrough(&self, r: PassthroughReason) {
        self.passthrough.fetch_add(1, Ordering::Relaxed);
        self.passthrough_reasons.bump(r);
        let m1 = match r {
            PassthroughReason::PackedDebuginfo => &self.passthrough_packed_debuginfo,
            PassthroughReason::WorkspaceWrapper => &self.passthrough_workspace_wrapper,
            _ => return,
        };
        m1.fetch_add(1, Ordering::Relaxed);
    }

    /// Count a flight leader demoted for `why`.
    pub fn leader_demoted(&self, why: StallCause) {
        self.leader_demotions.fetch_add(1, Ordering::Relaxed);
        self.leader_demotion_causes.bump(why);
    }

    /// Count a remote compile that fell back to a local one.
    pub fn remote_fallback(&self, reason: FallbackReason) {
        self.remote_fallbacks.fetch_add(1, Ordering::Relaxed);
        self.fallback_reasons.bump(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What one daemon counted since a moment, added to another's counters: its plain
    /// counts, its counts by reason and by key; gauges and what the wrapper events count are
    /// not carried.
    #[test]
    fn what_one_daemon_counted_adds_to_anothers() {
        let a = Stats::default();
        a.hits.fetch_add(2, Ordering::Relaxed);
        let before = a.tally();
        a.hits.fetch_add(3, Ordering::Relaxed);
        a.cpu_ms_saved.fetch_add(1200, Ordering::Relaxed);
        a.leader_demotion_causes.bump(StallCause::Stopped);
        a.served_jobs_running.fetch_add(1, Ordering::Relaxed);
        (a.served_toolchains.lock().unwrap()).insert("abc".into(), 4);
        let since = tally_since(&a.tally(), &before);
        assert_eq!(since.get("hits"), Some(&3));
        assert_eq!(since.get("requests"), None, "not grown");
        assert!(!since.contains_key("served_jobs_running"));
        let b = Stats::default();
        b.hits.fetch_add(10, Ordering::Relaxed);
        (b.served_toolchains.lock().unwrap()).insert("abc".into(), 1);
        b.add_tally(&since);
        let s = b.snapshot();
        assert_eq!(s.hits, 13);
        assert_eq!(s.cpu_ms_saved, 1200);
        assert_eq!(s.leader_demotion_causes[StallCause::Stopped.key()], 1);
        assert_eq!(s.served_toolchains["abc"], 5);
        assert_eq!(s.served_jobs_running, 0);
        // Names it does not know are left out.
        b.add_tally(&[("no_such_counter".to_string(), 7)].into_iter().collect());
        // The process's own tally of warnings, which other tests add to.
        let log_suppressed = s.log_suppressed.clone();
        let now = StatsSnapshot {
            log_suppressed,
            ..b.snapshot()
        };
        assert_eq!(now, s);
    }

    /// The snapshot is generated from the same list as the counters: one JSON key per
    /// `stats!` entry, and a bumped counter reads through it.
    #[test]
    fn snapshot_has_every_counter() {
        let s = Stats::default();
        let v = serde_json::to_value(s.snapshot()).unwrap();
        let mut keys: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut want = COUNTERS.to_vec();
        want.sort_unstable();
        assert_eq!(keys, want);
        // Every name `stats --json` had before the snapshot was typed.
        assert_eq!(
            COUNTERS,
            [
                "requests",
                "hits",
                "follows",
                "local_cached",
                "local_uncached",
                "passthrough",
                "passthrough_reasons",
                "passthrough_packed_debuginfo",
                "passthrough_workspace_wrapper",
                "store_errors",
                "store_no_room",
                "racy_skips",
                "follower_reruns",
                "follower_rekeys",
                "cpu_ms_saved",
                "version_mismatch",
                "bound_by_user_remap",
                "remote_compiles",
                "remote_hits",
                "remote_waits",
                "remote_fallbacks",
                "fallback_reasons",
                "remote_fallbacks_transient",
                "remote_resumed",
                "speculative_sent",
                "served_preempted",
                "speculative_won",
                "speculative_lost",
                "speculative_kept",
                "speculative_cancelled",
                "sent_ahead",
                "received_ahead",
                "remote_failures",
                "bytes_sent",
                "bytes_received",
                "served_jobs",
                "served_link_jobs",
                "served_jobs_running",
                "served_toolchains",
                "served_lookups",
                "served_hits",
                "wrapper_fallbacks",
                "wrapper_fallback_reasons",
                "reconnects",
                "fallback_cap_waits",
                "spawn_failures",
                "memory_waits",
                "rotations_on_death",
                "cargo_deaths",
                "admitted_build_scripts",
                "admitted_tests",
                "admitted_rustdoc",
                "unadmitted_runs",
                "exec_uncached",
                "cache_first_hits",
                "cache_first_misses",
                "cache_first_cold",
                "pool_runs",
                "log_suppressed",
                "janitor_reclaimed_dirs",
                "janitor_reclaimed_bytes",
                "leftovers_removed",
                "scrub_corrupt",
                "emergency_entered",
                "eviction_stopped_shared",
                "remote_busy",
                "remote_not_worth",
                "remote_taken_back",
                "notices",
                "tidy_passes",
                "tidy_units_pruned",
                "tidy_bytes",
                "tidy_dirs_reclaimed",
                "tidy_toolchains_removed",
                "tidy_skipped_locked",
                "budget_passes",
                "budget_units_pruned",
                "budget_dirs_reclaimed",
                "budget_bytes",
                "leader_demotions",
                "leader_demotion_causes",
                "reelections",
                // mmrc top.
                "remote_ms_saved",
                "served_ms",
                "script_hits",
                "script_remote_hits",
                "script_misses",
                "script_candidates",
                "script_verified",
                "script_nondeterministic",
                "script_unstorable",
                "script_ms_saved",
                "predecessor_waits",
            ]
        );
        s.local_cached.fetch_add(1, Ordering::Relaxed);
        assert_eq!(s.snapshot().local_cached, 1);
        assert_eq!(
            serde_json::to_value(s.snapshot()).unwrap()["local_cached"],
            1
        );
    }

    /// The warnings `log::limited` suppressed are in the snapshot, by kind.
    #[test]
    fn log_suppressed_in_snapshot() {
        for _ in 0..3 {
            crate::log::limited("test-stats-suppressed", |_| {});
        }
        let v = serde_json::to_value(Stats::default().snapshot()).unwrap();
        assert_eq!(v["log_suppressed"]["test-stats-suppressed"], 2);
    }

    #[test]
    fn snapshot_reflects_counters() {
        let s = Stats::default();
        s.hits.fetch_add(3, Ordering::Relaxed);
        let v = serde_json::to_value(s.snapshot()).unwrap();
        assert_eq!(v["hits"], 3);
        assert_eq!(v["requests"], 0);
    }

    /// Fallbacks are counted under a fixed set of reasons (bounded keys in `stats.json`); each
    /// one bumps its reason and the total.
    #[test]
    fn remote_fallbacks_counted_by_fixed_reason() {
        let names: Vec<_> = FallbackReason::ALL.iter().map(|r| r.as_str()).collect();
        assert_eq!(
            names,
            [
                "connect",
                "refuse",
                "toolchain",
                "changed",
                "exit",
                "scan",
                "silence",
                "transfer"
            ]
        );
        let s = Stats::default();
        s.remote_fallback(FallbackReason::Silence);
        s.remote_fallback(FallbackReason::Silence);
        s.remote_fallback(FallbackReason::Connect);
        s.served_jobs.fetch_add(5, Ordering::Relaxed);
        let v = serde_json::to_value(s.snapshot()).unwrap();
        assert_eq!(v["remote_fallbacks"], 3);
        assert_eq!(v["fallback_reasons"]["silence"], 2);
        assert_eq!(v["fallback_reasons"]["connect"], 1);
        assert_eq!(v["fallback_reasons"]["transfer"], 0);
        assert_eq!(v["fallback_reasons"].as_object().unwrap().len(), 8);
        assert_eq!(v["served_jobs"], 5);
        for c in [
            "remote_compiles",
            "remote_hits",
            "remote_waits",
            "bytes_sent",
            "bytes_received",
            "served_link_jobs",
            "served_lookups",
            "served_hits",
        ] {
            assert_eq!(v[c], 0, "{c}");
        }
    }

    /// Passthroughs are counted under a fixed set of reasons; the total and the two older
    /// counters stay in the JSON.
    #[test]
    fn passthroughs_counted_by_fixed_reason() {
        let s = Stats::default();
        s.passthrough(PassthroughReason::PackedDebuginfo);
        s.passthrough(PassthroughReason::Incremental);
        s.passthrough(PassthroughReason::Incremental);
        s.version_mismatch.fetch_add(1, Ordering::Relaxed);
        s.served_toolchains
            .lock()
            .unwrap()
            .insert("0123456789ab".into(), 2);
        let v = serde_json::to_value(s.snapshot()).unwrap();
        assert_eq!(v["passthrough"], 3);
        assert_eq!(v["passthrough_reasons"]["incremental"], 2);
        assert_eq!(v["passthrough_reasons"]["packed_debuginfo"], 1);
        assert_eq!(v["passthrough_reasons"].as_object().unwrap().len(), 11);
        assert_eq!(v["passthrough_packed_debuginfo"], 1);
        assert_eq!(v["passthrough_workspace_wrapper"], 0);
        assert_eq!(v["version_mismatch"], 1);
        assert_eq!(v["bound_by_user_remap"], 0);
        assert_eq!(v["served_jobs_running"], 0);
        assert_eq!(v["served_toolchains"]["0123456789ab"], 2);
        for c in [
            "remote_hits",
            "remote_waits",
            "served_lookups",
            "served_hits",
        ] {
            assert_eq!(v[c], 0, "{c}");
        }
    }
}
