//! One compile request: answered from the store, by following an identical in-flight compile,
//! or by letting the wrapper compile (and storing it); or passed through uncached.
//!
//! Correctness rules: a wrapper only gets outputs whose key matches its own view; a follower is
//! committed to its leader once it has been given the leader's rmeta; store problems are
//! misses, never failures.

use crate::args::{self, Parsed};
use crate::daemon::conn::Conn;
use crate::daemon::ingest::{Unit, dep_info_path, restore_entry};
use crate::daemon::memory::{self, UnitClass};
use crate::daemon::procwatch::{Peer, ProcWatch};
use crate::daemon::slots::{self, BuildId, CargoGuard, Rank, SlotGuard, Use};
use crate::daemon::state::State;
use crate::daemon::stats::PassthroughReason;
use crate::depinfo;
use crate::envutil;
use crate::key::{self, Roots};
use crate::notice::WaitState;
use crate::outputs::expected_outputs;
use crate::protocol::{AdmitKind, AdmitRequest, ClientMsg, GiveUpReason, Request, ServerMsg};
use crate::store::{Entry, Store};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

pub(crate) struct Handler<'a> {
    pub(crate) state: &'a State,
    pub(crate) conn: Conn,
    /// What admission needs to know of the request, filled in as it is parsed.
    pub(crate) admit: Admit,
    /// Who connected (its socket's credentials at accept): what its `cargo_pid` and `Started`
    /// pid are checked against.
    pub(crate) peer: Option<Peer>,
    /// When the request came.
    pub(crate) since: Instant,
}

/// A request as admission sees it.
#[derive(Debug)]
pub(crate) struct Admit {
    /// Its build: (cargo pid, target dir once known).
    pub(super) build: BuildId,
    /// Its crate (`status`).
    pub(super) krate: String,
    /// The platform its `--target` names (`None`: this machine's).
    pub(super) target: Option<String>,
    /// Its class, once parsed: what its `max_rss` is recorded under.
    pub(super) class: Option<UnitClass>,
    /// Its unit, if fast development builds choose its level.
    pub(super) level: Option<crate::daemon::levels::Unit>,
    /// The memory it is predicted to need.
    pub(super) predicted: u64,
    /// It goes before what waits for a slot already ([`goes_first`]).
    pub(super) first: bool,
    /// Its build as [`crate::daemon::critical::Critical`] follows it, once its unit is known.
    pub(super) critical_build: Option<u64>,
    /// Its unit, pending in its build's critical path while the request lasts.
    _pending: Option<Pending>,
    /// It runs under admitted work's grant: admitted without core tokens.
    pub(super) borrowed: bool,
    /// The slot of the admitted work whose grant it runs under, if known.
    pub(super) lender: Option<u64>,
    /// What its slot is for: a compile, or admitted work (`Admit`).
    pub(super) used: Use,
    /// Where its compile may run (`local_compiles`, `send_to`), and a bad
    /// `MMRC_LOCAL_COMPILES` it set (said once per build).
    pub(super) rules: crate::placement::Rules,
    pub(super) rules_bad: Option<String>,
    /// [`crate::placement::live::Live::generation`] just before `rules` were read: they are out
    /// of date once it differs.
    pub(super) rules_at: u64,
    /// Where it builds, canonical, when a directory has a placement rule: its working dir,
    /// target dir and checkouts.
    pub(super) dirs: Vec<PathBuf>,
    /// Watches its cargo while the request is handled.
    _cargo: Option<CargoGuard>,
    /// How often it left a flight that compiled other sources, the one it left last, and how long the
    /// leaders it followed were queued ([`Handler::rekey`]).
    pub(super) rekeyed: u32,
    pub(super) left: Option<std::sync::Arc<crate::daemon::flight::Flight>>,
    pub(super) queued: std::time::Duration,
    /// Its ticket while it queues for a local slot.
    pub(super) ticket: std::cell::Cell<Option<u64>>,
    /// Its place among the units waiting for the link to a peer, and whether the link is what
    /// kept it here when it last looked.
    pub(super) wants_link: crate::remote::uplink::Wanting,
    pub(super) link_busy: std::cell::Cell<bool>,
    /// Its place among the units waiting for a slot on a full peer, though another has room.
    pub(super) holding: crate::remote::peers::Holding,
    /// The peers it came back from without a result, not to be sent there again while their
    /// session lasts, and how often it came back at all ([`Handler::lead_remote`]).
    pub(super) back_from: std::cell::RefCell<Vec<crate::remote::peers::PeerHandle>>,
    pub(super) came_back: std::cell::Cell<u32>,
}

impl Handler<'_> {
    pub(crate) fn new(state: &State, conn: Conn, peer: Option<Peer>) -> Handler<'_> {
        Handler {
            state,
            conn,
            peer,
            since: Instant::now(),
            admit: Admit {
                build: BuildId {
                    cargo_pid: 0,
                    target_dir: PathBuf::new(),
                },
                krate: String::new(),
                target: None,
                class: None,
                level: None,
                predicted: memory::DEFAULT_OTHER,
                first: false,
                critical_build: None,
                _pending: None,
                borrowed: false,
                lender: None,
                used: Use::Compile,
                rules: crate::placement::Rules::default(),
                rules_bad: None,
                rules_at: 0,
                dirs: Vec::new(),
                _cargo: None,
                rekeyed: 0,
                left: None,
                queued: std::time::Duration::ZERO,
                ticket: std::cell::Cell::new(None),
                wants_link: Default::default(),
                link_busy: std::cell::Cell::new(false),
                holding: Default::default(),
                back_from: std::cell::RefCell::default(),
                came_back: std::cell::Cell::new(0),
            },
        }
    }
}

/// A slot held for a rustc the wrapper runs: bound to that rustc once the wrapper reports it
/// `Started`, and held until that pid exits if the handler ends without its `Exit` (the
/// wrapper was killed, say).
pub(crate) struct RunSlot<'a> {
    state: &'a State,
    slot: Option<SlotGuard>,
    /// The rustc running under it (`Started`, no `Exit` yet), and since when.
    rustc: Option<(crate::sys::Pid, Instant)>,
    class: Option<UnitClass>,
    /// Its unit, if fast development builds choose its level; and its rustc, measured for that.
    level: Option<crate::daemon::levels::Unit>,
    measured: Option<crate::daemon::levels::Followed>,
    predicted: u64,
    peer: Option<Peer>,
    /// The wrapper was told it may `exec` rustc (`Watching(true)`).
    exec_told: bool,
}

impl RunSlot<'_> {
    /// Whether the slot follows its rustc's pid until it exits (bound, and a process watcher
    /// runs).
    pub(crate) fn watching(&self) -> bool {
        self.rustc.is_some() && ProcWatch::global().running()
    }

    /// The `--jobserver-auth=` value for its rustc: a codegen loan of the slot's own
    /// ([`SlotGuard::codegen_jobserver`]), ranked by the time left on the unit's longest chain
    /// (its class's tail and compile time), which shrinks as it compiles.
    pub(crate) fn jobserver_auth(&self) -> Option<String> {
        let times = &self.state.compile_times;
        let rank = (self.class.as_ref()).map_or_else(Rank::default, |c| {
            Rank::chain(times.tail(c), times.expected(c))
        });
        self.slot.as_ref().and_then(|s| s.codegen_jobserver(rank))
    }

    /// The rustc this slot is bound to (its `Started` pid, vetted), until its `Exit`.
    pub(crate) fn rustc(&self) -> Option<crate::sys::Pid> {
        self.rustc.map(|(pid, _)| pid)
    }

    /// Act on the wrapper's `Started` and `Exit` (other frames are the caller's).
    pub(crate) fn on_frame(&mut self, m: &ClientMsg) {
        match *m {
            ClientMsg::Started { pid, .. } => {
                self.started(pid);
            }
            ClientMsg::Exit { code, max_rss, .. } => self.exited(code, max_rss),
            _ => {}
        }
    }

    /// Bind the slot to `pid` only if the peer could signal it itself: the peer or its child,
    /// with a known start time, not the daemon. Otherwise the slot ends with the
    /// connection. Whether `pid` is followed now: bound, and a
    /// process watcher runs.
    fn started(&mut self, pid: u32) -> bool {
        let (Some(slot), Some(peer)) = (&self.slot, self.peer) else {
            return false;
        };
        let Ok(pid) = crate::sys::Pid::try_from(pid) else {
            return false;
        };
        let me = crate::sys::pid();
        match peer.rustc(pid, me) {
            Some(start) if slot.bind_rustc_started(pid, start, self.predicted) => {
                self.rustc = Some((pid, Instant::now()));
                self.measured = (self.level.take()).map(|u| self.state.levels.compile(pid, u));
                self.watching()
            }
            _ => {
                tracing::debug!("not binding pid {pid}: not {}'s or its child", peer.pid);
                false
            }
        }
    }

    /// rustc exited with `code` ([`killed`]: killed or crashed) at a peak of `max_rss` bytes.
    fn exited(&mut self, code: i32, max_rss: u64) {
        let st = self.state;
        if let Some(m) = self.measured.take().filter(|_| code == 0) {
            m.done();
        }
        if code == 0
            && max_rss > 0
            && let Some(c) = &self.class
        {
            // What it was seen to hold counts swapped memory too, which its peak RSS may not.
            let seen = (self.slot.as_ref()).map_or(0, |s| st.admission.rss_seen(s.id()));
            st.rss.record(c, max_rss.max(seen));
        }
        let Some((_, since)) = self.rustc.take() else {
            return;
        };
        if killed(code) {
            // Killed: it may have held codegen tokens, lost to the FIFO.
            match &self.slot {
                Some(s) => s.recount(),
                None => st.admission.recount(),
            }
        }
        if let Some(s) = &self.slot {
            s.rustc_exited();
        }
        st.admission.record_compile(since.elapsed());
    }
}

impl Drop for RunSlot<'_> {
    fn drop(&mut self) {
        if let (Some(slot), Some((pid, since))) = (self.slot.take(), self.rustc) {
            // A rustc the wrapper `exec`d never sends `Exit`, however it ends, and
            // the daemon, not its parent, can't read its status: recounting after each would
            // rotate the jobserver per uncached compile. Tokens one killed while holding are
            // found missing when its epoch's last run ends, or at the timer.
            let execd = self.peer.is_some_and(|p| p.pid == pid);
            // The wrapper `exec`d rustc (an uncached run): one process, not two. Counted
            // only when it was told to and rustc stayed bound to its pid.
            if execd && self.exec_told {
                self.state
                    .stats
                    .exec_uncached
                    .fetch_add(1, Ordering::Relaxed);
                // Its compile time is the queue's ETA's too, taken at its exit:
                // none if that is never seen (a wrong time is worse than none). Its peak RSS
                // can't be had (only its parent, cargo, may read its rusage): the most seen
                // while it ran is recorded if it is more than was predicted.
                let adm = self.state.admission.clone();
                let (id, rss) = (slot.id(), self.state.rss.clone());
                let class = self.class.take();
                let predicted = self.predicted;
                let measured = self.measured.take();
                ProcWatch::global().on_exit_unless_lost(
                    pid,
                    Box::new(move || {
                        adm.record_compile(since.elapsed());
                        if let Some(m) = measured {
                            m.done();
                        }
                        let seen = adm.rss_seen(id);
                        if let Some(c) = class.filter(|_| seen > predicted) {
                            rss.record(&c, seen);
                        }
                    }),
                );
            }
            slot.hold_until_exit_with(pid, Vec::new(), !execd);
        }
    }
}

/// True for `mmrc <wrapper> rustc args...`: cargo's `RUSTC_WORKSPACE_WRAPPER` other than
/// clippy-driver (whose invocation the wrapper sends as two tools), given the rustc path as its
/// first argument.
fn foreign_workspace_wrapper(tools: &[String], args: &[String]) -> bool {
    let stem = |p: &str| {
        Path::new(p)
            .file_stem()
            .and_then(OsStr::to_str)
            .map(str::to_owned)
    };
    tools.len() == 1
        && stem(&tools[0]).is_some_and(|t| t != "rustc")
        && args
            .first()
            .and_then(|a| stem(a))
            .is_some_and(|a| a == "rustc")
}

/// Why a parsed invocation can't be cached, judged before its toolchain is resolved, or `None`.
fn uncacheable(a: &args::RustcArgs, local_only: &[String]) -> Option<PassthroughReason> {
    let to_stdout = |p: &Path| p.file_name().is_some_and(|n| n == "-");
    if a.packed_debuginfo() {
        // The packed debuginfo (`.dSYM`, `.dwp`) is not an output we store: a restore would
        // leave binaries without it. Here only an explicit `packed`: no target cfg yet.
        Some(PassthroughReason::PackedDebuginfo)
    } else if a.info_only
        || a.output.as_deref().is_some_and(to_stdout)
        || a.emit
            .iter()
            .any(|e| e.path.as_deref().is_some_and(to_stdout))
    {
        Some(PassthroughReason::Stdout)
    } else if a.side_files() {
        Some(PassthroughReason::SideFiles)
    } else if a.incremental {
        Some(PassthroughReason::Incremental)
    } else if a
        .crate_name
        .as_ref()
        .is_some_and(|n| local_only.contains(n))
    {
        Some(PassthroughReason::LocalOnly)
    } else {
        None
    }
}

/// Why an invocation whose target cfg is known can't be cached (its outputs can't be worked
/// out, or not all stored), or `None`.
fn no_outputs(a: &args::RustcArgs) -> Option<PassthroughReason> {
    if a.packed_debuginfo() {
        // An Apple target's default `packed`: its `.dSYM`.
        Some(PassthroughReason::PackedDebuginfo)
    } else if dep_info_path(a).is_none() {
        Some(PassthroughReason::NoDepInfo)
    } else if expected_outputs(a).is_empty() {
        Some(PassthroughReason::Unparseable)
    } else {
        None
    }
}

/// The build a request of cargo `cargo_pid` belongs to, for the tidy pass: that cargo
/// process (its pid and start time, so a reused pid is another build); 0 if it is unknown.
fn build_id(cargo_pid: u32) -> u64 {
    let Ok(pid) = crate::sys::Pid::try_from(cargo_pid) else {
        return 0;
    };
    if pid <= 1 {
        return 0;
    }
    let start = crate::daemon::procwatch::start_time(pid).unwrap_or(0);
    start.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ u64::from(cargo_pid)
}

/// Record the unit compile `a` writes (cached or not, hit or not) and its inputs, its
/// `--extern`s and its build script's run (`OUT_DIR`), for the tidy pass, and give them. A
/// build script's compile is recorded but not given; a compile whose unit can't be told (an
/// example's in the classic layout) records nothing.
fn record_unit(
    st: &State,
    a: &args::RustcArgs,
    env: &[(String, String)],
    cargo_pid: u32,
) -> Option<(
    crate::daemon::tidy::UnitId,
    Vec<crate::daemon::tidy::UnitId>,
)> {
    use crate::daemon::tidy;
    let (Some(out), Some(krate)) = (&a.out_dir, &a.crate_name) else {
        return None;
    };
    let unit = tidy::unit_of_compile(&key::lexical(out), krate, &a.extra_filename)?;
    let mut inputs = Vec::new();
    for p in a.externs.iter().filter_map(|e| e.path.as_deref()) {
        let p = key::lexical(p);
        if let (Some(u), Some(k)) = (tidy::unit_of_path(&p), tidy::extern_kind(&p)) {
            inputs.push((u, k));
        }
    }
    if let Some(o) = envutil::lookup(env, "OUT_DIR")
        && let Some(u) = tidy::unit_of_out_dir(&key::lexical(&a.cwd.join(o)))
    {
        inputs.push((u, tidy::KIND_RUN.to_string()));
    }
    let bin = a.crate_types.contains(&args::CrateType::Bin);
    // No `--emit` is rustc's default, a link; `cargo check` and clippy emit metadata only.
    let link = a.emit.is_empty() || a.emit.iter().any(|e| e.kind == args::EmitKind::Link);
    let ids = inputs.iter().map(|(u, _)| u.clone()).collect();
    st.units.seen(
        unit.clone(),
        &tidy::kind_of(krate, bin, a.test, link),
        inputs,
        build_id(cargo_pid),
        std::time::SystemTime::now(),
    );
    (!krate.starts_with("build_script_")).then_some((unit, ids))
}

/// A unit pending in its build's critical path: done when dropped.
#[derive(Debug)]
pub(crate) struct Pending {
    critical: std::sync::Arc<crate::daemon::critical::Critical>,
    build: u64,
    id: crate::daemon::tidy::UnitId,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.critical.done(self.build, &self.id);
    }
}

/// Follow unit `id` (class `class`, built from `inputs`) in its build's critical path, pending
/// while the returned guard lives; a build seen first is worked out when its cargo `cargo_pid`
/// exits, its tails kept by class.
fn follow_unit(
    st: &State,
    build: u64,
    cargo_pid: u32,
    id: crate::daemon::tidy::UnitId,
    inputs: Vec<crate::daemon::tidy::UnitId>,
    class: &UnitClass,
) -> Pending {
    let tail = st.compile_times.tail(class);
    let now = std::time::Instant::now();
    let pending = Pending {
        critical: st.critical.clone(),
        build,
        id: id.clone(),
    };
    if !st
        .critical
        .seen(build, id, class.clone(), inputs, tail, now)
    {
        return pending;
    }
    let watch = crate::daemon::procwatch::ProcWatch::global();
    let Ok(pid) = crate::sys::Pid::try_from(cargo_pid) else {
        return pending;
    };
    if pid <= 1 || !watch.running() {
        return pending;
    }
    let (critical, times) = (st.critical.clone(), st.compile_times.clone());
    watch.on_exit(
        pid,
        Box::new(move || {
            for (c, t) in critical.ended(build, &|c| times.expected(c)) {
                times.record_tail(&c, t);
            }
        }),
    );
    pending
}

/// Bytes copied between drives in a week past which builds on such a drive are told.
pub const CROSS_DRIVE_NOTICE: u64 = 1 << 30;

/// `MMRC_DISABLE=1` in the request: a client asked although mmrc is off. mmrc's
/// own wrapper never does (it runs plain rustc at once, without the daemon), so the
/// `disabled` passthrough count is no count of disabled compiles; doctor tells that switch
/// from its own environment instead.
fn disabled(env: &[(String, String)]) -> bool {
    envutil::lookup(env, "MMRC_DISABLE") == Some("1")
}

impl Handler<'_> {
    pub(crate) fn request(mut self, r: Request) -> anyhow::Result<()> {
        let st = self.state;
        st.stats.requests.fetch_add(1, Ordering::Relaxed);
        // Only the peer's own parent is watched: no client can have another
        // cargo's tickets cancelled, or its rustc killed.
        let cargo_pid = self.peer.map_or(0, |p| p.cargo(r.cargo_pid, None));
        self.admit.build.cargo_pid = cargo_pid;
        // The first build arms a tidy pass for when its cargo exits.
        st.janitor.first_build(cargo_pid);
        st.peers.building();
        // Its rustup toolchain is used, passthrough or not.
        st.janitor.request_toolchain(&r.tools, &r.args, &r.env);
        self.admit.krate = crate_name(&r.args);
        self.admit._cargo = Some(st.admission.cargo(cargo_pid));
        // Not for a wrapper run with `MMRC_NOTICES=0`, which would drop them: neither
        // sent nor counted.
        let wanted =
            crate::notice::enabled_with(&|k| envutil::lookup(&r.env, k).map(OsString::from));
        self.notices_on(wanted, true);
        let grant = envutil::lookup(&r.env, GRANT_ENV).and_then(|g| g.parse().ok());
        self.admit.lender = self.under_grant(grant);
        self.admit.borrowed = self.admit.lender.is_some();
        self.admit.rules_at = st.placement.generation();
        let (rules, bad) = st.placement.rules_for(st, &r.env, &[]);
        self.admit.rules = rules;
        self.admit.rules_bad = bad;
        #[cfg(feature = "test-hooks")]
        st.opts.hooks.pause_request(&r.args);
        // Every passthrough below is counted under its one reason.
        let pass = |this: &mut Self, why: PassthroughReason| {
            st.stats.passthrough(why);
            this.run_uncached()
        };
        if disabled(&r.env) {
            return pass(&mut self, PassthroughReason::Disabled);
        }
        if foreign_workspace_wrapper(&r.tools, &r.args) {
            // `mmrc <wrapper> rustc args...`: we can't know what the wrapper does (and must
            // not run `<wrapper> -vV` to find out).
            return pass(&mut self, PassthroughReason::WorkspaceWrapper);
        }
        self.admit.target = args::targets_of(&r.args).pop();
        let cwd = PathBuf::from(&r.cwd);
        let argv: Vec<OsString> = r.args.iter().map(OsString::from).collect();
        // The storage's drive hangs: whatever touches a file there would too, and the target
        // dirs are most likely on it. So at once, before the first step that does.
        if st.stores.drive_hung().is_some()
            && let Some(dir) = st.stores.storage_missing()
        {
            if let Some(t) = crate::key::target_dir_of_argv(&argv, &cwd) {
                self.admit.build.target_dir = t;
                self.on_board(None);
            }
            self.tell_storage_missing(dir);
            return pass(&mut self, PassthroughReason::StorageMissing);
        }
        let mut args = match args::parse(&argv, &cwd) {
            Parsed::Args(a) => a,
            Parsed::Unsupported(why) => {
                // For the janitor: its target dir, if `--out-dir` names one.
                if let Some(t) = crate::key::target_dir_of_argv(&argv, &cwd) {
                    st.targets.seen(&t, None);
                    // Its build's, on status's board and in admission.
                    self.admit.build.target_dir = t;
                    self.on_board(None);
                }
                if why == PassthroughReason::UnknownFlag {
                    // Doctor names it: parsed again, as this case is rare.
                    let flag = args::first_unknown_flag(&argv, &cwd);
                    *st.last_unknown_flag
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = flag;
                }
                return pass(&mut self, why);
            }
        };
        let roots = Roots::of(&args, &r.env);
        // Its build's, passthroughs below included: on status's board, and one build with its
        // cargo's other units in admission's round robin.
        if let Some(t) = &roots.target {
            self.admit.build.target_dir = t.clone();
            self.on_board(roots.src.clone());
        }
        if st.placement.has_dir_rules() {
            self.admit.dirs = crate::placement::live::dirs_of(
                st,
                &cwd,
                roots.target.as_deref(),
                roots.src.as_deref(),
            );
            (self.admit.rules, self.admit.rules_bad) =
                st.placement.rules_for(st, &r.env, &self.admit.dirs);
        }
        // For the janitor: every target dir a request uses, cached or not, and
        // the checkout it builds from (registry and git crates have none).
        let mut unit_inputs = None;
        if let Some(t) = &roots.target {
            st.targets.seen(t, roots.src.as_deref());
            // For the tidy pass: its unit and that unit's inputs, cached or not.
            unit_inputs = record_unit(st, &args, &r.env, cargo_pid);
        }
        let class = UnitClass::of(&args, &r.env);
        self.admit.level = st.levels.asked(&args, &roots, &r.env);
        let build = build_id(cargo_pid);
        // And what takes whose place there once this build has ended.
        if let Some((id, _)) = &unit_inputs
            && let Some(t) = &roots.target
            && build != 0
        {
            use crate::daemon::tidy;
            let own = roots.src.is_some() || roots.package.is_some();
            let target = match own {
                true => tidy::target_of(&args, &r.tools, &r.env),
                false => tidy::TARGET_DEPENDENCY,
            };
            let command = st.janitor.build_seen(cargo_pid, build, t);
            (st.units).asked_for(id, target, command, build, std::time::SystemTime::now());
        }
        if let Some((id, inputs)) = unit_inputs
            && build != 0
        {
            self.admit._pending = Some(follow_unit(st, build, cargo_pid, id, inputs, &class));
            self.admit.critical_build = Some(build);
        }
        self.admit.predicted = st.rss.predict(&class, args.links_executable());
        self.admit.class = Some(class);
        let cfg = st.cfg();
        if let Some(why) = uncacheable(&args, &cfg.local_only) {
            return pass(&mut self, why);
        }
        // The storage folder is gone (a drive unplugged): uncached, and said
        // once per build.
        if let Some(dir) = st.stores.storage_missing() {
            self.tell_storage_missing(dir);
            return pass(&mut self, PassthroughReason::StorageMissing);
        }
        // A root rustc's `.d` can't carry unambiguously.
        let odd = |r: &Option<PathBuf>| r.as_deref().is_some_and(|r| !depinfo::round_trips(r));
        if odd(&roots.target) || odd(&roots.src) {
            return pass(&mut self, PassthroughReason::Unparseable);
        }
        let tools: Vec<PathBuf> = r.tools.iter().map(PathBuf::from).collect();
        let tc = match st.tcs.get(&tools, &r.env, &cwd) {
            Ok(tc) => {
                // For the tidy pass's toolchains.
                st.janitor.toolchain_used(&tc);
                tc
            }
            Err(_) => {
                // A broken toolchain: rustc will tell.
                st.stats.local_uncached.fetch_add(1, Ordering::Relaxed);
                return self.run_uncached();
            }
        };
        // Milestones for the watchdog: each step may take a while (a cold toolchain is probed
        // and hashed), but one that ends is no stall.
        self.conn.progress();
        let target = match args.target.as_deref() {
            Some(t) if t.ends_with(".json") => cwd.join(t).to_string_lossy().into_owned(),
            Some(t) => t.to_string(),
            None => tc.host.clone(),
        };
        match st.tcs.target_cfg(&tc, &target, &r.env, &cwd) {
            Ok(c) => args.target_cfg = Some(c),
            // Its output names can't be worked out.
            Err(_) => return pass(&mut self, PassthroughReason::Unparseable),
        }
        if let Some(why) = no_outputs(&args) {
            return pass(&mut self, why);
        }
        // Which crates a peer of another host may compile against (cached or not).
        crate::remote::job_client::note_unit(&args);
        let clippy = tools.len() > 1;
        let prekey = match key::prekey_at(
            &roots,
            &tc,
            &args,
            &r.env,
            &cfg.env_extra,
            clippy,
            &st.hc,
            &st.link,
        ) {
            Ok(k) => k,
            Err(_) => {
                // Can't key it (missing extern, ...): rustc will tell.
                st.stats.local_uncached.fetch_add(1, Ordering::Relaxed);
                return self.run_uncached();
            }
        };
        self.conn.progress();
        if key::bound_to_roots(&args, &roots, &tc) {
            // Keyed with its literal roots (`key::prekey`), so shared with no other dir.
            // Only a user remap binds, so doctor's advice to drop it holds.
            st.stats.bound_by_user_remap.fetch_add(1, Ordering::Relaxed);
        }
        // The store is chosen by the target dir's volume.
        let store = match st.stores.store_for(roots.target.as_deref()) {
            Ok(s) => s,
            Err(e) => {
                crate::log::limited("store_open", |n| {
                    tracing::error!("opening store: {e}{}", crate::log::more(n))
                });
                st.stats.store_errors.fetch_add(1, Ordering::Relaxed);
                st.stats.local_uncached.fetch_add(1, Ordering::Relaxed);
                return self.run_uncached();
            }
        };
        self.conn.progress();
        self.standing_notices(&store, &r.env, roots.target.as_deref());
        let incremental = self.incremental_dir(&args, &roots, &r.env, &cwd);
        let unit = Unit {
            args,
            tools,
            env: r.env,
            roots,
            prekey,
            tc,
        };

        self.find_or_join(&unit, &store, incremental)
    }

    /// Answer `unit` from `store`; failing that lead its compile or follow the one in flight
    /// (`incremental`: it compiles there instead, but for its first cold miss).
    pub(super) fn find_or_join(
        &mut self,
        unit: &Unit,
        store: &std::sync::Arc<Store>,
        incremental: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        let st = self.state;
        let prekey = unit.prekey;
        let mut waited = false;
        let newest = loop {
            let mut newest = None;
            for m in store.manifests(&prekey) {
                let Ok(fk) = key::full_key(&prekey, &m, &unit.env, &st.hc, &unit.roots) else {
                    continue;
                };
                newest.get_or_insert(fk);
                let Some(entry) = lookup(store, &fk, &unit.roots) else {
                    continue;
                };
                if self.conn.dead() {
                    return Ok(());
                }
                let progress = || self.conn.progress();
                let restored = restore_entry(st, store, &entry, &unit.args, &unit.roots, &progress);
                match restored {
                    Ok(()) => {
                        if let Some(dir) = &incremental {
                            st.stats.cache_first_hits.fetch_add(1, Ordering::Relaxed);
                            st.cold.first(&crate::daemon::cold::id_of(dir, &unit.args));
                        }
                        return self.replay_hit(&entry, &unit.roots);
                    }
                    Err(e) => {
                        // Partially restored files get overwritten by the compile below.
                        crate::log::limited("restore", |n| {
                            tracing::warn!("restore failed: {e:#}{}", crate::log::more(n))
                        });
                        break;
                    }
                }
            }
            // The daemon this one took over from still compiles the unit: once it is done,
            // its result is in the store.
            let key = newest.unwrap_or(prekey);
            if !waited && st.handoff.predecessor_leads(&key) {
                waited = true;
                st.stats.predecessor_waits.fetch_add(1, Ordering::Relaxed);
                self.conn.wait_on(Some(Arc::new(|| {
                    Some(crate::notice::WaitState::Predecessor)
                })));
                self.conn.waiting(true);
                // Waiting, a drain hands this request back.
                if self.conn.drainable(true) {
                    st.handoff.wait_for_lead(&key, &|| self.conn.dead());
                }
                self.conn.waiting(false);
                self.conn.wait_on(None);
                if !self.conn.drainable(false) {
                    return Ok(());
                }
                continue;
            }
            break newest;
        };

        if let Some(dir) = incremental {
            let id = crate::daemon::cold::id_of(&dir, &unit.args);
            let first = st.cold.first(&id);
            if !(first && crate::daemon::cold::on(&unit.env, &st.cfg())) {
                return self.cache_first_miss(unit, store, dir);
            }
            st.stats.cache_first_cold.fetch_add(1, Ordering::Relaxed);
        }
        self.join_or_follow(newest.unwrap_or(prekey), unit, store)
    }

    /// Where unit `a` (with `roots`, environment `env`, run in `cwd`) compiles incrementally
    /// after a cache miss: its profile dir's `incremental` dir when the `cache-first` mode
    /// applies to it ([`crate::incremental`]) and it is a workspace unit (it has a checkout)
    /// in cargo's layout; else `None`.
    fn incremental_dir(
        &self,
        a: &args::RustcArgs,
        roots: &Roots,
        env: &[(String, String)],
        cwd: &Path,
    ) -> Option<PathBuf> {
        let st = self.state;
        let (Some(src), Some(target), Some(out)) = (&roots.src, &roots.target, &a.out_dir) else {
            return None;
        };
        let book = st.incremental.book();
        let dirs = if book.dirs.is_empty() {
            Vec::new()
        } else if !self.admit.dirs.is_empty() {
            self.admit.dirs.clone()
        } else {
            crate::placement::live::dirs_of(st, cwd, Some(target), Some(src))
        };
        let env_mode = envutil::lookup(
            env,
            <crate::incremental::Mode as crate::choices::Choice>::ENV,
        );
        let (mode, _) = book.resolve(env_mode, &dirs, st.cfg().incremental);
        if mode != crate::incremental::Mode::CacheFirst {
            return None;
        }
        crate::incremental::dir_for(&key::lexical(&a.cwd.join(out)), target)
    }

    fn replay_hit(&mut self, entry: &Entry, roots: &Roots) -> anyhow::Result<()> {
        self.replay_entry(entry, roots, false)
    }

    /// Restore `entry` (in `store`) for `unit` and replay it like a hit, counted under
    /// `remote_hits` if it came from a peer's store, else `hits`. `Ok(false)`, with
    /// nothing sent, if it can't be restored here (partly restored files get overwritten by
    /// the compile that follows). The wrapper relays it through its `Printed` set, so an
    /// artifact line it printed already is not printed again.
    pub(super) fn restore_and_replay(
        &mut self,
        unit: &Unit,
        store: &Store,
        entry: &Entry,
        remote: bool,
    ) -> anyhow::Result<bool> {
        let st = self.state;
        if self.conn.dead() {
            return Ok(false);
        }
        let progress = || self.conn.progress();
        if let Err(e) = restore_entry(st, store, entry, &unit.args, &unit.roots, &progress) {
            crate::log::limited("restore", |n| {
                tracing::warn!("restore failed: {e:#}{}", crate::log::more(n))
            });
            return Ok(false);
        }
        self.replay_entry(entry, &unit.roots, remote)?;
        Ok(true)
    }

    /// `Hit`, the entry's output, `Done{0}`; counted as a hit (`remote`: from a peer's store),
    /// saving its compile less the request's time so far ([`crate::daemon::saved::hit`]).
    fn replay_entry(&mut self, entry: &Entry, roots: &Roots, remote: bool) -> anyhow::Result<()> {
        let stats = &self.state.stats;
        if remote {
            stats.remote_hits.fetch_add(1, Ordering::Relaxed);
        } else {
            stats.hits.fetch_add(1, Ordering::Relaxed);
        }
        let saved = crate::daemon::saved::hit(entry.compile_ms, self.since.elapsed());
        stats.cpu_ms_saved.fetch_add(saved, Ordering::Relaxed);
        self.state.saved.add(saved);
        self.conn.ended(crate::farm::JobEnd::Hit);
        self.conn.send(&ServerMsg::Hit)?;
        self.conn
            .send_text(&roots.denormalize_bytes(&entry.stdout), ServerMsg::Stdout)?;
        self.conn
            .send_text(&roots.denormalize_bytes(&entry.stderr), ServerMsg::Stderr)?;
        self.conn.send_final(&ServerMsg::Done { code: 0 })?;
        Ok(())
    }

    /// The wrapper runs rustc without caching; its slot (one implicit token) is held until it
    /// hangs up.
    fn run_uncached(&mut self) -> anyhow::Result<()> {
        self.run_without_cache(None)
    }

    /// `RunLocal { cache: false }` under a slot of the machine's pool, with its jobserver: also
    /// a follower's rerun, whose ticket `flight` raises.
    pub(super) fn run_without_cache(
        &mut self,
        flight: Option<&crate::daemon::flight::Flight>,
    ) -> anyhow::Result<()> {
        self.run_here(flight, None)
    }

    /// [`Handler::run_without_cache`] with rustc's incremental state in `dir`
    /// (`RunIncremental`).
    pub(super) fn run_incremental(&mut self, dir: PathBuf) -> anyhow::Result<()> {
        self.run_here(None, Some(dir))
    }

    /// `RunLocal { cache: false }`, or `RunIncremental` with `incremental`, under a slot.
    fn run_here(
        &mut self,
        flight: Option<&crate::daemon::flight::Flight>,
        incremental: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        let Some(mut slot) = self.slot(flight)? else {
            return Ok(());
        };
        let jobserver = slot.jobserver_auth();
        let msg = match incremental {
            Some(dir) => ServerMsg::RunIncremental { dir, jobserver },
            None => ServerMsg::RunLocal {
                cache: false,
                jobserver,
            },
        };
        if let Some(p) = &self.peer {
            crate::daemon::lead::lower_priority(p, crate::daemon::lead::COMPILE_NICE);
        }
        self.conn.send_final(&msg)?;
        // The wrapper sends `Started` and an informational `Exit`, then hangs up when rustc is
        // done (killed earlier, the slot waits for its rustc). A `Started` naming the wrapper
        // itself means it will `exec` rustc: it stays rustc's parent unless told that pid is
        // followed.
        while let Ok(m) = self.conn.read() {
            self.run_frame(&mut slot, &m);
        }
        Ok(())
    }

    /// Act on frame `m` of the wrapper running rustc under `slot`: a `Started` is answered
    /// whether its pid is followed (`Watching`): if not, the wrapper runs rustc in the
    /// wrapper's own process group, where its cargo's end reaches it, and
    /// does not `exec` it.
    pub(super) fn run_frame(&self, slot: &mut RunSlot<'_>, m: &ClientMsg) {
        if let ClientMsg::Exit { code, .. } = *m {
            self.conn.ended(if code == 0 {
                crate::farm::JobEnd::Done
            } else {
                crate::farm::JobEnd::Failed
            });
        }
        let ClientMsg::Started { pid, .. } = *m else {
            return slot.on_frame(m);
        };
        let watching = slot.started(pid);
        if self
            .peer
            .is_some_and(|p| i64::from(p.pid) == i64::from(pid))
        {
            slot.exec_told = watching;
        }
        let _ = self.conn.send_final(&ServerMsg::Watching(watching));
    }

    /// Put this request on `status`'s board under its build, from checkout `src`; a unit
    /// with none (a registry or git crate) under its build's checkout, else its
    /// target dir's parent.
    fn on_board(&self, src: Option<PathBuf>) {
        let target_dir = self.admit.build.target_dir.clone();
        let cargo = self.admit.build.cargo_pid;
        let progress = &self.state.farm.progress;
        let checkout = match cargo {
            0 => src,
            _ => progress.checkout(cargo, src.as_deref(), || {
                crate::farm::progress::cwd_of(cargo)
            }),
        };
        let dir = (checkout.clone())
            .or_else(|| target_dir.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        // Build progress: units seen per cargo; its exit closes the build.
        if cargo != 0 {
            let mut command = String::new();
            let mut targets = Vec::new();
            let first = progress.seen(cargo, || {
                // The cargo's working dir, else this unit's checkout: the same for every
                // build of one command, whichever unit comes first.
                let at = crate::farm::progress::cwd_of(cargo).unwrap_or_else(|| dir.clone());
                let argv = crate::farm::progress::argv_of(cargo);
                command = crate::farm::progress::command_text(&argv);
                targets = args::targets_of(&argv);
                crate::farm::progress::key(&at, &target_dir, &argv)
            });
            if first {
                progress.named(cargo, command);
            }
            targets.extend(self.admit.target.clone());
            progress.targets(cargo, targets);
            if first && let Some(c) = &checkout {
                self.state.target_users.record(&target_dir, c);
            }
            if first && let Ok(pid) = crate::sys::Pid::try_from(cargo) {
                let (p, dir) = (progress.clone(), self.state.paths.dir.clone());
                let _ = crate::daemon::procwatch::ProcWatch::global().on_exit_unless_lost(
                    pid,
                    Box::new(move || {
                        p.finished(cargo);
                        crate::wrapper::replay::sweep_after(&dir, Some(cargo));
                    }),
                );
            }
        }
        self.conn.board(crate::daemon::conn::BoardId {
            cargo_pid: self.admit.build.cargo_pid,
            dir,
            target_dir,
            krate: self.admit.krate.clone(),
            target: self.admit.target.clone(),
            wrapper_pid: self
                .peer
                .and_then(|p| u32::try_from(p.pid).ok())
                .unwrap_or(0),
            since: std::time::Instant::now(),
            kept: None,
        });
    }

    /// Notices for this request, unless the config or its client (`wanted`) turned them off:
    /// the timer sends them while it waits, and counts them. `heard`: the user sees them (cargo
    /// hides what a build script prints).
    fn notices_on(&self, wanted: bool, heard: bool) {
        let st = self.state;
        if !wanted || !st.cfg().notices_on() {
            return;
        }
        let stats = st.stats.clone();
        let krate = match self.admit.krate.as_str() {
            "" => "-",
            k => k,
        };
        self.conn.notices(
            krate,
            (st.opts.notice_first, st.opts.notice_every),
            (self.admit.build.cargo_pid, heard),
            Arc::new(move || {
                stats.notices.fetch_add(1, Ordering::Relaxed);
            }),
        );
    }

    /// Conditions that stand for a while, told once per cargo: the store's volume
    /// is low on space (nothing new is cached), or cargo's rustc-wrapper is not this daemon's
    /// binary.
    fn standing_notices(&self, store: &Store, env: &[(String, String)], target: Option<&Path>) {
        let st = self.state;
        if !st.cfg().notices_on() {
            return;
        }
        let cargo = self.admit.build.cargo_pid;
        // Restores to this target dir's drive are copies, and copies added up
        // this week: once per build, with the fix in doctor.
        if let Some(mount) = target.and_then(|t| st.stores.plain_copy_mount_of(t)) {
            let week = st
                .daily
                .week(crate::daemon::daily::local_day_now())
                .copied_bytes;
            if week >= CROSS_DRIVE_NOTICE && st.first_telling(cargo, "cross_drive") {
                self.conn.tell(
                    WaitState::CrossDrive {
                        mount,
                        copied_week_bytes: week,
                    },
                    0,
                );
            }
        }
        if store.emergency() && st.first_telling(cargo, "disk_low") {
            let free = crate::store::free_bytes(store.root()).unwrap_or(0);
            let reclaimed = st.stats.janitor_reclaimed_dirs.load(Ordering::Relaxed);
            self.conn.tell(
                WaitState::DiskLow {
                    free_mb: free >> 20,
                    reclaimed_dirs: u32::try_from(reclaimed).unwrap_or(u32::MAX),
                },
                0,
            );
        }
        // A daemon inside another program (tests) runs no binary of its own to drift from.
        let own = st
            .started_by
            .get()
            .is_some_and(|b| *b != crate::protocol::StartedBy::InProcess);
        // Drift first: a cargo is remembered only when there is something to tell.
        if own
            && let Some((configured, daemon)) = crate::daemon::control::this_wrapper_drift(&|k| {
                envutil::lookup(env, k).map(OsString::from)
            })
            && st.first_telling(cargo, "wrapper_drift")
        {
            self.conn
                .tell(WaitState::WrapperDrift { configured, daemon }, 0);
        }
    }

    /// The storage folder `dir` is missing, or its drive hangs: told once per cargo (a standing
    /// notice).
    fn tell_storage_missing(&self, dir: &std::path::Path) {
        let st = self.state;
        if st.cfg().notices_on() && st.first_telling(self.admit.build.cargo_pid, "storage_missing")
        {
            self.conn.tell(
                WaitState::StorageMissing {
                    dir: dir.to_path_buf(),
                    hung_secs: st.stores.drive_hung().map(|t| t.as_secs()),
                },
                0,
            );
        }
    }

    /// The unit compiles on peer `host`: its notices say so, with the bytes received
    /// so far (the returned counter, which the job's sink keeps up to date). Ended by
    /// `wait_on(None)`.
    pub(super) fn remote_notices(&self, host: &str) -> Arc<std::sync::atomic::AtomicU64> {
        let received = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (peer, bytes) = (host.to_string(), received.clone());
        self.conn.wait_on(Some(Arc::new(move || {
            Some(WaitState::Remote {
                peer: peer.clone(),
                bytes_received: bytes.load(Ordering::Relaxed),
            })
        })));
        received
    }

    /// Peer `host` could not compile the unit (`reason`, one word) after `waited`: it compiles
    /// here. Told once per cargo and peer, as the build goes on (each peer's first failure is
    /// told).
    pub(super) fn peer_fell_back(&self, host: &str, reason: &str, waited: std::time::Duration) {
        self.conn.wait_on(None);
        self.conn.ended(crate::farm::JobEnd::FellBack);
        if self.state.cfg().notices_on()
            && self
                .state
                .first_telling(self.admit.build.cargo_pid, &format!("peer_fallback {host}"))
        {
            let state = WaitState::PeerFallback {
                peer: host.to_string(),
                reason: reason.to_string(),
            };
            self.conn
                .tell(state, u32::try_from(waited.as_secs()).unwrap_or(u32::MAX));
        }
    }

    /// The wrapper's cargo exited: tell it (it exits if its parent is indeed gone).
    pub(super) fn cargo_gone(&self) {
        self.conn.ended(crate::farm::JobEnd::Cancelled);
        let _ = self
            .conn
            .send_final(&ServerMsg::GiveUp(GiveUpReason::CargoGone));
    }
}

/// How long a checkout counts as a user of a target dir after its last build there.
const TARGET_USERS_KEEP: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Target dirs followed at most (beyond, the least recently used goes).
const TARGET_USERS_CAP: usize = 1024;

/// `<state dir>/<TARGET_USERS_FILE>`: [`TargetUsers`], kept across restarts.
pub const TARGET_USERS_FILE: &str = "target-users";

/// [`TARGET_USERS_FILE`]'s kind ([`crate::daemon::keep`]).
const TARGET_USERS_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 7,
    format: 1,
    max_age: TARGET_USERS_KEEP,
};

/// Seconds since the epoch, now.
fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

type UsersMap = std::collections::HashMap<PathBuf, std::collections::HashMap<PathBuf, Instant>>;

/// Which checkouts built in each target dir lately, by the root of their repository, kept in
/// [`TARGET_USERS_FILE`] too: doctor's hint when several share one, where each waits on the
/// others' lock and rebuilds what they built.
#[derive(Debug, Default)]
pub struct TargetUsers {
    map: std::sync::Mutex<UsersMap>,
    /// Changed since it was last written.
    dirty: std::sync::atomic::AtomicBool,
}

impl TargetUsers {
    fn lock(&self) -> std::sync::MutexGuard<'_, UsersMap> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The users [`TARGET_USERS_FILE`] at `path` holds that built within
    /// [`TARGET_USERS_KEEP`] (none if it is missing, unreadable or stale).
    pub fn open(path: &Path) -> TargetUsers {
        let rows: Vec<(String, Vec<(String, u64)>)> =
            crate::daemon::keep::load(path, TARGET_USERS_KIND).unwrap_or_default();
        let (now, secs) = (Instant::now(), epoch_secs());
        let mut map = UsersMap::new();
        for (target, users) in rows.into_iter().take(TARGET_USERS_CAP) {
            let users: std::collections::HashMap<PathBuf, Instant> = (users.into_iter())
                .filter(|(c, _)| !in_cargo_home(Path::new(c)))
                .filter_map(|(c, at)| {
                    let ago = std::time::Duration::from_secs(secs.saturating_sub(at));
                    (ago < TARGET_USERS_KEEP)
                        .then(|| now.checked_sub(ago))
                        .flatten()
                        .map(|t| (PathBuf::from(c), t))
                })
                .collect();
            if !users.is_empty() {
                map.insert(PathBuf::from(target), users);
            }
        }
        TargetUsers {
            map: std::sync::Mutex::new(map),
            dirty: Default::default(),
        }
    }

    /// A build of `checkout` (its repository's root counts) ran in `target`, now. The source
    /// of a dependency is no checkout: its build script, which may run rustc to see what it
    /// can do, works there.
    pub fn record(&self, target: &Path, checkout: &Path) {
        if target.as_os_str().is_empty() || in_cargo_home(checkout) {
            return;
        }
        let root = repository_root(checkout);
        let now = Instant::now();
        let mut g = self.lock();
        if g.len() >= TARGET_USERS_CAP && !g.contains_key(target) {
            let oldest = (g.iter())
                .min_by_key(|(_, users)| users.values().max().copied())
                .map(|(t, _)| t.clone());
            if let Some(t) = oldest {
                g.remove(&t);
            }
        }
        let users = g.entry(target.to_path_buf()).or_default();
        users.retain(|_, at| now.duration_since(*at) < TARGET_USERS_KEEP);
        users.insert(root, now);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Target dirs that more than one checkout built in within [`TARGET_USERS_KEEP`], with
    /// those checkouts, sorted. Not the slots of the pools in `pools`: a run has one alone.
    pub fn shared(&self, pools: &Path) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let now = Instant::now();
        let g = self.lock();
        let mut out: Vec<(PathBuf, Vec<PathBuf>)> = (g.iter())
            .filter(|(t, _)| !t.starts_with(pools))
            .map(|(t, users)| {
                let mut v: Vec<PathBuf> = (users.iter())
                    .filter(|(_, at)| now.duration_since(**at) < TARGET_USERS_KEEP)
                    .map(|(c, _)| c.clone())
                    .collect();
                v.sort();
                (t.clone(), v)
            })
            .filter(|(_, v)| v.len() > 1)
            .collect();
        out.sort();
        out
    }

    /// Write them to `path` if they changed since they were last written: each user with
    /// the time of its last build there (paths that are not UTF-8 are left out).
    pub fn save(&self, path: &Path) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let (now, secs) = (Instant::now(), epoch_secs());
        let rows: Vec<(String, Vec<(String, u64)>)> = (self.lock().iter())
            .filter_map(|(t, users)| {
                let users: Vec<(String, u64)> = (users.iter())
                    .filter(|(_, at)| now.duration_since(**at) < TARGET_USERS_KEEP)
                    .filter_map(|(c, at)| {
                        let at = secs.saturating_sub(now.duration_since(*at).as_secs());
                        Some((c.to_str()?.to_string(), at))
                    })
                    .collect();
                Some((t.to_str()?.to_string(), users)).filter(|(_, u)| !u.is_empty())
            })
            .collect();
        if let Err(e) = crate::daemon::keep::save(path, TARGET_USERS_KIND, &rows) {
            self.dirty.store(true, Ordering::Relaxed);
            tracing::debug!("writing {}: {e}", path.display());
        }
    }
}

/// Whether `dir` is in the sources a `CARGO_HOME` keeps: `registry/src` or `git/checkouts`.
fn in_cargo_home(dir: &Path) -> bool {
    let names: Vec<&std::ffi::OsStr> = dir.iter().collect();
    (names.windows(2)).any(|w| (w[0] == "registry" && w[1] == "src") || w == ["git", "checkouts"])
}

/// The root of the repository (or worktree) `dir` is in: the nearest of it and its ancestors
/// holding `.git` (a dir, or a worktree's file); `dir` itself if none does.
fn repository_root(dir: &Path) -> PathBuf {
    (dir.ancestors())
        .find(|d| d.join(".git").exists())
        .unwrap_or(dir)
        .to_path_buf()
}

/// A build script's rank among the loans while its package's run time is not known yet (ms):
/// as one of 10 s.
const SCRIPT_RANK_UNKNOWN: u64 = 10_000;

/// Packages whose build-script run time is kept at most (beyond, the map starts afresh).
const SCRIPT_RUNS_CAP: usize = 4096;

/// `<state dir>/<SCRIPT_RUNS_FILE>`: [`ScriptRuns`], kept across restarts.
pub const SCRIPT_RUNS_FILE: &str = "script-runs";

/// [`SCRIPT_RUNS_FILE`]'s kind ([`crate::daemon::keep`]).
const SCRIPT_RUNS_KIND: crate::daemon::keep::Kind = crate::daemon::keep::Kind {
    tag: 6,
    format: 1,
    max_age: std::time::Duration::from_secs(30 * 86_400),
};

/// How long each package's build script ran here lately (the mean of its last run and the
/// one before), kept in [`SCRIPT_RUNS_FILE`] too: its loan's rank, so the longest runs are
/// lent tokens first.
#[derive(Debug, Default)]
pub struct ScriptRuns {
    map: std::sync::Mutex<std::collections::HashMap<String, std::time::Duration>>,
    /// Changed since it was last written.
    dirty: std::sync::atomic::AtomicBool,
}

impl ScriptRuns {
    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, std::time::Duration>> {
        self.map.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The run times [`SCRIPT_RUNS_FILE`] at `path` holds (none if it is missing, unreadable
    /// or stale).
    pub fn open(path: &Path) -> ScriptRuns {
        let rows: Vec<(String, u64)> =
            crate::daemon::keep::load(path, SCRIPT_RUNS_KIND).unwrap_or_default();
        let map = (rows.into_iter().take(SCRIPT_RUNS_CAP))
            .map(|(pkg, ms)| (pkg, std::time::Duration::from_millis(ms)))
            .collect();
        ScriptRuns {
            map: std::sync::Mutex::new(map),
            dirty: Default::default(),
        }
    }

    /// Package `pkg`'s build script ran for `d`.
    pub fn record(&self, pkg: &str, d: std::time::Duration) {
        let mut g = self.lock();
        if g.len() >= SCRIPT_RUNS_CAP && !g.contains_key(pkg) {
            g.clear();
        }
        let e = g.entry(pkg.to_string()).or_insert(d);
        *e = (*e + d) / 2;
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// How long package `pkg`'s build script is expected to run.
    pub fn expected(&self, pkg: &str) -> Option<std::time::Duration> {
        self.lock().get(pkg).copied()
    }

    /// Write them to `path` if they changed since they were last written.
    pub fn save(&self, path: &Path) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let rows: Vec<(String, u64)> = (self.lock().iter())
            .map(|(pkg, d)| {
                (
                    pkg.clone(),
                    u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
                )
            })
            .collect();
        if let Err(e) = crate::daemon::keep::save(path, SCRIPT_RUNS_KIND, &rows) {
            self.dirty.store(true, Ordering::Relaxed);
            tracing::debug!("writing {}: {e}", path.display());
        }
    }
}

/// A build script that ran for less than this lately is a [`slots::TRIFLE`].
const SCRIPT_QUICK: std::time::Duration = std::time::Duration::from_secs(1);

/// The memory admission predicts for admitted work of `kind`, a build script that `ran` for so
/// long lately (`None`: never seen).
fn admit_predicted(kind: AdmitKind, ran: Option<std::time::Duration>) -> u64 {
    match kind {
        AdmitKind::Test | AdmitKind::Rustdoc => 512 << 20,
        AdmitKind::BuildScript if ran.is_some_and(|d| d < SCRIPT_QUICK) => slots::TRIFLE,
        AdmitKind::BuildScript => 256 << 20,
    }
}

/// A build script that ran for this long lately takes its turn like a compile.
const SCRIPT_LONG: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether admitted work of `kind`, a build script that `ran` for so long lately (`None`: never
/// seen), goes before the compiles that wait for a slot. A build script mostly ends in a moment,
/// and all that depends on its package waits for it, compiles that could go to a peer too. How
/// long it ran does not measure its work while the machine or its drive is slow (seen: 7 to 19 s
/// on a drive that throttled, for scripts of a tenth of a second, which then waited 14 minutes
/// behind 90 compiles), so only one that takes a minute or more waits its turn.
fn goes_first(kind: AdmitKind, ran: Option<std::time::Duration>) -> bool {
    matches!(kind, AdmitKind::BuildScript) && ran.is_none_or(|d| d < SCRIPT_LONG)
}

/// Why admitted work of `kind` that waits for a slot is on no peer: `status` lists it by its
/// crate's name, like a compile.
fn runs_here(kind: AdmitKind) -> crate::daemon::conn::Kept {
    let what = match kind {
        AdmitKind::BuildScript => "its build script runs",
        AdmitKind::Test => "its tests run",
        AdmitKind::Rustdoc => "its docs are made",
    };
    crate::daemon::conn::Kept {
        word: "runs here",
        detail: format!("{what} here: no compile"),
    }
}

impl Handler<'_> {
    /// `Admit`: queue like a compile of its build, then grant one
    /// token plus, but for rustdoc, up to `cores / 4` more that are free right now (never one
    /// a queued compile could take). A test binary runs as many test threads as its build's
    /// fair share of the pool ([`crate::daemon::slots::Admission::fair_share`]), at least its
    /// tokens: the whole pool while no other build is active. Every token is held until the work's pid exits; the client `exec`s the
    /// work and its connection closes. A pid that is not the client's or its child's is not
    /// believed: the tokens then end with the connection.
    pub(crate) fn admit_work(mut self, a: AdmitRequest) -> anyhow::Result<()> {
        let st = self.state;
        let cargo_pid = self.peer.map_or(0, |p| p.cargo(a.cargo_pid, a.via));
        self.admit.build = BuildId {
            cargo_pid,
            target_dir: a.target_dir.clone().unwrap_or_default(),
        };
        self.admit.krate = a.krate.clone();
        self.admit._cargo = Some(st.admission.cargo(cargo_pid));
        // Its client's environment is not sent: its own off switch drops them there.
        self.notices_on(true, a.kind != AdmitKind::BuildScript);
        let ran = st.script_runs.expected(&a.krate);
        self.admit.predicted = admit_predicted(a.kind, ran);
        self.admit.first = goes_first(a.kind, ran);
        self.admit.used = match a.kind {
            AdmitKind::Test => Use::Test,
            AdmitKind::BuildScript | AdmitKind::Rustdoc => Use::Work,
        };
        self.admit.lender = self.under_grant(a.grant);
        self.admit.borrowed = self.admit.lender.is_some();
        // A test runs what its build made; a build script is always this machine's.
        if a.kind != AdmitKind::BuildScript {
            let build = st.farm.progress.shown(cargo_pid);
            self.admit.target = build.and_then(|b| b.targets.into_iter().next());
        }
        if a.target_dir.is_some() {
            self.on_board(None);
        }
        self.conn.kept(Some(runs_here(a.kind)));
        let Some(main) = self.slot_guard(None)? else {
            return Ok(());
        };
        let cores = st.admission.summary().total;
        let mut extra = Vec::new();
        // Borrowed work runs on its ancestor's tokens: no more of its own. rustdoc gets none
        // either: it documents on one thread, like an uncached compile, and with `--test`
        // its doctests' codegen draws on the FIFO while libtest picks its own width, as
        // under plain cargo; extras would sit idle out of the pool.
        let extras = if self.admit.borrowed || a.kind == AdmitKind::Rustdoc {
            0
        } else {
            cores / 4
        };
        for _ in 0..extras {
            match st.admission.try_acquire_extra(&self.admit.build, main.id()) {
                Some(g) => extra.push(g),
                None => break,
            }
        }
        let counter = match a.kind {
            AdmitKind::BuildScript => &st.stats.admitted_build_scripts,
            AdmitKind::Test => &st.stats.admitted_tests,
            AdmitKind::Rustdoc => &st.stats.admitted_rustdoc,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        let me = crate::sys::pid();
        let pid = crate::sys::Pid::try_from(a.pid).ok().filter(|&pid| {
            self.peer
                .and_then(|p| p.rustc(pid, me))
                .is_some_and(|start| main.bind_rustc_started(pid, start, self.admit.predicted))
        });
        let tokens = 1 + u32::try_from(extra.len()).unwrap_or(0);
        let threads = match a.kind {
            AdmitKind::Test => st.admission.fair_share().max(tokens),
            AdmitKind::BuildScript | AdmitKind::Rustdoc => tokens,
        };
        main.mark_grant();
        // Only a pid the daemon follows may hold the tokens past the connection:
        // otherwise the client stays the work's parent, and the tokens end with it.
        let watching = pid.is_some() && ProcWatch::global().running();
        // A build script's extra tokens are a loan of its own, which grows while the machine
        // has tokens free and shrinks while compiles wait ([`SlotGuard::lend_with`]).
        let loan = (a.kind == AdmitKind::BuildScript && !self.admit.borrowed && watching)
            .then(|| st.admission.jobserver())
            .flatten()
            .and_then(|js| js.loan(main.id(), extra.len()).ok());
        let jobserver = match &loan {
            Some(l) => Some(l.auth()),
            None => main.jobserver_auth(),
        };
        let _ = self.conn.send_final(&ServerMsg::Admitted {
            tokens,
            threads,
            jobserver,
            grant: grant_id(st.grant_tag, main.id()),
            watching,
            lent: loan.is_some(),
        });
        if a.kind == AdmitKind::Test
            && let Some(pid) = pid.filter(|_| watching)
        {
            let argv = crate::farm::progress::argv_of(a.pid);
            let target = &self.admit.build.target_dir;
            if let Some(m) = st.levels.program(pid, target, &argv) {
                ProcWatch::global().on_exit_unless_lost(pid, Box::new(move || m.done()));
            }
        }
        // The client `exec`s the work: its connection ends then (or with the work).
        while self.conn.read().is_ok() {}
        let Some(pid) = pid.filter(|_| watching) else {
            return Ok(());
        };
        match loan {
            Some(loan) => {
                // Ranked by how long the package's build script ran lately, less how long
                // it has run.
                let runs = &st.script_runs;
                let rank = (runs.expected(&a.krate))
                    .map_or(Rank::fixed(SCRIPT_RANK_UNKNOWN), |d| {
                        Rank::chain(None, Some(d))
                    });
                main.lend_with(loan, extra, rank);
                let (began, krate) = (Instant::now(), a.krate.clone());
                let runs = st.script_runs.clone();
                ProcWatch::global()
                    .on_exit(pid, Box::new(move || runs.record(&krate, began.elapsed())));
                main.hold_until_exit_with(pid, Vec::new(), false);
            }
            // Only rustdoc draws codegen tokens from the FIFO (doctests): only its death may
            // have lost some.
            None => main.hold_until_exit_with(pid, extra, a.kind == AdmitKind::Rustdoc),
        }
        Ok(())
    }
}

/// Whether a rustc that exited with `code` was killed or crashed: 128 + n is signal n on Unix;
/// a negative code is a failure NTSTATUS on Windows (an access violation, a stack overflow, a
/// fast-fail abort).
pub(crate) fn killed(code: i32) -> bool {
    !(0..128).contains(&code)
}

/// The grant a process runs under: set by `mmrc run`, `mmrc
/// build-script` and `mmrc-rustdoc` for the work they admit.
pub const GRANT_ENV: &str = "MMRC_GRANT";

/// The grant id of slot `id` of the daemon instance tagged `tag`: the tag
/// in the high 32 bits, the slot id in the low.
pub fn grant_id(tag: u32, id: u64) -> u64 {
    (u64::from(tag) << 32) | (id & 0xFFFF_FFFF)
}

/// The slot id of grant `grant`, if the instance tagged `tag` issued it.
pub fn slot_of_grant(tag: u32, grant: u64) -> Option<u64> {
    (grant >> 32 == u64::from(tag)).then_some(grant & 0xFFFF_FFFF)
}

impl Handler<'_> {
    /// The slot of the admitted work whose grant this request runs under: `grant`'s if live,
    /// else that of admitted work in the peer's parent chain (its environment lost
    /// `MMRC_GRANT`).
    fn under_grant(&self, grant: Option<u64>) -> Option<u64> {
        let adm = &self.state.admission;
        grant
            .and_then(|g| slot_of_grant(self.state.grant_tag, g))
            .filter(|&id| adm.grant_live(id))
            .or_else(|| self.peer.and_then(|p| adm.under_grant(p.pid)))
    }
}

impl<'a> Handler<'a> {
    /// A slot ([`Handler::slot_guard`]) for a rustc the wrapper will run.
    pub(super) fn slot(
        &self,
        flight: Option<&crate::daemon::flight::Flight>,
    ) -> std::io::Result<Option<RunSlot<'a>>> {
        Ok(self.slot_guard(flight)?.map(|g| self.run_slot(g)))
    }

    /// Slot `g`, for a rustc the wrapper will run.
    pub(super) fn run_slot(&self, g: SlotGuard) -> RunSlot<'a> {
        if let Some(Peer {
            pid,
            start: Some(start),
            ..
        }) = self.peer
        {
            g.watch_client(pid, start);
        }
        RunSlot {
            state: self.state,
            slot: Some(g),
            rustc: None,
            class: self.admit.class.clone(),
            level: self.admit.level.clone(),
            measured: None,
            predicted: self.admit.predicted,
            peer: self.peer,
            exec_told: false,
        }
    }
}

/// The `--crate-name` of a request's args (empty if none).
pub(crate) fn crate_name(args: &[String]) -> String {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--crate-name" {
            return it.next().cloned().unwrap_or_default();
        }
        if let Some(n) = a.strip_prefix("--crate-name=") {
            return n.to_string();
        }
    }
    String::new()
}

/// A usable entry for full key `fk`: shared, or bound to this target dir and checkout. It is the
/// checkout's current build of its unit from now on ([`claim`]).
pub(super) fn lookup(store: &Store, fk: &crate::Digest, roots: &Roots) -> Option<Entry> {
    if let Some(e) = store.get(fk).filter(|e| !e.dir_bound) {
        claim(store, fk, &e, roots);
        return Some(e);
    }
    if roots.target.is_none() && roots.src.is_none() {
        return None;
    }
    let bound = key::bound_key(fk, roots);
    let e = store.get(&bound).filter(|e| e.dir_bound)?;
    claim(store, &bound, &e, roots);
    Some(e)
}

/// Entry `e`, under `key` in `store`, is the current build of its unit for the checkout of
/// `roots`: the one it had before goes ([`Store::claim`]).
pub(crate) fn claim(store: &Store, key: &crate::Digest, e: &Entry, roots: &Roots) {
    if let Some(at) = checkout_of(roots, e.dir_bound) {
        store.claim(key, e, at);
    }
}

/// Whose current build a unit compiled with `roots` is: its checkout's, whichever target dirs that
/// builds in. What says nothing of the checkout is its target dir's, or that of all slots of a
/// pool, which one checkout builds in: a crate of a registry or git source, a path dependency
/// outside the workspace (checkouts that share it may build it with other flags), and a build
/// `bound` to its target dir, of no use to another of the checkout's.
fn checkout_of(roots: &Roots, bound: bool) -> Option<&Path> {
    if let Some(p) = (roots.src.as_deref()).filter(|_| !bound || roots.target.is_none()) {
        return Some(p);
    }
    let target = roots.target.as_deref()?;
    let slot = (target.file_name().and_then(|n| n.to_str()))
        .and_then(|n| n.strip_prefix("slot-"))
        .is_some_and(|n| n.parse::<u32>().is_ok());
    (target.parent().filter(|_| slot)).or(Some(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit's builds are told apart by checkout, not by target dir; a dependency's by target
    /// dir, the slots of a pool counting as one.
    #[test]
    fn a_checkout_has_one_build_of_a_unit() {
        let p = |s: &str| Some(PathBuf::from(s));
        let of = |target: &str, src: Option<PathBuf>, package: Option<PathBuf>| {
            let roots = Roots {
                target: p(target),
                src,
                package,
                ..Roots::default()
            };
            [false, true].map(|b| checkout_of(&roots, b).map(Path::to_path_buf))
        };
        let (a, dep, pool) = (p("/w/a"), p("/w/dep"), p("/pools/ab"));
        assert_eq!(
            of("/pools/ab/slot-1", a.clone(), None),
            [a.clone(), pool.clone()]
        );
        assert_eq!(of("/t/1", a.clone(), None), [a, p("/t/1")]);
        assert_eq!(of("/t/1", None, dep), [p("/t/1"), p("/t/1")]);
        assert_eq!(of("/t/1", None, None), [p("/t/1"), p("/t/1")]);
        assert_eq!(of("/pools/ab/slot-0", None, None), [pool.clone(), pool]);
        assert_eq!(
            of("/w/slot-a", None, None),
            [p("/w/slot-a"), p("/w/slot-a")]
        );
        assert_eq!(checkout_of(&Roots::default(), false), None);
    }

    /// A target dir counts as shared once builds of two repositories (or worktrees) ran in
    /// it; builds from two dirs of one repository count as one checkout.
    #[test]
    fn target_dirs_shared_by_checkouts() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        for r in [&a, &b] {
            std::fs::create_dir_all(r.join("crates/x")).unwrap();
            std::fs::create_dir_all(r.join(".git")).unwrap();
        }
        let users = TargetUsers::default();
        let none = Path::new("/no/pools");
        let t = d.path().join("target");
        users.record(&t, &a);
        users.record(&t, &a.join("crates/x"));
        assert!(users.shared(none).is_empty(), "one repository");
        users.record(&d.path().join("other"), &b);
        assert!(users.shared(none).is_empty(), "one checkout each");
        for dep in ["registry/src/index-1/a-1.0.0", "git/checkouts/a-1/b2"] {
            users.record(&t, &d.path().join("cargo-home").join(dep));
        }
        assert!(users.shared(none).is_empty(), "a dependency's build script");
        users.record(&t, &b.join("crates/x"));
        assert_eq!(users.shared(none), [(t.clone(), vec![a, b])]);
        assert!(users.shared(d.path()).is_empty(), "a pool's slot");
    }

    /// A package's expected build-script run is the mean of its last run and the one before.
    #[test]
    fn a_quick_script_is_a_trifle() {
        let ms = std::time::Duration::from_millis;
        let script = |ran| admit_predicted(AdmitKind::BuildScript, ran);
        assert_eq!(script(Some(ms(80))), slots::TRIFLE);
        assert_eq!(script(Some(ms(1000))), 256 << 20);
        assert_eq!(script(None), 256 << 20, "never seen");
        assert_eq!(admit_predicted(AdmitKind::Test, Some(ms(80))), 512 << 20);
    }

    #[test]
    fn a_build_script_goes_first_unless_it_takes_a_minute() {
        let secs = std::time::Duration::from_secs;
        let first = |ran| goes_first(AdmitKind::BuildScript, ran);
        assert!(first(None) && first(Some(secs(0))));
        assert!(first(Some(secs(19))), "on a slow drive");
        assert!(!first(Some(secs(60))));
        assert!(!goes_first(AdmitKind::Test, None));
        assert!(!goes_first(AdmitKind::Rustdoc, None));
    }

    #[test]
    fn script_runs_average_the_last_two() {
        let r = ScriptRuns::default();
        assert_eq!(r.expected("sys"), None);
        r.record("sys", std::time::Duration::from_secs(30));
        assert_eq!(r.expected("sys"), Some(std::time::Duration::from_secs(30)));
        r.record("sys", std::time::Duration::from_secs(10));
        assert_eq!(r.expected("sys"), Some(std::time::Duration::from_secs(20)));
    }

    /// Build-script run times and target-dir users written by one daemon are what the next
    /// one starts with; a user older than a day is not.
    #[test]
    fn script_runs_and_target_users_outlast_a_restart() {
        let d = tempfile::tempdir().unwrap();
        let (runs_file, users_file) = (
            d.path().join(SCRIPT_RUNS_FILE),
            d.path().join(TARGET_USERS_FILE),
        );
        let r = ScriptRuns::open(&runs_file);
        r.record("sys", std::time::Duration::from_millis(1500));
        r.save(&runs_file);
        let r = ScriptRuns::open(&runs_file);
        assert_eq!(
            r.expected("sys"),
            Some(std::time::Duration::from_millis(1500))
        );
        assert_eq!(r.expected("other"), None);

        let (a, b) = (d.path().join("a"), d.path().join("b"));
        let t = d.path().join("target");
        let users = TargetUsers::open(&users_file);
        users.record(&t, &a);
        users.record(&t, &b);
        users.save(&users_file);
        assert_eq!(
            TargetUsers::open(&users_file).shared(Path::new("/no/pools")),
            [(t.clone(), vec![a.clone(), b.clone()])]
        );
        // A user whose last build is older than the keep is dropped on load.
        let secs = epoch_secs();
        let old = secs - TARGET_USERS_KEEP.as_secs() - 10;
        let rows = vec![(
            t.to_str().unwrap().to_string(),
            vec![
                (a.to_str().unwrap().to_string(), secs),
                (b.to_str().unwrap().to_string(), old),
            ],
        )];
        crate::daemon::keep::save(&users_file, TARGET_USERS_KIND, &rows).unwrap();
        let users = TargetUsers::open(&users_file);
        assert!(users.shared(Path::new("/no/pools")).is_empty());
    }

    #[test]
    fn grant_ids_name_their_instance() {
        let g = grant_id(7, 3);
        assert_eq!(slot_of_grant(7, g), Some(3));
        assert_eq!(slot_of_grant(8, g), None);
        assert_eq!(slot_of_grant(7, 3), None, "an untagged id");
        let node = [1u8; 16];
        let t0 = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        // Windows' clock counts 100 ns at a time.
        let t1 = t0 + std::time::Duration::from_nanos(100);
        use crate::daemon::state::grant_tag;
        assert_ne!(grant_tag(&node, t0), grant_tag(&node, t1));
        assert_ne!(grant_tag(&node, t0), grant_tag(&[2u8; 16], t0));
        assert_ne!(grant_tag(&node, t0), 0);
    }

    /// A rustc the wrapper `exec`d never sends `Exit`; its compile still feeds
    /// the queue's ETA (`record_compile`) once it exits, as a rustc the wrapper runs does.
    #[cfg(unix)]
    #[test]
    fn execd_rustc_timed_at_its_exit() {
        use crate::config::Config;
        use crate::daemon::server::Options;
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let cfg = Config {
            cores: Some(8),
            ..Config::default()
        };
        let st = State::new(&paths, cfg, Options::for_paths(&paths));
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        // The ETA needs 5 timed compiles.
        for _ in 0..5 {
            let mut child = std::process::Command::new("sleep")
                .arg("0.05")
                .spawn()
                .unwrap();
            let pid = child.id() as crate::sys::Pid;
            let slot = st
                .admission
                .try_acquire(crate::daemon::slots::Kind::Local)
                .unwrap();
            drop(RunSlot {
                state: &st,
                slot: Some(slot),
                rustc: Some((pid, Instant::now())),
                class: None,
                level: None,
                measured: None,
                predicted: 0,
                peer: Some(Peer {
                    pid,
                    uid,
                    start: crate::daemon::procwatch::start_time(pid),
                }),
                exec_told: true,
            });
            child.wait().unwrap();
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while (st.admission)
            .queue_wait(None, None, crate::daemon::slots::Use::Compile)
            .is_none()
        {
            assert!(Instant::now() < deadline, "exec'd compiles never timed");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(st.stats.exec_uncached.load(Ordering::Relaxed), 5);
    }

    #[cfg(unix)]
    #[test]
    fn foreign_workspace_wrapper_detected() {
        let v = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let args = v(&["/tc/bin/rustc", "--crate-name", "x", "src/lib.rs"]);
        assert!(foreign_workspace_wrapper(&v(&["/w/my-wrapper"]), &args));
        assert!(foreign_workspace_wrapper(
            &v(&["sccache"]),
            &v(&["rustc", "x.rs"])
        ));
        // Plain rustc, and clippy (two tools).
        assert!(!foreign_workspace_wrapper(
            &v(&["/tc/bin/rustc"]),
            &v(&["x.rs"])
        ));
        assert!(!foreign_workspace_wrapper(&v(&["rustc"]), &v(&["rustc"])));
        assert!(!foreign_workspace_wrapper(
            &v(&["clippy-driver", "rustc"]),
            &v(&["x.rs"])
        ));
        assert!(!foreign_workspace_wrapper(
            &v(&["/w/my-wrapper"]),
            &v(&["x.rs"])
        ));
    }

    /// A build script's compile is recorded with its `--extern`s as inputs, so the host
    /// twin of a library it uses stays reachable while a newer target twin supersedes it.
    #[test]
    fn build_script_compiles_keep_their_host_inputs() {
        use crate::config::Config;
        use crate::daemon::server::Options;
        use crate::daemon::tidy;
        use std::time::{Duration, SystemTime};
        let td = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let profile = td.path().join("t/debug");
        let deps = profile.join("deps");
        let (host, target) = ("1111111111111111", "2222222222222222");
        let rlib = |h: &str| deps.join(format!("libserde-{h}.rlib"));
        let compile = |name: &str, ty: &str, extra: &str, out: &Path, ext: Option<&Path>| {
            let mut argv: Vec<std::ffi::OsString> = [
                "src/main.rs",
                "--crate-name",
                name,
                "--crate-type",
                ty,
                "--emit=dep-info,link",
                "-C",
                &format!("extra-filename=-{extra}"),
                "--out-dir",
            ]
            .iter()
            .map(Into::into)
            .collect();
            argv.push(out.into());
            if let Some(e) = ext {
                argv.push("--extern".into());
                let mut v = std::ffi::OsString::from("serde=");
                v.push(e);
                argv.push(v);
            }
            let a = crate::args::parse(&argv, td.path()).unwrap();
            record_unit(&st, &a, &[], 0);
            std::thread::sleep(Duration::from_millis(5));
        };
        // One build: the host twin, the build script using it, the target twin, the app.
        compile("serde", "lib", host, &deps, None);
        let bs = "3333333333333333";
        let bs_dir = profile.join(format!("build/app-{bs}"));
        compile("build_script_build", "bin", bs, &bs_dir, Some(&rlib(host)));
        compile("serde", "lib", target, &deps, None);
        compile("app", "bin", "4444444444444444", &deps, Some(&rlib(target)));
        // A later build compiles only the app.
        let later = std::process::id();
        let a = crate::args::parse(
            &[
                "src/main.rs",
                "--crate-name",
                "app",
                "--crate-type",
                "bin",
                "-C",
                "extra-filename=-4444444444444444",
                "--out-dir",
                deps.to_str().unwrap(),
            ]
            .map(std::ffi::OsString::from),
            td.path(),
        )
        .unwrap();
        record_unit(&st, &a, &[], later);
        let month = SystemTime::now() + Duration::from_secs(30 * 86400);
        let dead = tidy::dead_units(&st.units.list(), month, Duration::from_secs(7 * 86400));
        let host_serde = tidy::UnitId {
            profile_dir: profile.clone().into(),
            name: "serde".into(),
            hash: host.into(),
        };
        assert!(!dead.contains(&host_serde), "{dead:?}");
    }
}
