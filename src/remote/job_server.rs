//! The peer side of a remote job: run this machine's own rustc whose fingerprint is the job's
//!  in a scratch dir that mirrors the client's paths, and send its output back naming
//! the client's paths.
//!
//! The flow of one job session ([`run`]):
//! 0. refuse it `Busy` while compiles of this machine's own are queued, or its store takes
//!    nothing new;
//! 1. refuse a job this machine can't run as the client would: no toolchain with the
//!    fingerprint (only candidates with the job's cheap identity are fingerprinted), or for a
//!    cross job none of the client's tools on this host with the client's std for its target
//!    (which `--target` then names), no `clippy-driver` for a clippy job, or another link
//!    identity for a linking job;
//! 2. `Need` the input blobs the store lacks (dependency dirs included: every input is a
//!    store blob, so the cap, free-space floor and eviction cover them), and as if it lacked
//!    them those the client neither proved it holds nor sent, refusing it `Busy`
//!    if they come to more than `remote_max_ship_mb`, and receive them (each exactly its
//!    listed size, verified), holding every input blob against eviction. A blob another job of
//!    the same client is sending meanwhile is not asked for: the job waits for it, and asks for
//!    it in a later `Need` only if that job did not finish it;
//! 3. make the job's private view in `<dir>/scratch/<job>`: each input at its client
//!    path, cloned from the store (a dependency a hard link where clones are unsupported), then
//!    release the hold. No lock is shared between jobs;
//! 4. wait for a token as a `Remote` holder of this machine's one pool (at most
//!    `serve_slots` at once), heartbeats flowing, then send `Ready`;
//! 5. prefix every shipped root (every `-L` dir among them) in the args and env with the
//!    scratch dir, map each back to the client's path with a remap, and exec the
//!    rustc directly (never through `/bin/sh`), streaming each output line with the scratch
//!    dir stripped; after rustc's metadata artifact line, its `.rmeta` streams when that file
//!    names neither dir and nothing the compile read can have put them in its code;
//! 6. on success scan every output but the rewritten `.d` for the scratch and state dirs; send
//!    the `.rmeta` if it did not stream, then `Exit`, then store the outputs and send
//!    `Outputs` (or, after a hit, `Discarded`), and serve the pulls until `Done`.

use crate::Digest;
use crate::args::{EmitKind, LibPathKind, RustcArgs};
use crate::daemon::hooks::HookPoint;
use crate::daemon::ingest::{all_outputs, dep_info_path, rmeta_path};
use crate::daemon::slots::{Admission, Kind, SlotGuard};
use crate::daemon::state::State;
use crate::hashcache::hex;
use crate::key::{Roots, SYSROOT_SRCS};
use crate::protocol::is_artifact_line;
use crate::remote::crossing::{PathFit, path_fit};
use crate::remote::detach::{Kept, Pulls};
use crate::remote::job_client::{remaps, under_roots};
use crate::remote::linkid::LinkIdentity;
use crate::remote::platform::{self, Platform};
use crate::remote::proto::{
    BLOB_CHUNK, InputFile, JobSpec, NodeId, PeerMsg, PeerReply, RMETA_MAX, Refusal, RemoteOutput,
    Wire, rmeta_fits,
};
use crate::remote::server::{PeerConn, client_busy_max, send_blobs_against};
use crate::remote::xfer::{self, Frame, Incoming, Want};
use crate::spawn::{Io, LongChild, Spec, spawn_long_lived};
use crate::store::{self, Occurrence, Store};
use crate::sys::fs::PermissionsExt;
use crate::sys::net::UnixStream;
use crate::toolchain::{TargetCfg, Toolchain};
use anyhow::{Context, bail};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// How often a running job's CPU time is looked at.
const CPU_LOOK: Duration = Duration::from_secs(1);

/// Where a served job's time went, for the debug log.
struct Timing {
    id: String,
    began: Instant,
    /// Receiving the blobs and making the view.
    view: Duration,
    /// Blob bytes received.
    received: u64,
    /// Waiting for a token.
    queue: Duration,
    compile: Duration,
}

impl Timing {
    /// `job <id> server: view .., compile .., read outputs .., send ..` with byte counts: at
    /// info once a minute ([`crate::log::limited`]), at debug otherwise.
    fn log(&self, read: Duration, send: Duration, sent: u64) {
        let mut said = false;
        crate::log::limited("served_job_timing", |n| {
            said = true;
            tracing::info!("{}{}", self.line(read, send, sent), crate::log::more(n));
        });
        if !said {
            tracing::debug!("{}", self.line(read, send, sent));
        }
    }

    fn line(&self, read: Duration, send: Duration, sent: u64) -> String {
        use crate::remote::job_client::{ms, rate};
        format!(
            "job {} server: view {} ({} bytes, {}), queue {}, compile {}, \
             read outputs {}, send {} ({sent} bytes, {}); total {}",
            self.id,
            ms(self.view),
            self.received,
            rate(self.received, self.view),
            ms(self.queue),
            ms(self.compile),
            ms(read),
            ms(send),
            rate(sent, send),
            ms(self.began.elapsed()),
        )
    }
}

/// Numbers this process's jobs.
static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
/// The names ([`scratch_name`]) of this process's jobs' scratch dirs that exist or are being
/// made: a sweep ([`sweep_scratch`]) never removes them.
static LIVE: Mutex<BTreeSet<OsString>> = Mutex::new(BTreeSet::new());
/// Scratch roots a sweep may have left stale dirs in (a dir that could not be removed then, or
/// one of a process still running): swept again, off the job's path, when a job starts there.
static UNSWEPT: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// A blob a client sends into the store at a root.
type Sending = (PathBuf, NodeId, Digest);

/// The blobs jobs and pushes are receiving now, one at most per store, client and blob, and
/// the last [`CAME_MAX`] that came whole.
#[derive(Default)]
struct Receiving {
    now: BTreeSet<Sending>,
    came: BTreeSet<Sending>,
    came_order: VecDeque<Sending>,
}

/// Most blobs [`Receiving`] remembers came.
const CAME_MAX: usize = 4096;

static RECEIVING: LazyLock<Mutex<Receiving>> = LazyLock::new(Mutex::default);

/// Told when a blob leaves [`RECEIVING`].
static RECEIVED: Condvar = Condvar::new();

/// How often a job waiting for another job's blobs looks at its client.
const RECEIVING_POLL: Duration = Duration::from_millis(200);

/// The blobs of [`RECEIVING`] one job claimed: each is released once received, or when the
/// job ends (a failed or cancelled receive), so a waiting job asks its own client then.
struct Claims {
    root: PathBuf,
    client: NodeId,
    held: Vec<Digest>,
}

impl Claims {
    /// Claim each of `wanted` (of the store at `root`) no other job of `client` is receiving:
    /// those are this job's to ask for ([`Claims::held`]); the rest are returned, another
    /// job's.
    fn take(root: &Path, client: &NodeId, wanted: &[Digest]) -> (Claims, Vec<Digest>) {
        let mut g = lock(&RECEIVING);
        let (mine, others): (Vec<Digest>, Vec<Digest>) = wanted
            .iter()
            .partition(|d| g.now.insert((root.to_path_buf(), *client, **d)));
        let claims = Claims {
            root: root.to_path_buf(),
            client: *client,
            held: mine,
        };
        (claims, others)
    }

    /// Blob `d` came whole: another job of the client may take it from the store.
    fn received(&mut self, d: &Digest) {
        if let Some(i) = self.held.iter().position(|h| h == d) {
            self.held.swap_remove(i);
            let key = (self.root.clone(), self.client, *d);
            let mut g = lock(&RECEIVING);
            g.now.remove(&key);
            if g.came.insert(key.clone()) {
                g.came_order.push_back(key);
            }
            while g.came_order.len() > CAME_MAX {
                if let Some(old) = g.came_order.pop_front() {
                    g.came.remove(&old);
                }
            }
            RECEIVED.notify_all();
        }
    }
}

impl Drop for Claims {
    fn drop(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let mut g = lock(&RECEIVING);
        for d in self.held.drain(..) {
            g.now.remove(&(self.root.clone(), self.client, d));
        }
        RECEIVED.notify_all();
    }
}

/// Wait until no job receives any of `blobs` of `client` into the store at `root`, looking at
/// the client every [`RECEIVING_POLL`] (`gone`): those of them that came whole, or `None` if
/// it is gone.
fn wait_received(
    root: &Path,
    client: &NodeId,
    blobs: &[Digest],
    gone: &dyn Fn() -> bool,
) -> Option<Vec<Digest>> {
    let key = |d: &Digest| (root.to_path_buf(), *client, *d);
    let mut g = lock(&RECEIVING);
    loop {
        if !blobs.iter().any(|d| g.now.contains(&key(d))) {
            let came = blobs.iter().filter(|d| g.came.contains(&key(d)));
            return Some(came.copied().collect());
        }
        if gone() {
            return None;
        }
        g = RECEIVED
            .wait_timeout(g, RECEIVING_POLL)
            .unwrap_or_else(|p| p.into_inner())
            .0;
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The sessions of jobs with an id before their `Ready` (their inputs come, or they wait for a
/// token), by client and job, each with a number of its own.
type Early = HashMap<(NodeId, [u8; 16]), (u64, UnixStream)>;
static EARLY: LazyLock<Mutex<Early>> = LazyLock::new(Mutex::default);
/// Told when one leaves [`EARLY`].
static EARLY_LEFT: Condvar = Condvar::new();
/// The longest a job sent again waits for its earlier session to end.
const EARLY_ENDS: Duration = Duration::from_secs(5);

/// A job's place in [`EARLY`], until dropped.
struct EarlyJob {
    key: (NodeId, [u8; 16]),
    n: u64,
}

impl EarlyJob {
    /// Job `job` of `client` starts on `conn`. If an earlier session has it still, the client
    /// gave that one up and sent the job again: its way is dead, which this end would only
    /// learn by the silence. It is ended here, and waited for: it has [`Claims`] on the inputs.
    fn start(client: NodeId, job: [u8; 16], conn: &PeerConn) -> Option<EarlyJob> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if job == [0; 16] {
            return None;
        }
        let stream = conn.stream().ok()?;
        let (key, n) = ((client, job), NEXT.fetch_add(1, Ordering::Relaxed));
        let until = Instant::now() + EARLY_ENDS;
        let mut g = lock(&EARLY);
        while let Some((_, earlier)) = g.get(&key) {
            crate::sys::net::end(earlier);
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = EARLY_LEFT
                .wait_timeout(g, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        g.insert(key, (n, stream));
        Some(EarlyJob { key, n })
    }
}

impl Drop for EarlyJob {
    fn drop(&mut self) {
        let mut g = lock(&EARLY);
        if g.get(&self.key).is_some_and(|(n, _)| *n == self.n) {
            g.remove(&self.key);
        }
        EARLY_LEFT.notify_all();
    }
}

/// Serve one job session whose `Job` frame was `spec` (after the `Welcome`), from `origin`
/// (`machine:checkout-folder`, for the farm's details). The client of a kept job that breaks
/// is told why, on this session or the one that takes the job up.
pub fn run(
    state: &State,
    mut conn: PeerConn,
    spec: JobSpec,
    origin: String,
    client: NodeId,
) -> anyhow::Result<()> {
    let mut kept = None;
    let res = serve(state, &mut conn, spec, origin, client, &mut kept);
    if let (Err(e), Some(EndKept(k))) = (&res, &kept) {
        let why = Refusal::Failed(format!("{e:#}"));
        let _ = say(&conn, Some(k), PeerReply::Refuse(why));
    }
    res
}

/// [`run`]; `ended` is set once the job is kept.
fn serve(
    state: &State,
    conn: &mut PeerConn,
    mut spec: JobSpec,
    origin: String,
    client: NodeId,
    ended: &mut Option<EndKept>,
) -> anyhow::Result<()> {
    let mut timing = Timing {
        id: spec.id(),
        began: Instant::now(),
        view: Duration::ZERO,
        received: 0,
        queue: Duration::ZERO,
        compile: Duration::ZERO,
    };
    // Compiles of this machine's own queued at arrival come first: the client builds the
    // unit itself. So does a store that takes nothing new: the outputs would be
    // stored here.
    // The serve switch off (the farm's `serve off`): no new jobs, the running ones finish. The
    // same in a daemon that is being replaced: the next one takes them.
    if state.conns.draining()
        || state.admission.waiting_local() > 0
        || crate::remote::server::store_full(state)
        || !state.farm.serving(state)
    {
        return refuse_job(state, conn, &spec, Refusal::Busy);
    }
    // A speculative job takes a free slot or none: it never queues.
    if spec.speculative && (state.admission.remote_available() == 0 || others_wait(state)) {
        return refuse_job(state, conn, &spec, Refusal::Busy);
    }
    // A path the job names past one of its roots stays inside the job.
    if let Err(path) = paths_stay_inside(&spec) {
        bail!("a job path climbs out of the job: {path}");
    }
    // A cross job compiles for its target whatever this machine's host: named on the
    // command line, as the client's rustc reads it by default.
    let own_lld = spec.links
        && crate::key::argv_links_with_own_lld(
            &spec.args,
            spec.cross
                .as_ref()
                .map_or(&spec.toolchain_id.host, |c| &c.target),
        );
    if let Some(c) = &spec.cross {
        let host = state
            .opts
            .hooks
            .host_triple()
            .unwrap_or_else(crate::remote::server::host_triple);
        let apple = |t: &str| t.ends_with("-apple-darwin");
        if spec.links && !own_lld && !(apple(&spec.toolchain_id.host) && apple(&host)) {
            bail!("a linking job for a toolchain of another host");
        }
        if path_fit(&spec.toolchain_id.host, &host) == PathFit::Never {
            bail!(
                "a job of a {} client, whose paths a {host} machine does not write",
                spec.toolchain_id.host
            );
        }
        match crate::args::flag_values(&spec.args, &["--target"]).as_slice() {
            [] => spec.args.extend(["--target".to_string(), c.target.clone()]),
            [t] if *t == c.target => {}
            _ => bail!("a cross job whose --target is not {}", c.target),
        }
    }
    let scratch_root = state.opts.scratch_root.clone();
    // Stale scratch is swept at daemon start and when a removal failed, on a
    // thread of its own: never on a job's path.
    if lock(&UNSWEPT).remove(&scratch_root) {
        sweep_scratch_in_background(scratch_root.clone());
    }

    let Accepted {
        rustc,
        clippy,
        tc,
        peer_link,
    } = match accept(state, &spec, &scratch_root, own_lld) {
        Ok(a) => a,
        Err(r) => return refuse_job(state, conn, &spec, r),
    };
    // Taken: on the farm's details (with `cancel`) and in its origin's usage, which counts
    // no refused job.
    let krate = crate::daemon::handle::crate_name(&spec.args);
    let served = conn.stream().ok().map(|s| {
        let own = || crate::farm::book::host_triple(state);
        let target = crate::args::targets_of(&spec.args)
            .pop()
            .unwrap_or_else(own);
        state
            .farm
            .served(&krate, crate::farm::scrub(&target), origin, s)
    });
    // For the tidy pass's toolchains: a peer's job uses this one.
    state.janitor.toolchain_used(&tc);
    let tc12 = hex(&spec.toolchain)[..12].to_string();
    *state
        .stats
        .served_toolchains
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(tc12.clone())
        .or_default() += 1;
    // Per job: debug, so served jobs at agent scale never fill the day's log.
    tracing::debug!(
        toolchain = %tc12,
        links = spec.links,
        clippy,
        inputs = spec.inputs.len(),
        "serving a peer's job"
    );
    let sysroot = tc.sysroot.clone();
    // Output names depend on the target's cfg: the host's, as the client's, or a cross job's
    // target, from this toolchain (memoized per fingerprint).
    let target = spec
        .cross
        .as_ref()
        .map_or_else(|| tc.host.clone(), |c| c.target.clone());
    let cfg = (state.tcs)
        .target_cfg(&tc, &target, &[], Path::new("/"))
        .with_context(|| format!("the target cfg of {target}"))?;
    let client_args = parse_args(&spec.args, Path::new(&spec.cwd), &cfg)?;
    // A Unix client's job on a Windows machine: only what writes the same here
    // ([`crate::remote::job_client::crosses_path_style`]).
    let host = (state.opts.hooks.host_triple()).unwrap_or_else(crate::remote::server::host_triple);
    if path_fit(&spec.toolchain_id.host, &host) == PathFit::UnixOnWindows {
        let code = client_args.emit.is_empty()
            || (client_args.emit.iter())
                .any(|e| !matches!(e.kind, EmitKind::Metadata | EmitKind::DepInfo));
        if spec.links || (code && client_args.debuginfo) || client_args.input_relative {
            bail!("a Unix client's job whose output a Windows machine writes otherwise");
        }
    }
    // Its rustc names each source file as the client's would, by a remap of its own.
    let unix_on_windows =
        cfg!(windows) && !crate::remote::crossing::windows(&spec.toolchain_id.host);
    // An input at a path rustc writes is never wanted nor placed: the client sends
    // none, and a read-only view file there would make rustc refuse to compile.
    let outputs = job_outputs(&client_args, &spec.roots)?;
    // The blobs sent ahead, by the sizes the job lists them at, before any input goes.
    let ahead = ahead_sizes(&spec)?;
    spec.inputs
        .retain(|i| !outputs.iter().any(|o| o == Path::new(&i.path)));

    // Inputs: hold them all against eviction until the job's view of them exists.
    let store = state.stores.store_at(&state.opts.store_root)?;
    let mut wanted: Vec<Digest> = spec.inputs.iter().map(|i| i.digest).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let held = store.pending(&wanted);
    // The blobs the client proved it holds: the job reads these only (and the blobs the client
    // sends), and the client's frames and the outputs go against no others.
    let claims = (spec.inputs.iter().map(|i| (i.digest, i.proof))).chain(spec.proofs.clone());
    let proven = crate::remote::basis::proven(&store, &client, &state.node, claims);
    spec.earlier.retain(|(_, d)| proven.contains(d));
    let sizes = input_sizes(&spec.inputs)?;
    let missing = missing_inputs(&store, &spec.inputs, &proven);
    let shipped = (missing.iter()).fold(0u64, |n, d| n.saturating_add(sizes[d]));
    let ahead_bytes = (ahead.iter()).fold(0u64, |n, (_, size)| n.saturating_add(*size));
    // More to receive than this machine would ship for a unit of its own: the client builds
    // it.
    if shipped.max(ahead_bytes) > state.cfg().remote_max_ship_bytes() {
        return refuse_job(state, conn, &spec, Refusal::Busy);
    }
    let early = EarlyJob::start(client, spec.job, conn);
    let inputs = (&spec.inputs[..], &sizes);
    let received = receive_inputs(state, conn, &store, &client, inputs, &ahead, proven)?;
    let Some(received) = received else {
        return Ok(());
    };
    timing.received = (received.iter()).fold(0u64, |n, (_, size)| n.saturating_add(*size));
    let job = Scratch::create(&scratch_root)?;
    let view = materialize(&store, &spec, &client_args, &outputs, job.path(), &|| {
        conn.progress()
    });
    if let Err(e) = view {
        // As it would be on every try: the client compiles it itself.
        if e.is::<OneFileHere>() {
            return refuse(conn, Refusal::Failed(e.to_string()));
        }
        return Err(e);
    }
    drop(held);
    timing.view = timing.began.elapsed();

    // Admission: one implicit token as a remote holder, waited for with heartbeats,
    // taken only once the view is made. A client found gone (a heartbeat fails) wakes
    // the wait, which then gives up: its view and queue place go at once.
    conn.waiting(true);
    // Another job's slot held by a speculative one: that one gives it up.
    if !spec.speculative && state.admission.remote_available() == 0 {
        state.spec_runs.preempt_one();
    }
    let ticket = state.admission.ticket(Kind::Remote);
    state.opts.hooks.fire(HookPoint::JobQueued);
    let waker = ticket.waker();
    conn.on_dead(Some(Arc::new(move || waker.wake())));
    let waits = state.peer_waits.enter(client);
    let slot = ticket.wait(&|| conn.dead());
    drop(waits);
    conn.on_dead(None);
    let Some(slot) = slot.filter(|_| !conn.dead()) else {
        crate::log::limited("peer_job_gone", |n| {
            tracing::info!(
                "a peer's queued job ended: its client is gone{}",
                crate::log::more(n)
            )
        });
        return Ok(());
    };
    timing.queue = timing.began.elapsed() - timing.view;
    conn.send(&PeerReply::Ready {
        queued_us: u64::try_from(timing.queue.as_micros()).unwrap_or(u64::MAX),
    })?;
    state.opts.hooks.fire(HookPoint::JobRunning);
    // A job with an id runs on when its session ends, for a reattach.
    let kept =
        (spec.job != [0; 16]).then(|| Kept::register(spec.job, client, state.opts.detach_grace));
    *ended = kept.clone().map(EndKept);
    drop(early);
    let inbox = match &kept {
        Some(k) => Some(super::detach::inbox(conn, k, 0)?),
        None => None,
    };
    let kept = kept.as_deref();

    let args = scratch_args(
        &spec.args,
        &spec.roots,
        job.path(),
        platform::current(),
        spec.links && !own_lld,
    );
    let mut args = peer_sysroot_remaps(
        &args,
        spec.roots.len(),
        &sysroot,
        &tc.commit,
        unix_on_windows,
    );
    let named = unix_on_windows.then(|| {
        let names = source_names(&spec, &client_args, job.path());
        for (from, to) in &names {
            args.push(format!("--remap-path-prefix={from}={to}"));
        }
        names
            .into_iter()
            .map(|(from, _)| from)
            .collect::<Vec<String>>()
    });
    let args = if unix_on_windows {
        vec![format!("@{}", argfile(job.path(), &args)?.display())]
    } else {
        args
    };
    let aliased = if unix_on_windows || !super::alias::takes(&client_args) {
        Vec::new()
    } else {
        alias_sources(&spec, job.path())?
    };
    let own: &[String] = match super::alias::takes(&client_args) {
        true => &[],
        false => &spec.own_env,
    };
    let mut env = scratch_env(&spec.env, &spec.roots, job.path(), own);
    for n in &aliased {
        let value = spec
            .env
            .iter()
            .find(|(k, _)| k == n)
            .map(|(_, v)| v.clone());
        env.extend(super::alias::alias(n).zip(value));
    }
    let dev = peer_link.as_ref().map(|(d, _)| d.as_path());
    let own = peer_env(job.path(), dev, spec.links && !own_lld)?;
    set_own(&mut env, own);
    let mut free = 0;
    if let Some(auth) = slot.codegen_jobserver(crate::daemon::slots::Rank::default()) {
        free = crate::daemon::jobserver::free(&auth);
        let vars = crate::wrapper::jobserver_env(|_| None, &auth);
        let vars = vars.into_iter().map(|(k, v)| (k.to_string(), v));
        set_own(&mut env, vars.collect());
    }
    let cwd = under(job.path(), &spec.cwd)?;
    let parsed = parse_args(&expand_argfile(&args)?, &cwd, &cfg)?;
    // As it runs, whatever its roots are (`/` is one no path is moved by).
    if let Some(o) = written_outside(&crate::outputs::expected_outputs(&parsed), job.path()) {
        bail!("a job output lies outside the job: {}", o.display());
    }
    let back =
        |b: &[u8]| super::alias::restored(&strip_scratch(b, job.path(), unix_on_windows), &aliased);

    let started = SystemTime::now();
    // Long-lived next to the daemon's other threads' `Command::output` calls: it gets its
    // stdio and nothing else.
    // One front-end thread where the client's build goes on with the rmeta while the rest is
    // compiled: should this job be lost then, the client writes the same one again
    // (`crate::dev`). (Arguments in a file keep their one, too.)
    let same_srcs = crate::key::srcs_at(&sysroot) == crate::key::srcs_of(&spec.args);
    let threaded = if same_srcs && streams_early(&parsed) {
        None
    } else {
        crate::dev::with_threads(&args, free)
    };
    let args = threaded.as_ref().unwrap_or(&args);
    let again = same_srcs && !crate::dev::several_threads(&expand_argfile(args)?);
    let run = rustc_spec(&rustc, clippy, args, &env, &cwd);
    let priority = crate::power::job_priority();
    let mut child = Child::new(
        crate::spawn::with_priority(priority, || {
            spawn_long_lived(&run, [Io::Null, Io::Pipe, Io::Pipe], &[], false)
        })
        .with_context(|| format!("running {}", rustc.display()))?,
        &state.admission,
    );
    if priority == crate::power::JobPriority::Waited {
        crate::sys::lower_priority(child.proc.pid, crate::daemon::lead::COMPILE_NICE);
    }
    // Its memory counts as it takes it, not on top of what it took.
    slot.bind_rustc(child.proc.pid, crate::daemon::memory::DEFAULT_OTHER);
    // A client found gone (a heartbeat fails) ends its rustc at once. The pid is
    // killed only while unreaped, so it is never another process's.
    let unreaped = Arc::new(std::sync::Mutex::new(Some(child.proc.pid)));
    let _unhook = Unhook(conn, unreaped.clone());
    let speculative = (spec.speculative).then(|| state.spec_runs.register(unreaped.clone()));
    let live = unreaped.clone();
    let kill = move || {
        if let Some(pid) = *live.lock().unwrap_or_else(|p| p.into_inner()) {
            // Our child, exited at most (a zombie): its pid is not reused yet.
            end_tree(pid);
        }
    };
    match kept {
        Some(k) => {
            k.on_kill(Box::new(kill));
            let lose = ended.as_ref().map(|e| e.0.clone()).expect("kept");
            conn.on_dead(Some(Arc::new(move || lose.lost(0))));
        }
        None => conn.on_dead(Some(Arc::new(kill))),
    }
    // The run vouches for itself by its output and its CPU time: one that does neither for
    // `stall` gets no more heartbeats (its client falls back on the silence), and is ended
    // twice `remote_silence` later.
    conn.waiting(false);
    conn.progress();
    let pid = child.proc.pid;
    let running = std::sync::atomic::AtomicBool::new(true);
    let mut early = (0u64, None);
    let own_roots = (!spec.own_env.is_empty()).then_some(&spec.roots[..]);
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let stop_rx = std::sync::Mutex::new(stop_rx);
    let gives_up = state.opts.stall + state.opts.remote_silence * 2;
    std::thread::scope(|sc| -> anyhow::Result<()> {
        let watch = || {
            let mut last = None;
            let mut moved = Instant::now();
            while running.load(Ordering::Relaxed) {
                let cpu: u64 = (crate::daemon::procwatch::tree_cpus(pid).iter())
                    .map(|(_, ns)| ns)
                    .sum();
                if let Some(s) = &speculative
                    && (state.admission.waiting_local() > 0 || others_wait(state))
                {
                    s.preempt();
                    return;
                }
                if kept.is_some_and(Kept::abandoned) {
                    crate::log::limited("job_abandoned", |n| {
                        tracing::info!(
                            "a peer's job nobody came back for: ended{}",
                            crate::log::more(n)
                        )
                    });
                    if let Some(pid) = *unreaped.lock().unwrap_or_else(|p| p.into_inner()) {
                        end_tree(pid);
                    }
                    return;
                }
                if last != Some(cpu) {
                    last = Some(cpu);
                    moved = Instant::now();
                    conn.progress();
                    if let Some(k) = kept {
                        k.progress();
                    }
                } else if moved.elapsed() >= gives_up {
                    tracing::warn!(
                        "a peer's job made no progress for {} s: ended",
                        gives_up.as_secs()
                    );
                    if let Some(pid) = *unreaped.lock().unwrap_or_else(|p| p.into_inner()) {
                        end_tree(pid);
                    }
                    return;
                }
                let _ = stop_rx
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .recv_timeout(CPU_LOOK);
            }
        };
        (std::thread::Builder::new().name("mmrc-job-watch".into()))
            .spawn_scoped(sc, watch)
            .context("starting the job's watch")?;
        let read = (|| {
            for (stdout, line) in spawn_readers(&mut child.proc)? {
                conn.progress();
                child.said_error |= !stdout && crate::sys::says_error(&line);
                let line = back(&line);
                let metadata = !stdout
                    && again
                    && early.0 == 0
                    && is_artifact_line(&line).is_some_and(|(_, emit)| emit == "metadata");
                say(
                    conn,
                    kept,
                    if stdout {
                        PeerReply::Stdout(line)
                    } else {
                        PeerReply::Stderr(line)
                    },
                )?;
                if metadata && aliased.is_empty() {
                    early = stream_clean_rmeta(
                        state,
                        conn,
                        kept,
                        &parsed,
                        job.path(),
                        named.as_deref(),
                        spec.wire.level,
                        (&store, &spec.earlier),
                        own_roots,
                    )?;
                }
            }
            Ok(())
        })();
        running.store(false, Ordering::Relaxed);
        drop(stop_tx);
        read
    })?;
    wait_unreaped(child.proc.pid);
    slot.rustc_exited();
    state.opts.hooks.fire(HookPoint::JobRustcDone);
    drop(_unhook);
    let code = child.wait()?;
    if let Some(s) = speculative {
        let preempted = s.preempted();
        drop(s);
        if preempted {
            state.stats.served_preempted.fetch_add(1, Ordering::Relaxed);
            drop(slot);
            say(conn, kept, PeerReply::Refuse(Refusal::Preempted))?;
            return Ok(());
        }
    }
    // Cancelled by its client: nobody takes its result.
    if kept.is_some_and(|k| k.abandoned()) {
        drop(slot);
        return Ok(());
    }
    timing.compile = timing.began.elapsed() - timing.view - timing.queue;
    if let Some(s) = &served {
        s.ended(if code == 0 {
            crate::farm::JobEnd::Done
        } else {
            crate::farm::JobEnd::Failed
        });
    }
    state.stats.served_jobs.fetch_add(1, Ordering::Relaxed);
    let ms = started.elapsed().map_or(0, |d| d.as_millis());
    (state.stats.served_ms).fetch_add(u64::try_from(ms).unwrap_or(u64::MAX), Ordering::Relaxed);
    if spec.links {
        state.stats.served_link_jobs.fetch_add(1, Ordering::Relaxed);
    }
    if code != 0 {
        state.opts.hooks.count_named(|| {
            format!(
                "job_failed:{}",
                parsed.crate_name.as_deref().unwrap_or_default()
            )
        });
        // The token goes now, the view once the client has its answer.
        drop(slot);
        say(conn, kept, PeerReply::Exit { code })?;
        state.opts.hooks.fire(HookPoint::BeforeJobOutput);
        drop(job);
        return Ok(());
    }

    send_results(
        state,
        conn,
        &store,
        spec.wire,
        &parsed,
        started,
        job,
        slot,
        timing,
        named.as_deref(),
        early,
        again,
        spec.push,
        &spec.earlier,
        kept.zip(inbox.as_ref()),
        own_roots,
        &aliased,
    )
}

/// At rustc's metadata artifact line: stream the job's rmeta to the client, with its `.d` as
/// the client reads it, when nothing the compile has read so far can have put the peer's own
/// paths into its code ([`settled_at_metadata`]) and the rmeta names neither the job's scratch
/// dir nor this machine's state dir (with `named`, only when that `.d` lists only those
/// names), against the earlier version of it the client named in `earlier` when `store` has
/// it. Returns the plaintext bytes streamed (0 when it was not) and the digest of the rmeta
/// streamed.
#[allow(clippy::too_many_arguments)]
fn stream_clean_rmeta(
    state: &State,
    conn: &PeerConn,
    kept: Option<&Kept>,
    parsed: &RustcArgs,
    job: &Path,
    named: Option<&[String]>,
    level: i8,
    earlier: (&Store, &[(String, Digest)]),
    own_roots: Option<&[String]>,
) -> io::Result<(u64, Option<Digest>)> {
    let Some(r) = rmeta_path(parsed) else {
        return Ok((0, None));
    };
    let needles = needles(job, &state.paths.dir);
    let back = |b: &[u8]| strip_scratch(b, job, named.is_some());
    let raw = match dep_info_path(parsed).map(std::fs::read) {
        Some(Ok(b)) => b,
        Some(Err(_)) => return Ok((0, None)),
        None => Vec::new(),
    };
    if !settled_at_metadata(parsed, &raw, &needles)
        || named.is_some_and(|n| super::winpaths::names_cover(&raw, n).is_err())
        || own_roots.is_some_and(|r| read_by_own_path(&raw, job, r).is_some())
    {
        return Ok((0, None));
    }
    let dep_text = strip_dep_info(&raw, job, named.is_some());
    if !matches!(
        store::classify_with_progress(&r, &needles, &|| conn.progress()),
        Ok(Occurrence::None)
    ) {
        return Ok((0, None));
    }
    let Ok(data) = std::fs::read(&r) else {
        return Ok((0, None));
    };
    let path = String::from_utf8_lossy(&back(r.as_os_str().as_encoded_bytes())).into_owned();
    let base = earlier_rmeta(earlier.0, earlier.1, &path);
    let base = base.as_ref().map(|(d, b)| (*d, b.as_slice()));
    let n = stream_rmeta(conn, kept, path, dep_text, &data, level, base)?;
    Ok((n, (n > 0).then(|| *blake3::hash(&data).as_bytes())))
}

/// Whether a compile has a proc macro among its `--extern`s (or something else that is neither
/// an rlib nor an rmeta).
fn uses_macros(parsed: &RustcArgs) -> bool {
    parsed.externs.iter().any(|e| {
        e.path.as_ref().is_some_and(|p| {
            !matches!(
                p.extension().and_then(OsStr::to_str),
                Some("rlib" | "rmeta")
            )
        })
    })
}

/// Whether a job's rmeta can be with the client well before the job's end: rustc goes on to
/// generate code after it, and no macro keeps it back ([`settled_at_metadata`]).
fn streams_early(parsed: &RustcArgs) -> bool {
    use crate::args::EmitKind;
    let emits = |k| parsed.emit.iter().any(|e| e.kind == k);
    emits(EmitKind::Metadata) && emits(EmitKind::Link) && !uses_macros(parsed)
}

/// Whether a compile's rmeta, clean of `needles` at its metadata artifact line, is the one a
/// compile on the client writes even if its other outputs later name one of them: the
/// compile uses no proc macro (an `--extern` that is neither an rlib nor an rmeta), and no
/// variable its `.d` (`dep_info`, as rustc wrote it) records as read has a value that names
/// one. A path read so (`env!("CARGO_MANIFEST_DIR")` in a function body) can land in the
/// crate's code and its hash but not in the rmeta's bytes.
fn settled_at_metadata(parsed: &RustcArgs, dep_info: &[u8], needles: &[Vec<u8>]) -> bool {
    if uses_macros(parsed) {
        return false;
    }
    let Ok(d) = crate::depinfo::parse_dep_file(dep_info) else {
        return false;
    };
    !d.info().env.iter().any(|(_, v)| {
        v.as_ref().is_some_and(|v| {
            needles
                .iter()
                .any(|n| v.as_bytes().windows(n.len()).any(|w| w == n.as_slice()))
        })
    })
}

/// Stream the rmeta `data` to the client as `path` with its `.d` `dep_info`: a
/// [`PeerReply::Rmeta`] with the first part, then [`PeerReply::RmetaMore`] parts, each of at
/// most [`BLOB_CHUNK`] plaintext bytes encoded at `level`. Nothing is sent for an rmeta over
/// [`RMETA_MAX`] or a first part that does not fit a frame: the client pulls it as an
/// output. Parts go against `base` (an earlier version the client holds: its digest and
/// bytes) where that saves ([`xfer::encode_against`]). Returns the plaintext bytes sent.
fn stream_rmeta(
    conn: &PeerConn,
    kept: Option<&Kept>,
    path: String,
    dep_info: Vec<u8>,
    data: &[u8],
    level: i8,
    base: Option<(Digest, &[u8])>,
) -> io::Result<u64> {
    let level = level.clamp(0, xfer::LEVEL_MAX);
    let first = data.len().min(BLOB_CHUNK);
    if data.len() as u64 > RMETA_MAX || !rmeta_fits(path.len(), dep_info.len(), first as u64) {
        return Ok(0);
    }
    let (enc, part) = xfer::encode_against(level, data[..first].to_vec(), 0, base);
    say(
        conn,
        kept,
        PeerReply::Rmeta {
            path,
            dep_info,
            size: data.len() as u64,
            enc,
            data: part,
        },
    )?;
    for (i, part) in data[first..].chunks(BLOB_CHUNK).enumerate() {
        conn.progress();
        let at = (first + i * BLOB_CHUNK) as u64;
        let (enc, data) = xfer::encode_against(level, part.to_vec(), at, base);
        say(conn, kept, PeerReply::RmetaMore { enc, data })?;
    }
    Ok(data.len() as u64)
}

/// Most bytes of an earlier rmeta read to stream a new one against.
const EARLIER_RMETA_MAX: u64 = 64 << 20;

/// The earlier version of the rmeta at client path `path` that `earlier` names, from `store`:
/// its digest and bytes.
fn earlier_rmeta(
    store: &Store,
    earlier: &[(String, Digest)],
    path: &str,
) -> Option<(Digest, Vec<u8>)> {
    let (_, d) = earlier.iter().find(|(p, _)| p == path)?;
    let mut r = store.open_blob(d).ok()?;
    let mut bytes = Vec::new();
    io::Read::take(&mut r, EARLIER_RMETA_MAX + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= EARLIER_RMETA_MAX).then_some((*d, bytes))
}

/// Mark each loose object among `outputs` (whose files are `files`, in the same order) that
/// is a member of the unit's rlib, byte for byte, as [`RemoteOutput::within`] the rlib:
/// matched by name and size, then by the digest of the member's bytes.
fn members_within(files: &[PathBuf], outputs: &mut [RemoteOutput], progress: &dyn Fn()) {
    let Some(r) = files
        .iter()
        .position(|f| f.extension().is_some_and(|e| e == "rlib"))
    else {
        return;
    };
    let objects = files
        .iter()
        .any(|f| f.extension().is_some_and(|e| e == "o"));
    if !objects {
        return;
    }
    let Ok(mut rlib) = std::fs::File::open(&files[r]) else {
        return;
    };
    let Ok(members) = super::archive::members(&mut rlib, outputs[r].size) else {
        return;
    };
    let base = outputs[r].digest;
    for (f, o) in files.iter().zip(outputs.iter_mut()) {
        if f.extension().is_none_or(|e| e != "o") {
            continue;
        }
        let name = f.file_name().map(|n| n.to_string_lossy().into_owned());
        let Some(m) = members
            .iter()
            .find(|m| Some(&m.name) == name.as_ref() && m.size == o.size)
        else {
            continue;
        };
        progress();
        let mut h = blake3::Hasher::new();
        let hashed = io::Seek::seek(&mut rlib, io::SeekFrom::Start(m.offset))
            .and_then(|_| io::copy(&mut (&mut rlib).take(m.size), &mut h));
        if hashed.is_ok_and(|n| n == m.size) && *h.finalize().as_bytes() == o.digest {
            o.within = Some((base, m.offset));
        }
    }
}

/// Ends the keeping of a job when its own thread is done.
struct EndKept(Arc<Kept>);

impl Drop for EndKept {
    fn drop(&mut self) {
        self.0.ended();
    }
}

/// Send `r` to the client: kept for a reattach when the job is `kept`, and then sent on
/// `conn` only while it serves the client.
fn say(conn: &PeerConn, kept: Option<&Kept>, r: PeerReply) -> io::Result<()> {
    match kept {
        None => conn.send(&r),
        Some(k) => {
            if k.keep(&r) {
                let _ = conn.send(&r);
            }
            Ok(())
        }
    }
}

/// How a discarded job's reason ends when one of its outputs names this machine's job dir or
/// state dir.
pub const NAMES_SCRATCH: &str = "names the peer's scratch or state dir";

/// Step 6, once rustc has exited 0 in `job` (holding `slot`): scan, stream the rmeta unless
/// `early` bytes of it streamed already, or the client could not write it `again` (it goes with
/// the outputs then), `Exit`, store the outputs and send `Outputs` (or `Exit` and `Discarded`), then serve the pulls until
/// `Done`. `timing` goes to the debug log once the client is done. With `named` (a Unix
/// client's job here, on Windows: where each source file that got the client's name sits),
/// every file the `.d` lists must be one of them ([`super::winpaths::names_cover`]).
#[allow(clippy::too_many_arguments)]
fn send_results(
    state: &State,
    conn: &mut PeerConn,
    store: &Store,
    wire: Wire,
    parsed: &RustcArgs,
    started: SystemTime,
    job: Scratch,
    slot: SlotGuard,
    timing: Timing,
    named: Option<&[String]>,
    early: (u64, Option<Digest>),
    again: bool,
    push: bool,
    earlier: &[(String, Digest)],
    kept: Option<(&Kept, &std::sync::mpsc::Receiver<PeerMsg>)>,
    own_roots: Option<&[String]>,
    aliased: &[String],
) -> anyhow::Result<()> {
    let (kept, inbox) = (kept.map(|k| k.0), kept.map(|k| k.1));
    let reading = Instant::now();
    let mut needles = needles(job.path(), &state.paths.dir);
    // The other name of a variable in the program itself (what a failed `assert!` prints).
    needles.extend((aliased.iter()).filter_map(|n| Some(super::alias::alias(n)?.into_bytes())));
    let needles = crate::bitscan::with_packed(parsed, needles);
    let back = |b: &[u8]| strip_scratch(b, job.path(), named.is_some());
    // The `.d` names the client's paths by design and is not scanned, nor are a link's side
    // files, which name the job's scratch dir ([`crate::outputs::is_link_side_file`]); every
    // other output is, before anything of it leaves.
    let dep_info = dep_info_path(parsed);
    let mut dep_text = Vec::new();
    if let Some(d) = &dep_info
        && let Ok(b) = std::fs::read(d)
    {
        let wrong = match (named, own_roots) {
            (Some(n), _) => super::winpaths::names_cover(&b, n).err(),
            (None, Some(r)) => {
                read_by_own_path(&b, job.path(), r).map(|f| format!("read its own {f}"))
            }
            (None, None) => None,
        };
        if let Some(why) = wrong {
            drop(slot);
            say(conn, kept, PeerReply::Exit { code: 0 })?;
            state.opts.hooks.fire(HookPoint::BeforeJobOutput);
            say(
                conn,
                kept,
                PeerReply::Discarded(format!("the peer's rustc {why}")),
            )?;
            drop(job);
            return Ok(());
        }
        dep_text = strip_dep_info(&b, job.path(), named.is_some());
        if !aliased.is_empty() {
            dep_text = super::alias::restored_dep_info(&dep_text, aliased);
        }
        crate::daemon::ingest::write_atomic(d, &dep_text, 0o644)?;
    }
    let files = all_outputs(parsed, started);
    let client_path =
        |f: &Path| String::from_utf8_lossy(&back(f.as_os_str().as_encoded_bytes())).into_owned();
    let scanned = |f: &&PathBuf| {
        Some(*f) != dep_info.as_ref() && !crate::outputs::is_link_side_file(parsed, f)
    };
    for f in files.iter().filter(scanned) {
        let why = match store::classify_with_progress(f, &needles, &|| conn.progress()) {
            Ok(Occurrence::None) => continue,
            Ok(_) => NAMES_SCRATCH,
            Err(e) if e.kind() == io::ErrorKind::NotFound => "was not written",
            Err(e) => return Err(e.into()),
        };
        let msg = format!("{} {why}", client_path(f));
        drop(slot);
        say(conn, kept, PeerReply::Exit { code: 0 })?;
        state.opts.hooks.fire(HookPoint::BeforeJobOutput);
        say(conn, kept, PeerReply::Discarded(msg))?;
        drop(job);
        return Ok(());
    }
    let (mut sent, mut streamed_digest) = early;
    if sent == 0
        && again
        && let Some(r) = rmeta_path(parsed)
        && let Ok(data) = std::fs::read(&r)
    {
        let path = client_path(&r);
        let base = earlier_rmeta(store, earlier, &path);
        let base = base.as_ref().map(|(d, b)| (*d, b.as_slice()));
        sent += stream_rmeta(conn, kept, path, dep_text, &data, wire.level, base)?;
        streamed_digest = (sent > 0).then(|| *blake3::hash(&data).as_bytes());
    }
    // The client has the rmeta that streamed: it is not pushed.
    let streamed = (sent > 0)
        .then(|| rmeta_path(parsed).map(|r| client_path(&r)))
        .flatten();
    say(conn, kept, PeerReply::Exit { code: 0 })?;
    state.opts.hooks.fire(HookPoint::BeforeJobOutput);
    conn.waiting(false);

    let mut stored = store.pending(&[]);
    let mut outputs = Vec::new();
    for f in &files {
        let meta = std::fs::metadata(f)?;
        let digest = stored.put_blob_with_progress(f, &|| conn.progress())?;
        outputs.push(RemoteOutput {
            path: client_path(f),
            digest,
            executable: meta.permissions().mode() & 0o111 != 0,
            size: meta.len(),
            within: None,
        });
    }
    members_within(&files, &mut outputs, &|| conn.progress());
    // The token goes now; `job`'s view (nothing reads it any more: the
    // outputs are in the store) goes as this returns, not while the client waits for this.
    drop(slot);
    // From here on a client slow to take them holds up nothing but this thread.
    conn.patient()?;
    let read = reading.elapsed();
    let sending = Instant::now();
    // Pushed: the outputs too small for the client to hold part of one from an earlier
    // attempt (it resumes larger ones by pulling them from where it stopped).
    let mut pushed: Vec<(Digest, u64)> = Vec::new();
    for o in &outputs {
        if Some(&o.path) != streamed.as_ref()
            && o.size < crate::store::PARTIAL_STEP
            && o.within.is_none()
            && !pushed.iter().any(|(d, _)| *d == o.digest)
        {
            pushed.push((o.digest, 0));
        }
    }
    let named = earlier.len();
    // Each output with the earlier version of it the client holds, when this store has it.
    let earlier: Vec<(Digest, Digest)> = (outputs.iter())
        .filter_map(|o| {
            let (_, e) = earlier
                .iter()
                .find(|(p, e)| *p == o.path && *e != o.digest)?;
            store.has_blob(e).then_some((o.digest, *e))
        })
        .collect();
    if named > 0 {
        tracing::debug!(
            "outputs against earlier versions: {} of the {named} the client named",
            earlier.len()
        );
    }
    // The client stores the rmeta that streamed before it takes the outputs, when the bytes
    // that streamed are the output's.
    let held: Vec<Digest> = (outputs.iter())
        .filter(|o| Some(&o.path) == streamed.as_ref() && Some(o.digest) == streamed_digest)
        .map(|o| o.digest)
        .collect();
    let pulls = Pulls {
        outputs: outputs.iter().map(|o| o.digest).collect(),
        held,
        earlier,
    };
    if let Some(k) = kept {
        k.set_pulls(pulls.clone());
    }
    say(conn, kept, PeerReply::Outputs(outputs))?;
    if push && kept.is_none_or(Kept::own_session) {
        let pushing = conn
            .send(&PeerReply::Pushed(pushed.iter().map(|(d, _)| *d).collect()))
            .and_then(|()| send_blobs_against(state, conn, store, &pushed, wire, &pulls));
        match pushing {
            Ok(n) => sent += n,
            // A kept job's client takes it up again on another session and pulls.
            Err(_) if kept.is_some() => {}
            Err(e) => return Err(e.into()),
        }
    }
    if let (Some(k), Some(inbox)) = (kept, inbox) {
        if k.own_session() {
            match super::detach::serve_pulls(state, conn, store, inbox, &mut sent, &pulls) {
                Ok(true) => k.finish(),
                Ok(false) | Err(_) => k.lost(0),
            }
        }
        k.wait_over();
        timing.log(read, sending.elapsed(), sent);
        return Ok(());
    }
    loop {
        match conn.recv(Some(client_busy_max(state))) {
            Ok(PeerMsg::Pull { list, wire }) => {
                conn.progress();
                sent += send_blobs_against(state, conn, store, &list, wire, &pulls)?;
            }
            Ok(PeerMsg::Done) => break,
            Ok(other) => bail!("unexpected {other:?} after Outputs"),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        }
    }
    timing.log(read, sending.elapsed(), sent);
    Ok(())
}

/// What rustc makes of `path` under `remaps` (FROM, TO): the last remap whose FROM is a whole
/// path prefix of it replaces that prefix; with none, the path itself. On Windows, a Unix
/// client's path (`/` first) maps as that client's rustc maps it, `/` between components
/// ([`super::winpaths::unix_remapped`]).
fn map_path(remaps: &[(&str, &str)], path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) && text.starts_with('/') {
        return super::winpaths::unix_remapped(remaps, &text).unwrap_or(text);
    }
    for (from, to) in remaps.iter().rev() {
        if let Ok(rest) = path.strip_prefix(from) {
            return if rest.as_os_str().is_empty() {
                to.to_string()
            } else {
                Path::new(to).join(rest).display().to_string()
            };
        }
    }
    path.display().to_string()
}

/// What a job this machine accepts runs with ([`accept`]).
struct Accepted {
    rustc: PathBuf,
    /// Run as `clippy-driver` (the fingerprint covers it).
    clippy: bool,
    tc: Arc<Toolchain>,
    peer_link: Option<(PathBuf, LinkIdentity)>,
}

/// Step 1: the refusal for a job this machine can't run as the client would, or the tools it
/// runs with.
fn accept(
    state: &State,
    spec: &JobSpec,
    scratch_root: &Path,
    own_lld: bool,
) -> Result<Accepted, Refusal> {
    // The same lookup as `HasToolchain` (`HasTarget`) answers with, but that one with the std
    // sources the client's has is taken first: its rmeta can go ahead (`crate::key::Srcs`). For
    // a job that links, one with the client's linker pieces before that.
    let like = Some(crate::key::srcs_of(&spec.args));
    let found = match &spec.cross {
        None => {
            let (fp, id) = (&spec.toolchain, &spec.toolchain_id);
            let link = spec.link_tools.filter(|_| spec.links);
            crate::remote::server::find_tools(&state.tcs, fp, id, link, like)
        }
        Some(c) => crate::remote::server::find_target_tools(
            state,
            &spec.toolchain_id,
            spec.clippy,
            &c.target,
            &c.identity,
            like,
        ),
    };
    let Some((tools, tc)) = found else {
        let wanted = spec.cross.as_ref().map_or(spec.toolchain, |c| c.identity);
        return Err(Refusal::NoToolchain(wanted));
    };
    // The fingerprint names the tool set: a clippy unit's covers `clippy-driver`.
    let clippy = tools.len() > 1;
    if spec.clippy && !clippy {
        return Err(Refusal::NoClippy);
    }
    if spec.clippy
        && let Some(own) = own_clippy_config(spec, scratch_root)
    {
        return Err(Refusal::ClippyConfig(own.display().to_string()));
    }
    link_tools_fit(spec, &tc)?;
    let rustc = tools.last().expect("tools is not empty").clone();
    let peer_link = peer_link(state);
    if spec.links && !own_lld {
        let ours = state
            .opts
            .hooks
            .link_identity()
            .or_else(|| peer_link.as_ref().map(|(_, id)| id.clone()));
        let fits = matches!((&spec.link, &ours), (Some(c), Some(p)) if c.compatible(p).is_ok());
        if !fits {
            return Err(Refusal::Link {
                local: describe(spec.link.as_ref()),
                peer: describe(ours.as_ref()),
            });
        }
    }
    Ok(Accepted {
        rustc,
        clippy,
        tc,
        peer_link,
    })
}

/// A linking job named by the fingerprint may run the toolchain's linker pieces (`rust-lld`, the
/// `rust-objcopy` that strips), which the fingerprint leaves out: then
/// ([`crate::key::runs_link_tools`]) the client's ([`JobSpec::link_tools`]) and `tc`'s must be
/// the same. A job named by its target identity
/// (`spec.cross`) links with the target's own `rust-lld`, whose output is the same on every
/// host.
fn link_tools_fit(spec: &JobSpec, tc: &Toolchain) -> Result<(), Refusal> {
    if !spec.links
        || spec.cross.is_some()
        || spec.link_tools == Some(tc.link_tools)
        || !crate::key::runs_link_tools(&spec.args, &tc.host)
    {
        return Ok(());
    }
    let short =
        |d: Option<Digest>| d.map_or_else(|| "none".to_string(), |d| hex(&d)[..12].to_string());
    Err(Refusal::Link {
        local: format!("toolchain linker pieces {}", short(spec.link_tools)),
        peer: format!("toolchain linker pieces {}", short(Some(tc.link_tools))),
    })
}

fn refuse(conn: &PeerConn, r: Refusal) -> anyhow::Result<()> {
    crate::log::limited(
        "peer_job_refused",
        |n| tracing::info!(refusal = %r, "refused a peer's job{}", crate::log::more(n)),
    );
    conn.send(&PeerReply::Refuse(r))?;
    Ok(())
}

/// [`refuse`] job `spec`, then take the blobs its client sends ahead ([`drain_ahead`]), so
/// the refusal reaches the client before the session ends.
fn refuse_job(
    state: &State,
    conn: &mut PeerConn,
    spec: &JobSpec,
    r: Refusal,
) -> anyhow::Result<()> {
    refuse(conn, r)?;
    drain_ahead(conn, spec, state.opts.remote_silence);
    Ok(())
}

/// Read and drop the blob frames that carry `spec.ahead`, until each of its blobs ended, a
/// frame of anything else came, or nothing did for `silence`.
pub fn drain_ahead(conn: &mut PeerConn, spec: &JobSpec, silence: Duration) {
    let mut left: HashSet<Digest> = spec.ahead.iter().copied().collect();
    while !left.is_empty() {
        match conn.recv(Some(silence)).map(PeerMsg::into_frame) {
            Ok(Ok(Frame::Blob { digest, last, .. })) => {
                if last {
                    left.remove(&digest);
                }
            }
            Ok(Ok(Frame::Blobs { items, .. })) => {
                for (d, _) in items {
                    left.remove(&d);
                }
            }
            _ => return,
        }
        conn.progress();
    }
}

/// Each of `spec.ahead` with its size in `spec.inputs`: an error for one not among the inputs
/// or named twice.
fn ahead_sizes(spec: &JobSpec) -> anyhow::Result<Vec<(Digest, u64)>> {
    let sizes = input_sizes(&spec.inputs)?;
    let mut seen = HashSet::with_capacity(spec.ahead.len());
    (spec.ahead.iter())
        .map(|d| match sizes.get(d) {
            Some(size) if seen.insert(*d) => Ok((*d, *size)),
            Some(_) => bail!("a job sends blob {} ahead twice", hex(d)),
            None => bail!("a job sends blob {} ahead, not an input", hex(d)),
        })
        .collect()
}

/// A link identity for a refusal's text.
fn describe(id: Option<&LinkIdentity>) -> String {
    match id {
        Some(id) => format!("cc {}, ld {}, sdk {}", id.cc, id.ld, id.sdk_version),
        None => "no link identity".to_string(),
    }
}

/// This machine's developer dir and link identity as a peer, as they are now (the config's
/// `developer_dir` and the tools on disk, not as they were at the first job).
fn peer_link(state: &State) -> Option<(PathBuf, LinkIdentity)> {
    state.peer_link.get(state.cfg().developer_dir.as_deref())
}

/// The clippy config of this machine's own that a clippy job's clippy-driver
/// would read, if any. It looks in its start dir (`CLIPPY_CONF_DIR`, else
/// `CARGO_MANIFEST_DIR`, else the working dir: in the job's view) and up: in the job's view of
/// the client's dirs it finds the config the client shipped (the client's own, as its key
/// hashed it); a job that shipped none reaches the scratch dir's ancestors in `scratch_root`
/// (this machine's state dir, its home), where a config would be this machine's, not the
/// client's: lints the client's run would not have.
fn own_clippy_config(spec: &JobSpec, scratch_root: &Path) -> Option<PathBuf> {
    const NAMES: [&str; 2] = [".clippy.toml", "clippy.toml"];
    let var = |k: &str| (spec.env.iter()).find_map(|(n, v)| (n == k).then_some(v.as_str()));
    let start = Path::new(&spec.cwd).join(
        var("CLIPPY_CONF_DIR")
            .filter(|v| !v.is_empty())
            .or_else(|| var("CARGO_MANIFEST_DIR"))
            .unwrap_or("."),
    );
    let configs: HashSet<PathBuf> = (spec.inputs.iter())
        .map(|i| Path::new(&i.path))
        .filter(|p| (p.file_name()).is_some_and(|f| NAMES.iter().any(|n| f == *n)))
        .filter_map(collapse)
        .collect();
    let shipped = |dir: &Path| {
        (NAMES.iter()).any(|n| collapse(&dir.join(n)).is_some_and(|f| configs.contains(&f)))
    };
    if start.ancestors().any(shipped) {
        return None;
    }
    let root = std::fs::canonicalize(scratch_root).unwrap_or_else(|_| scratch_root.to_path_buf());
    let env = [("CARGO_MANIFEST_DIR".to_string(), root.display().to_string())];
    crate::key::clippy_config_files(&root, &env)
        .into_iter()
        .next()
}

/// The `clippy-driver` next to `rustc`.
fn clippy_driver(rustc: &Path) -> PathBuf {
    rustc.with_file_name(crate::sys::fs::exe_name("clippy-driver"))
}

/// Set `own` in `env` in place of what the client gave those variables: a program that finds a
/// name twice takes the first.
fn set_own(env: &mut Vec<(String, String)>, own: Vec<(String, String)>) {
    let same = |a: &str, b: &str| a == b || (cfg!(windows) && a.eq_ignore_ascii_case(b));
    env.retain(|(k, _)| !own.iter().any(|(o, _)| same(o, k)));
    env.extend(own);
}

/// What a job of client arguments `args` writes: every output inside the job's `roots`, never
/// this machine's own file of that name. One whose outputs can't be told may write anywhere: an
/// error too. (The client keeps such units; this is the defence in depth.)
fn job_outputs(args: &RustcArgs, roots: &[String]) -> anyhow::Result<Vec<PathBuf>> {
    let outputs = crate::outputs::expected_outputs(args);
    if outputs.is_empty() {
        bail!("a job whose outputs cannot be worked out");
    }
    if let Some(o) = outputs.iter().find(|o| !under_roots(o, roots)) {
        bail!("a job output lies outside its roots: {}", o.display());
    }
    Ok(outputs)
}

/// The first of `outputs` that doesn't lie in the job's dir `job`.
fn written_outside<'a>(outputs: &'a [PathBuf], job: &Path) -> Option<&'a PathBuf> {
    let inside = |o: &Path| {
        let (o, job) = (collapse(o), collapse(job));
        o.zip(job).is_some_and(|(o, job)| o.starts_with(job))
    };
    outputs.iter().find(|o| !inside(o))
}

/// The variables the peer adds ("Env"): its own `PATH` and `HOME`, `TMPDIR` in the
/// job's scratch dir, on Windows its own `SystemRoot` and `ProgramData` (which rustc
/// looks for `link.exe` by) and `TMP` and `TEMP` in the scratch dir too, and on macOS
/// `DEVELOPER_DIR` and `SDKROOT` for developer dir `dev`: an error if they can't be told now for
/// a job that `links`, which would link with another SDK than the client's was compared with.
fn peer_env(job: &Path, dev: Option<&Path>, links: bool) -> io::Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    let own: &[&str] = match cfg!(windows) {
        true => &["PATH", "HOME", "SystemRoot", "ProgramData"],
        false => &["PATH", "HOME"],
    };
    for k in own {
        if let Ok(v) = std::env::var(k) {
            env.push((k.to_string(), v));
        }
    }
    let tmp = job.join("tmp").display().to_string();
    env.push(("TMPDIR".to_string(), tmp.clone()));
    if cfg!(windows) {
        env.push(("TMP".to_string(), tmp.clone()));
        env.push(("TEMP".to_string(), tmp));
    }
    if cfg!(target_os = "macos")
        && let Some(dev) = dev
    {
        match crate::remote::linkid::toolchain_env(dev) {
            Ok(sdk) => env.extend(sdk),
            Err(e) if links => return Err(e),
            Err(_) => {}
        }
    }
    Ok(env)
}

/// The input blobs to ask the client for: each digest of `inputs` that `store` lacks at its
/// input's size (a blob cut short by a crash is missing, never compiled from; receiving it
/// replaces it), or that is not in `shown` (those the client proved it holds or sent), once
/// each, sorted.
fn missing_inputs(store: &Store, inputs: &[InputFile], shown: &HashSet<Digest>) -> Vec<Digest> {
    let mut missing: Vec<Digest> = inputs
        .iter()
        .filter(|i| !shown.contains(&i.digest) || !store.has_blob_sized(&i.digest, i.size))
        .map(|i| i.digest)
        .collect();
    missing.sort_unstable();
    missing.dedup();
    missing
}

/// Each input digest of `inputs` with its size. A digest listed at two sizes is an error.
fn input_sizes(inputs: &[InputFile]) -> anyhow::Result<HashMap<Digest, u64>> {
    let mut sizes: HashMap<Digest, u64> = HashMap::with_capacity(inputs.len());
    for i in inputs {
        if *sizes.entry(i.digest).or_insert(i.size) != i.size {
            bail!("a job lists blob {} at two sizes", hex(&i.digest));
        }
    }
    Ok(sizes)
}

/// Get every input blob of `inputs` (each digest's size in the map) into `store` from
/// `client`: first the blobs it sends `ahead` (each with its size), answered by `Had` for those
/// that came whole and the store held already; then `Need` those it lacks, and those the client
/// has not `shown` to hold (by a proof, or by sending them), that no other job of the client is
/// receiving (the first `Need` is always sent, empty or not), and receive them; then wait for
/// those other jobs, and ask in another `Need` for what they did not finish, and for what came
/// against a blob the client has not shown, until the store has them all. Returns the blobs
/// received, each with its size (of those sent ahead, the ones the store lacked), or `None` if
/// the client cancelled instead or went away. A blob that came against another such blob twice
/// is an error.
fn receive_inputs(
    state: &State,
    conn: &mut PeerConn,
    store: &Store,
    client: &NodeId,
    (inputs, sizes): (&[InputFile], &HashMap<Digest, u64>),
    ahead: &[(Digest, u64)],
    mut shown: HashSet<Digest>,
) -> anyhow::Result<Option<Vec<(Digest, u64)>>> {
    let root = store.root().to_path_buf();
    let mut received = Vec::new();
    let mut dropped: HashSet<Digest> = HashSet::new();
    let mut again = |dropped_now: Vec<Digest>| -> anyhow::Result<()> {
        for d in dropped_now {
            if !dropped.insert(d) {
                bail!(
                    "blob {} came twice against a blob it may not go against",
                    hex(&d)
                );
            }
        }
        Ok(())
    };
    if !ahead.is_empty() {
        let mut had: Vec<Digest> = (ahead.iter())
            .filter(|(d, size)| store.has_blob_sized(d, *size))
            .map(|(d, _)| *d)
            .collect();
        let wants = (ahead.iter())
            .map(|(d, size)| Want {
                digest: *d,
                size: *size,
                from: 0,
            })
            .collect();
        let mut incoming = Incoming::new(store, wants).against(shown).sent_by(*client);
        while !incoming.done() {
            match conn.recv(Some(client_busy_max(state)))?.into_frame() {
                Ok(f) => drop(incoming.take(f)?),
                Err(m) if *m == PeerMsg::Cancel => return Ok(None),
                Err(other) => bail!("expected the blobs sent ahead, got {other:?}"),
            }
            conn.progress();
        }
        received.extend(
            (ahead.iter()).filter(|(d, _)| !had.contains(d) && !incoming.dropped.contains(d)),
        );
        let dropped = std::mem::take(&mut incoming.dropped);
        had.retain(|d| !dropped.contains(d));
        shown = incoming.into_allowed();
        again(dropped)?;
        conn.send(&PeerReply::Had(had))?;
    }
    let mut missing = missing_inputs(store, inputs, &shown);
    let mut first = true;
    while first || !missing.is_empty() {
        let (mut claims, others) = Claims::take(&root, client, &missing);
        let mut retry = Vec::new();
        if first || !claims.held.is_empty() {
            let mut need: Vec<(Digest, u64)> = (claims.held.iter())
                .map(|d| (*d, store.partial_len(d, sizes[d], Some(*client))))
                .collect();
            // Small ones first: other jobs of the client may wait for them.
            need.sort_by_key(|(d, _)| sizes[d] > crate::remote::uplink::SMALL_BLOB);
            conn.send(&PeerReply::Need(need.clone()))?;
            let mine = need;
            let wants = (mine.iter())
                .map(|(d, from)| (*d, *from, sizes[d]))
                .collect::<Vec<_>>();
            let Some(got) = receive_blobs(state, conn, store, &wants, &mut claims, shown)? else {
                return Ok(None);
            };
            shown = got.allowed;
            received.extend(
                (mine.into_iter())
                    .filter(|(d, _)| !got.dropped.contains(d))
                    .map(|(d, from)| (d, sizes[&d] - from)),
            );
            retry.clone_from(&got.dropped);
            again(got.dropped)?;
        }
        first = false;
        drop(claims);
        if !others.is_empty() {
            conn.waiting(true);
            let came = wait_received(&root, client, &others, &|| {
                conn.progress();
                conn.dead()
            });
            conn.waiting(false);
            let Some(came) = came else {
                return Ok(None);
            };
            shown.extend(came);
        }
        let others: HashSet<Digest> = others.into_iter().chain(retry).collect();
        let left: Vec<InputFile> = (inputs.iter())
            .filter(|i| others.contains(&i.digest))
            .cloned()
            .collect();
        missing = missing_inputs(store, &left, &shown);
    }
    Ok(Some(received))
}

/// A push session: answer each `Offer` with a `Need` for the blobs this machine's store lacks,
/// or `client` does not prove it holds, that no job of it is receiving, and receive them, until
/// `Done`, or `still` says why it may not go on. While the store is full, or for an offer past
/// `remote_max_ship_mb`, the answer is `Refuse(Busy)`, and the next offer is waited for.
pub fn take_offers(
    state: &State,
    mut conn: PeerConn,
    client: NodeId,
    still: &dyn Fn() -> Result<(), Refusal>,
) -> anyhow::Result<()> {
    let store = state.stores.store_at(&state.opts.store_root)?;
    let root = store.root().to_path_buf();
    let wait = state.opts.remote_silence + crate::daemon::prefetch::YIELD_MOST;
    loop {
        let (list, proofs) = match conn.recv(Some(wait)) {
            Ok(PeerMsg::Offer { list, proofs }) => (list, proofs),
            Ok(PeerMsg::Done) => return Ok(()),
            Ok(other) => bail!("push session sent {other:?}"),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if let Err(r) = still() {
            conn.send(&PeerReply::Refuse(r))?;
            return Ok(());
        }
        let mut sizes: HashMap<Digest, u64> = HashMap::with_capacity(list.len());
        for (d, size) in &list {
            if *sizes.entry(*d).or_insert(*size) != *size {
                bail!("an offer lists blob {} at two sizes", hex(d));
            }
        }
        let proven = crate::remote::basis::proven(&store, &client, &state.node, proofs);
        let mut lacking: Vec<Digest> = (sizes.iter())
            .filter(|(d, size)| !proven.contains(*d) || !store.has_blob_sized(d, **size))
            .map(|(d, _)| *d)
            .collect();
        lacking.sort_unstable();
        let total = (lacking.iter()).fold(0u64, |n, d| n.saturating_add(sizes[d]));
        // Not a `Need` of none, which says that all of it is here.
        if !lacking.is_empty()
            && (total > state.cfg().remote_max_ship_bytes()
                || crate::remote::server::store_full(state))
        {
            conn.send(&PeerReply::Refuse(Refusal::Busy))?;
            continue;
        }
        let (mut claims, _others) = Claims::take(&root, &client, &lacking);
        let need: Vec<(Digest, u64)> = (claims.held.iter())
            .map(|d| (*d, store.partial_len(d, sizes[d], Some(client))))
            .collect();
        conn.send(&PeerReply::Need(need.clone()))?;
        if need.is_empty() {
            continue;
        }
        let wants = (need.iter())
            .map(|(d, from)| (*d, *from, sizes[d]))
            .collect::<Vec<_>>();
        if let Some(got) = receive_blobs(state, &mut conn, &store, &wants, &mut claims, proven)? {
            let bytes: u64 = (need.iter())
                .filter(|(d, _)| !got.dropped.contains(d))
                .map(|(d, from)| sizes[d] - from)
                .sum();
            (state.stats.received_ahead).fetch_add(bytes, Ordering::Relaxed);
        }
    }
}

/// Ask `client` for those of `blobs` (digests and sizes) this machine's store lacks, and receive
/// them, until it has all; ones another session of the client brings are waited for. False if
/// the client cancelled or left.
pub(super) fn receive_missing(
    state: &State,
    conn: &mut PeerConn,
    store: &Store,
    client: NodeId,
    blobs: &[(Digest, u64)],
) -> anyhow::Result<bool> {
    let sizes: HashMap<Digest, u64> = blobs.iter().copied().collect();
    let root = store.root().to_path_buf();
    loop {
        let lacking: Vec<Digest> = (blobs.iter())
            .filter(|(d, size)| !store.has_blob_sized(d, *size))
            .map(|(d, _)| *d)
            .collect();
        if lacking.is_empty() {
            return Ok(true);
        }
        let (mut claims, others) = Claims::take(&root, &client, &lacking);
        if claims.held.is_empty() {
            conn.waiting(true);
            let came = wait_received(&root, &client, &others, &|| conn.dead());
            conn.waiting(false);
            if came.is_none() {
                return Ok(false);
            }
            continue;
        }
        let wants: Vec<(Digest, u64, u64)> = (claims.held.iter())
            .map(|d| (*d, store.partial_len(d, sizes[d], Some(client)), sizes[d]))
            .collect();
        let need = wants.iter().map(|(d, from, _)| (*d, *from)).collect();
        conn.send(&PeerReply::Need(need))?;
        if receive_blobs(state, conn, store, &wants, &mut claims, HashSet::new())?.is_none() {
            return Ok(false);
        }
    }
}

/// What [`receive_blobs`] got: the blobs frames may go against now, and the blobs dropped
/// ([`Incoming::against`]).
struct Got {
    allowed: HashSet<Digest>,
    dropped: Vec<Digest>,
}

/// Receive `missing` (each a digest, the plaintext bytes of it the store has, and its size)
/// from the client, in order, each verified before it is stored and then released from
/// `claims`; frames go against `allowed` only ([`Incoming::against`]). `None` if the client
/// cancelled instead (it ships no more than `remote_max_ship_mb`). Each blob is exactly its
/// size, in frames of at most [`crate::remote::proto::BLOB_CHUNK`] plaintext bytes: a frame
/// past either, or one that does not decode within its bounds, ends the session, and the
/// blob's partial file goes with it.
fn receive_blobs(
    state: &State,
    conn: &mut PeerConn,
    store: &Store,
    missing: &[(Digest, u64, u64)],
    claims: &mut Claims,
    allowed: HashSet<Digest>,
) -> anyhow::Result<Option<Got>> {
    let wants = (missing.iter())
        .map(|(d, from, size)| Want {
            digest: *d,
            size: *size,
            from: *from,
        })
        .collect();
    let mut incoming = Incoming::new(store, wants)
        .against(allowed)
        .sent_by(claims.client);
    while !incoming.done() {
        let frame = match conn.recv(Some(client_busy_max(state)))?.into_frame() {
            Ok(f) => f,
            Err(m) if *m == PeerMsg::Cancel => return Ok(None),
            Err(other) => {
                let d = incoming
                    .expected()
                    .map(|w| hex(&w.digest))
                    .unwrap_or_default();
                bail!("expected blob {d}, got {other:?}")
            }
        };
        for d in incoming.take(frame)? {
            claims.received(&d);
        }
        conn.progress();
    }
    Ok(Some(Got {
        dropped: std::mem::take(&mut incoming.dropped),
        allowed: incoming.into_allowed(),
    }))
}

/// Every absolute path in `spec`'s args and env values that starts with one of
/// its roots (each gets the job's scratch prefix) must stay inside the job: one whose `..`
/// climbs above `/` would name a file outside it. `Err` gives the first such path. Values are
/// split at `=`, `:` (not on Windows, where it follows a drive letter), `,`, `;` and spaces
/// (flags, `dependency=` dirs, path lists).
fn paths_stay_inside(spec: &JobSpec) -> Result<(), String> {
    let values = (spec.args.iter()).chain(spec.env.iter().map(|(_, v)| v));
    let at: &[char] = if cfg!(windows) {
        &['=', ',', ';', ' ']
    } else {
        &['=', ':', ',', ';', ' ']
    };
    for v in values {
        for piece in v.split(at) {
            let rooted = spec.roots.iter().any(|r| {
                let r = r.trim_end_matches(std::path::is_separator);
                piece == r
                    || piece
                        .strip_prefix(r)
                        .is_some_and(|rest| rest.starts_with(std::path::is_separator))
            });
            if rooted && piece.contains("..") && collapse(Path::new(piece)).is_none() {
                return Err(piece.to_string());
            }
        }
    }
    Ok(())
}

/// Absolute path `p` with `.` dropped and each `..` taking off the component before it: where
/// `p` leads in a tree of real dirs, as a job's scratch dir is. `None` if `p` is relative or a
/// `..` would climb above `/`.
pub(crate) fn collapse(p: &Path) -> Option<PathBuf> {
    // A Unix client's `/a` on Windows has a root and no drive.
    if !p.is_absolute() && !p.has_root() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            other => out.push(other),
        }
    }
    Some(out)
}

/// `path` (a client's absolute path) inside the job's scratch dir `job`, spelled as the client
/// spelled it. A relative path, or one whose `..` climbs above `/`, would not stay inside: an
/// error. A `..` that stays inside is kept: the dirs before it are made as real dirs
/// (`create_dir_all` makes every textual prefix), so it leads where [`collapse`] says; the
/// client sends such a path only where its `..` leads there too.
fn under(job: &Path, path: &str) -> anyhow::Result<PathBuf> {
    let p = Path::new(path);
    if collapse(p).is_none() {
        bail!("not an absolute path inside the job: {path}");
    }
    if cfg!(windows) {
        return Ok(PathBuf::from(scratched(&job.display().to_string(), path)));
    }
    Ok(job.join(p.strip_prefix("/")?))
}

/// Where client path `p` (a root, or a path above or under one) is in the job's scratch dir
/// `scratch`: `<scratch><p>`; on Windows, with the drive letter as a dir
/// ([`super::winpaths::scratched`]).
fn scratched(scratch: &str, p: &str) -> String {
    #[cfg(windows)]
    {
        super::winpaths::scratched(scratch, p)
    }
    #[cfg(not(windows))]
    {
        format!("{scratch}{p}")
    }
}

/// An input that this machine's disk takes for another one: their names differ only in case.
#[derive(Debug)]
struct OneFileHere(String);

impl std::fmt::Display for OneFileHere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "its disk cannot hold {} beside a file whose name differs only in case",
            self.0
        )
    }
}

impl std::error::Error for OneFileHere {}

/// Make the job's scratch dir, its private view of the inputs: its `dirs` and `tmp`,
/// and every input at its client path under `job`, from the store ([`Store::view_blob`]). No input is
/// placed at one of `outputs` (the expected outputs of `client`, the client's args), however
/// either is spelled, so each view file is only read; an input spelled two ways is
/// placed once. Two that this disk takes for one are [`OneFileHere`], unless they are alike. An
/// input in a `-L dependency=` dir may be a hard link to its blob where the filesystem can't
/// clone; a dylib, wherever it is, is one where the OS checks each new file it loads.
fn materialize(
    store: &Store,
    spec: &JobSpec,
    client: &RustcArgs,
    outputs: &[PathBuf],
    job: &Path,
    progress: &dyn Fn(),
) -> anyhow::Result<()> {
    std::fs::create_dir_all(job.join("tmp"))?;
    for d in &spec.dirs {
        std::fs::create_dir_all(under(job, d)?)?;
    }
    // Compared where they lead: an input spelled with `..` may name an output.
    let outputs: HashSet<PathBuf> = outputs.iter().filter_map(|o| collapse(o)).collect();
    let mut placed: HashSet<PathBuf> = HashSet::new();
    let in_dep_dir = |p: &Path| {
        p.parent().is_some_and(|dir| {
            (client.lib_paths.iter())
                .any(|(k, d)| *k == LibPathKind::Dependency && d.as_path() == dir)
        })
    };
    let mut made: HashSet<PathBuf> = HashSet::new();
    for i in &spec.inputs {
        let at = collapse(Path::new(&i.path))
            .with_context(|| format!("not an absolute path inside the job: {}", i.path))?;
        // One file named two ways (`/w/../t/x`, `/t/x`) is placed once: the client checked
        // that both name the same file there.
        if outputs.contains(&at) || !placed.insert(at) {
            continue;
        }
        let dst = under(job, &i.path)?;
        if let Some(parent) = dst.parent()
            && !made.contains(parent)
        {
            std::fs::create_dir_all(parent)?;
            made.insert(parent.to_path_buf());
        }
        if dst.symlink_metadata().is_ok() {
            let there = std::fs::read(&dst).map(|b| *blake3::hash(&b).as_bytes());
            if there.is_ok_and(|d| d == i.digest) {
                continue;
            }
            return Err(OneFileHere(i.path.clone()).into());
        }
        // A proc-macro the job's rustc loads: a hard link to a blob loaded before is not
        // checked again by the OS. It may come from any dir (`--extern name=path`).
        let loaded = crate::sys::fs::CHECKS_NEW_CODE && crate::sys::fs::is_dylib_name(&dst);
        let link_ok = loaded || in_dep_dir(Path::new(&i.path));
        (store.view_blob(&i.digest, &dst, i.executable, link_ok, loaded, progress))
            .with_context(|| format!("materializing {}", i.path))?;
        progress();
    }
    Ok(())
}

/// Give the variables of `spec.own_env` their other name ([`super::alias`]) in the job's copies of
/// its sources: those that got it somewhere.
fn alias_sources(spec: &JobSpec, job: &Path) -> anyhow::Result<Vec<String>> {
    if spec.own_env.is_empty() {
        return Ok(Vec::new());
    }
    let mut any = false;
    for i in spec.inputs.iter().filter(|i| i.path.ends_with(".rs")) {
        let at = under(job, &i.path)?;
        // One at an output's path was not placed.
        let Ok(source) = std::fs::read(&at) else {
            continue;
        };
        if let Some(b) = super::alias::rewritten(&source, &spec.own_env) {
            // Beside it, then in its place: it may be the store's own blob, by a hard link.
            crate::daemon::ingest::write_atomic(&at, &b, 0o644)?;
            any = true;
        }
    }
    Ok(if any {
        spec.own_env.clone()
    } else {
        Vec::new()
    })
}

/// What occurs in no remote output: the job's scratch dir and this daemon's state dir, as given
/// and canonical.
fn needles(job: &Path, state_dir: &Path) -> Vec<Vec<u8>> {
    let mut v: Vec<Vec<u8>> = Vec::new();
    for p in [job, state_dir] {
        let canon = p.canonicalize().ok();
        for q in std::iter::once(p.to_path_buf()).chain(canon) {
            let b = q.as_os_str().as_encoded_bytes().to_vec();
            if !b.is_empty() && !v.contains(&b) {
                v.push(b);
            }
        }
    }
    v
}

/// `args` parsed as run in `cwd`, for a target whose cfg is `cfg`.
fn parse_args(args: &[String], cwd: &Path, cfg: &Arc<TargetCfg>) -> anyhow::Result<RustcArgs> {
    let os: Vec<OsString> = args.iter().map(OsString::from).collect();
    match crate::args::parse(&os, cwd) {
        crate::args::Parsed::Args(mut a) => {
            a.target_cfg = Some(cfg.clone());
            Ok(a)
        }
        crate::args::Parsed::Unsupported(r) => bail!("parsing the job's args: {r:?}"),
    }
}

/// End our unreaped child `pid` and every process below it (a linker, a proc macro's own).
fn end_tree(pid: crate::sys::Pid) {
    let tree = crate::daemon::procwatch::tree_cpus(pid);
    crate::sys::signal(pid, crate::sys::SIGKILL, false);
    for (p, _) in tree {
        if p as crate::sys::Pid != pid {
            crate::sys::signal(p as crate::sys::Pid, crate::sys::SIGKILL, false);
        }
    }
}

/// What comes of a job's rustc.
enum Said {
    /// A line of its stdout (`true`) or stderr.
    Line(bool, Vec<u8>),
    Exited,
}

/// How long the output of a rustc that exited must be quiet to count as ended while something
/// still holds it open: a process it left behind may do so for good. Long, for a busy
/// machine's reader that is late.
const OUTPUT_QUIET: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 10_000 });

/// Read the child's stdout and stderr line by line on two threads: (is stdout, line), in the
/// order they arrive; the iterator ends when both are closed, or [`OUTPUT_QUIET`] after the
/// child's exit.
fn spawn_readers(
    child: &mut LongChild,
) -> io::Result<impl Iterator<Item = (bool, Vec<u8>)> + use<>> {
    fn thread(f: impl FnOnce() + Send + 'static) -> io::Result<()> {
        std::thread::Builder::new()
            .name("mmrc-job-output".into())
            .spawn(f)
            .map(drop)
    }
    fn pump(r: std::fs::File, stdout: bool, tx: mpsc::Sender<Said>) -> io::Result<()> {
        thread(move || {
            let mut r = BufReader::new(r);
            loop {
                let mut line = Vec::new();
                match r.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {
                        if tx.send(Said::Line(stdout, line)).is_err() {
                            return;
                        }
                    }
                }
            }
        })
    }
    let (tx, rx) = mpsc::channel();
    if let Some(o) = child.stdout.take() {
        pump(o, true, tx.clone())?;
    }
    if let Some(e) = child.stderr.take() {
        pump(e, false, tx.clone())?;
    }
    let pid = child.pid;
    thread(move || {
        wait_unreaped(pid);
        let _ = tx.send(Said::Exited);
    })?;
    let mut exited = false;
    Ok(std::iter::from_fn(move || {
        loop {
            let said = match exited {
                false => rx.recv().ok(),
                true => rx.recv_timeout(OUTPUT_QUIET).ok(),
            };
            match said? {
                Said::Line(stdout, line) => return Some((stdout, line)),
                Said::Exited => exited = true,
            }
        }
    }))
}

/// The running rustc, killed if the session ends before it exits. It holds this machine's
/// jobserver auth (its codegen threads take tokens from the pool): a death by a signal, ours
/// (the client gone, the session failed) or another's, may lose the tokens it held, so it
/// starts a new jobserver epoch, as a local rustc's does.
struct Child<'a> {
    proc: LongChild,
    admission: &'a Admission,
    /// Its exit code, once reaped (-1: a signal's).
    code: Option<i32>,
    /// A line of its stderr spoke of an error.
    said_error: bool,
}

impl<'a> Child<'a> {
    fn new(c: LongChild, admission: &'a Admission) -> Child<'a> {
        Child {
            proc: c,
            admission,
            code: None,
            said_error: false,
        }
    }

    /// Reap it: its exit code ([`crate::sys::death_code`]; -1 if a signal ended it), after a
    /// recount if it was killed.
    fn wait(&mut self) -> io::Result<i32> {
        let st = self.proc.wait()?;
        let code = st
            .code()
            .map_or(-1, |c| crate::sys::death_code(c, self.said_error));
        self.code = Some(code);
        if crate::daemon::handle::killed(code) {
            self.admission.recount();
        }
        Ok(code)
    }
}

/// Clears the job's kill-on-dead hook (and the pid it may kill) when dropped: before the child
/// is reaped, on every path.
struct Unhook<'a>(&'a PeerConn, Arc<std::sync::Mutex<Option<crate::sys::Pid>>>);

impl Drop for Unhook<'_> {
    fn drop(&mut self) {
        *self.1.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.0.on_dead(None);
    }
}

impl Drop for Child<'_> {
    fn drop(&mut self) {
        if self.code.is_some() {
            return;
        }
        if matches!(self.proc.try_wait(), Ok(None)) {
            end_tree(self.proc.pid);
        }
        let _ = self.wait();
    }
}

/// A job's scratch dir `<root>/<pid>-<n>` (`root` is `<dir>/scratch`), live (kept by every
/// sweep) until dropped, when it is removed; what can't be removed then (a killed rustc's
/// linker may still write there) is left to a later sweep.
struct Scratch {
    /// Canonical, as rustc sees its working dir: the remap and the needles must match it.
    path: PathBuf,
    root: PathBuf,
    name: OsString,
}

impl Scratch {
    fn create(root: &Path) -> io::Result<Scratch> {
        // Private to the user, as in the state dir: peers' sources.
        {
            use crate::sys::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(root)?;
        }
        let n = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
        let name = OsString::from(scratch_name(n));
        // Live before it exists: a sweep running now must not take it.
        lock(&LIVE).insert(name.clone());
        let mut s = Scratch {
            path: root.join(&name),
            root: root.to_path_buf(),
            name,
        };
        if let Err(e) = std::fs::create_dir(&s.path) {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
            // An earlier process's with this pid (and, unpinned, any start): no job of this
            // process uses the name, and no other process can have this pid.
            std::fs::remove_dir_all(&s.path)?;
            std::fs::create_dir(&s.path)?;
        }
        s.path = crate::sys::fs::simplified(&s.path.canonicalize()?);
        Ok(s)
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                lock(&UNSWEPT).insert(self.root.clone());
            }
            _ => {}
        }
        lock(&LIVE).remove(&self.name);
    }
}

/// Every shipped root, as one-pass replacements by its place in the scratch dir ([`scratched`];
/// whole paths, the longest root first: a root that is a prefix of the scratch dir is never
/// applied twice).
fn prefixer(roots: &[String], scratch: &str) -> Prefixer {
    let pairs: Vec<(String, String)> = roots
        .iter()
        .map(|r| r.trim_end_matches(std::path::is_separator))
        .filter(|r| !r.is_empty())
        .map(|r| (r.to_string(), scratched(scratch, r)))
        .collect();
    Prefixer(Roots {
        target: None,
        src: None,
        aliases: (pairs.iter())
            .map(|(r, s)| (PathBuf::from(r), PathBuf::from(s)))
            .collect(),
        ..Roots::default()
    })
}

/// The shipped roots' replacements ([`prefixer`]).
struct Prefixer(Roots);

impl Prefixer {
    /// `s` with each root put in the scratch dir (Windows: matched with `\` between
    /// components too, [`super::winpaths::prefix`]).
    fn normalize(&self, s: &str) -> String {
        #[cfg(windows)]
        {
            let pairs: Vec<(String, String)> = (self.0.aliases.iter())
                .map(|(r, s)| (r.display().to_string(), s.display().to_string()))
                .collect();
            super::winpaths::prefix(s, &pairs)
        }
        #[cfg(not(windows))]
        {
            self.0.normalize(s)
        }
    }
}

/// A `--remap-path-prefix` value `FROM=TO` on the peer: `FROM` gets the scratch prefix when it
/// is a root, under one or above one; `TO` never changes.
fn remap_value(v: &str, roots: &[String], p: &Prefixer, scratch: &str) -> String {
    let Some((from, to)) = v.rsplit_once('=') else {
        return p.normalize(v);
    };
    let prefixed = p.normalize(from);
    let from = if prefixed != from {
        prefixed
    } else if Path::new(from).is_absolute()
        && roots
            .iter()
            .any(|r| Path::new(r).starts_with(Path::new(from)))
    {
        scratched(scratch, from.trim_end_matches(std::path::is_separator))
    } else {
        from.to_string()
    };
    format!("{from}={to}")
}

/// The job's args on the peer: first, for each shipped root (`roots`, shortest
/// first, so the longest match wins), `--remap-path-prefix=<scratch><root>=<what the client's
/// remaps make of root>`, which maps every scratch path back to what a local compile records;
/// then the args with every whole-path occurrence of a root given the `scratch` prefix
/// (`<scratch>/<job>`), so each client remap becomes `<scratch>FROM=TO` and keeps precedence
/// (rustc applies the last match); and for a linking unit the platform's debug-map arguments.
/// There is no catch-all remap: a scratch path nothing maps stays, and the output scan
/// discards the job.
pub fn scratch_args(
    args: &[String],
    roots: &[String],
    scratch: &Path,
    platform: &dyn Platform,
    links: bool,
) -> Vec<String> {
    let s = scratch.display().to_string();
    let p = prefixer(roots, &s);
    let client_remaps = remaps(args);
    let mut sorted: Vec<&String> = roots.iter().collect();
    sorted.sort_by(|x, y| x.len().cmp(&y.len()).then_with(|| x.cmp(y)));
    let mut out: Vec<String> = sorted
        .into_iter()
        .map(|r| {
            let r = r.trim_end_matches(std::path::is_separator);
            format!(
                "--remap-path-prefix={}={}",
                scratched(&s, r),
                map_path(&client_remaps, Path::new(r))
            )
        })
        .collect();
    let mut remap_next = false;
    for a in args {
        out.push(if remap_next {
            remap_value(a, roots, &p, &s)
        } else if let Some(v) = a.strip_prefix("--remap-path-prefix=") {
            format!("--remap-path-prefix={}", remap_value(v, roots, &p, &s))
        } else {
            p.normalize(a)
        });
        remap_next = a == "--remap-path-prefix";
    }
    if links {
        out.extend(platform.debug_map_args(scratch));
    }
    out
}

/// The job's env on the peer: every whole-path occurrence of a shipped root in a value gets the
/// `scratch` prefix (`CARGO_MANIFEST_DIR`, `OUT_DIR`, ...), but in those of `own`.
pub fn scratch_env(
    env: &[(String, String)],
    roots: &[String],
    scratch: &Path,
    own: &[String],
) -> Vec<(String, String)> {
    let p = prefixer(roots, &scratch.display().to_string());
    env.iter()
        .map(|(k, v)| {
            let v = if own.contains(k) {
                v.clone()
            } else {
                p.normalize(v)
            };
            (k.clone(), v)
        })
        .collect()
}

/// A file the compile in the job's scratch dir `job` read by a path of the client (under
/// `roots`), as its `.d` (`dep_info`, as rustc wrote it) says: this machine's file of that name,
/// not the client's. Any, when the `.d` can't be read.
fn read_by_own_path(dep_info: &[u8], job: &Path, roots: &[String]) -> Option<String> {
    let Ok(d) = crate::depinfo::parse_dep_file(dep_info) else {
        return Some("its dep-info".into());
    };
    let canon = job.canonicalize().unwrap_or_else(|_| job.to_path_buf());
    (d.info().files.iter())
        .find(|f| {
            !f.starts_with(job) && !f.starts_with(&canon) && roots.iter().any(|r| f.starts_with(r))
        })
        .map(|f| f.display().to_string())
}

/// `b` with every whole-path occurrence of the job's scratch dir `scratch` removed, so it names
/// the client's paths; with `unix_client` (on Windows) the rest of each such path gets `/`
/// between components ([`super::winpaths::back_to_unix`]).
pub fn strip_scratch(b: &[u8], scratch: &Path, unix_client: bool) -> Vec<u8> {
    let s = scratch.as_os_str().as_encoded_bytes();
    if cfg!(windows) && unix_client {
        return super::winpaths::back_to_unix(b, s);
    }
    #[cfg(windows)]
    {
        super::winpaths::unscratch(b, s)
    }
    #[cfg(not(windows))]
    {
        crate::key::replace_whole_path_bytes(b, s, b"")
    }
}

/// [`strip_scratch`] of the job's `.d`.
fn strip_dep_info(b: &[u8], scratch: &Path, unix_client: bool) -> Vec<u8> {
    if cfg!(windows) && unix_client {
        let s = scratch.as_os_str().as_encoded_bytes();
        return super::winpaths::dep_info_to_unix(b, s);
    }
    strip_scratch(b, scratch, unix_client)
}

/// Where each source file of `spec` sits in the job `scratch`, with the name the client's rustc
/// gives it ([`super::winpaths::unix_names`]): its shipped files other than libraries
/// (`client`'s `-L dependency=` dirs, `.rlib`, `.rmeta` and dynamic libraries), named as the
/// client's remaps name them.
fn source_names(spec: &JobSpec, client: &RustcArgs, scratch: &Path) -> Vec<(String, String)> {
    let dep_dirs: Vec<&Path> = (client.lib_paths.iter())
        .filter(|(k, _)| *k == LibPathKind::Dependency)
        .map(|(_, d)| d.as_path())
        .collect();
    let files: Vec<&str> = (spec.inputs.iter())
        .map(|i| i.path.as_str())
        .filter(|p| {
            let p = Path::new(p);
            !p.parent().is_some_and(|d| dep_dirs.contains(&d))
                && !matches!(
                    p.extension().and_then(|x| x.to_str()),
                    Some("rlib" | "rmeta" | "so" | "dylib" | "dll" | "a" | "lib")
                )
        })
        .collect();
    let client_remaps = remaps(&spec.args);
    super::winpaths::unix_names(&scratch.display().to_string(), &files, &client_remaps)
}

/// `args` written one per line to an argument file in the job `scratch` (rustc reads `@file`):
/// a Windows command line holds at most 32 767 characters. Its path.
fn argfile(scratch: &Path, args: &[String]) -> anyhow::Result<PathBuf> {
    if args.iter().any(|a| a.contains(['\n', '\r'])) {
        bail!("a job argument with a line break");
    }
    let f = scratch.join("mmrc-args");
    std::fs::write(&f, args.join("\n"))?;
    Ok(f)
}

/// `args` with an `@file` argument ([`argfile`]) read back in its place.
fn expand_argfile(args: &[String]) -> anyhow::Result<Vec<String>> {
    match args {
        [one] if one.starts_with('@') => Ok(std::fs::read_to_string(&one[1..])?
            .lines()
            .map(str::to_string)
            .collect()),
        _ => Ok(args.to_vec()),
    }
}

/// The peer's own `rustc` (or, for clippy, its sibling `clippy-driver` given the rustc first,
/// as cargo runs it), exec'd directly with only `env` and mmrc's mark
/// ([`crate::rustc_entry::RAN_BY_MMRC`]), in `cwd`.
pub fn rustc_spec(
    rustc: &Path,
    clippy: bool,
    args: &[String],
    env: &[(String, String)],
    cwd: &Path,
) -> Spec {
    let (program, mut argv) = if clippy {
        (clippy_driver(rustc), vec![rustc.as_os_str().to_owned()])
    } else {
        (rustc.to_path_buf(), Vec::new())
    };
    argv.extend(args.iter().map(OsString::from));
    let mut env: Vec<(OsString, OsString)> = (env.iter())
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    env.push((crate::rustc_entry::RAN_BY_MMRC.into(), "1".into()));
    env.extend(crate::sys::emulated_libs().map(|(k, v)| (k.into(), v.into_os_string())));
    Spec {
        program,
        args: argv,
        env,
        cwd: Some(cwd.to_path_buf()),
    }
}

/// This process's start time ([`crate::daemon::procwatch::start_time`]), once; `None` if it
/// can't be read.
fn own_start() -> Option<u64> {
    static START: OnceLock<Option<u64>> = OnceLock::new();
    *START.get_or_init(|| {
        crate::sys::Pid::try_from(std::process::id())
            .ok()
            .and_then(crate::daemon::procwatch::start_time)
    })
}

/// The name of this process's `n`th job's scratch dir: `<pid>-<start>-<n>`, pinned to this
/// process by its start time (a pid alone is reused, by any process, after the daemon is
/// killed); `<pid>-<n>` if the start time can't be read.
fn scratch_name(n: u64) -> String {
    let pid = std::process::id();
    match own_start() {
        Some(start) => format!("{pid}-{start}-{n}"),
        None => format!("{pid}-{n}"),
    }
}

/// Who a scratch dir's name ([`scratch_name`]) says made it: the pid, and the start time it
/// was pinned to (none in an unpinned name).
fn scratch_owner(name: &OsStr) -> Option<(u32, Option<u64>)> {
    let mut parts = name.to_str()?.split('-');
    let pid = parts.next()?.parse().ok()?;
    let a: u64 = parts.next()?.parse().ok()?;
    match parts.next() {
        None => Some((pid, None)),
        Some(n) => {
            n.parse::<u64>().ok()?;
            parts.next().is_none().then_some((pid, Some(a)))
        }
    }
}

/// Remove from the scratch root `dir` (`<dir>/scratch`) what no running job uses: every job
/// dir ([`scratch_name`]) but this process's live jobs' and those of other processes still
/// running (a daemon draining on this state dir finishes its jobs there); a name that is
/// not a job's is never removed. A dir pinned to a start time
/// ([`scratch_name`]) is that process's only while a process with that pid has that start
/// time; an unpinned one (its maker's start time unreadable) while any process has its pid.
///
/// `false` if another sweep may remove more: a removal failed, or a pinned dir's process is
/// still running (it ends; a pinned name is never another's). Unpinned dirs left alone don't
/// count: a reused pid may run for the whole uptime, and every sweep would find the same; the
/// next daemon start's sweep looks again.
pub fn sweep_scratch(dir: &Path) -> bool {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    let me = std::process::id();
    let mut clean = true;
    for e in rd.flatten() {
        let name = e.file_name();
        if lock(&LIVE).contains(&name) {
            continue;
        }
        match scratch_owner(&name) {
            Some((pid, Some(start))) if pid != me && owned_by(pid, start) => {
                clean = false;
                continue;
            }
            Some((pid, None)) if pid != me && process_alive(pid) => continue,
            Some(_) => {}
            // Not a job's name: not mmrc's to remove.
            None => continue,
        }
        let p = e.path();
        let removed = match e.file_type() {
            Ok(t) if t.is_dir() => std::fs::remove_dir_all(&p),
            _ => std::fs::remove_file(&p),
        };
        if removed.is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
            clean = false;
        }
    }
    clean
}

/// [`sweep_scratch`] of `dir` on a thread of its own, at background priority; a root it leaves
/// unswept is swept again when a job next starts there. The daemon starts one as it starts
/// serving.
pub fn sweep_scratch_in_background(dir: PathBuf) {
    let at = dir.clone();
    let spawned = std::thread::Builder::new()
        .name("mmrc-scratch-sweep".into())
        .spawn(move || {
            crate::daemon::janitor::background_priority();
            if !sweep_scratch(&at) {
                lock(&UNSWEPT).insert(at);
            }
        });
    if spawned.is_err() {
        lock(&UNSWEPT).insert(dir);
    }
}

/// Whether process `pid` is running and started at `start` ([`own_start`]'s clock).
fn owned_by(pid: u32, start: u64) -> bool {
    crate::sys::Pid::try_from(pid)
        .ok()
        .filter(|p| *p > 0)
        .and_then(crate::daemon::procwatch::start_time)
        == Some(start)
}

/// Whether process `pid` exists (one we may not signal does).
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = crate::sys::Pid::try_from(pid) else {
        return false;
    };
    crate::sys::alive(pid)
}

/// The client's rust-src and rustc-src remaps, pointed at this machine's `sysroot`: the same
/// toolchain may live elsewhere here, and only the real source dir's paths must become
/// `/rustc/<hash>`. Only where the wrapper puts them, as the key reads them: the first of the
/// client's args (`args[lead..]`, after the scratch remaps), in [`SYSROOT_SRCS`] order, each
/// naming this toolchain's `commit`. The same text anywhere else is the user's, and stays.
///
/// With `slash` (a Unix client's job on Windows) each `TO` ends with `/`: rustc then joins the
/// rest of a std path to it as the std's own name has it, with `/`.
fn peer_sysroot_remaps(
    args: &[String],
    lead: usize,
    sysroot: &Path,
    commit: &str,
    slash: bool,
) -> Vec<String> {
    let mut out = args.to_vec();
    let mut at = lead;
    for src in &SYSROOT_SRCS {
        let Some((from, to)) = (out.get(at))
            .and_then(|a| a.strip_prefix("--remap-path-prefix="))
            .and_then(|v| v.rsplit_once('='))
        else {
            break;
        };
        // The client's sysroot joined to the dir with either separator (a Windows client
        // joins with `\`).
        let in_sysroot = from
            .strip_suffix(src.dir)
            .is_some_and(|head| head.ends_with('/') || head.ends_with('\\'));
        if to.strip_prefix(src.to) == Some(commit) && in_sysroot {
            out[at] = format!(
                "--remap-path-prefix={}={to}{}",
                sysroot.join(src.dir).display(),
                if slash { "/" } else { "" }
            );
            at += 1;
        }
    }
    out
}

/// Block until child `pid` has exited. Its `Child` holds a handle, so its pid stays its own.
#[cfg(windows)]
pub(crate) fn wait_unreaped(pid: crate::sys::Pid) {
    let _ = crate::sys::windows::wait_pid(pid);
}

/// Block until child `pid` has exited, leaving it unreaped (`WNOWAIT`).
///
/// macOS's `waitid` also reports a stopped child (SIGSTOP, `CLD_STOPPED`) under `WEXITED`
/// alone, at once on every call while it stays stopped. That is not an exit: only an exit ends
/// the wait; while the child is stopped it looks again shortly.
#[cfg(unix)]
pub(crate) fn wait_unreaped(pid: crate::sys::Pid) {
    // CLD_EXITED, CLD_KILLED, CLD_DUMPED: the same values on macOS and Linux (`libc` names
    // them only for Linux).
    const EXITED: [libc::c_int; 3] = [1, 2, 3];
    loop {
        // SAFETY: an all-zero `siginfo_t` is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `pid` is our child; `info` outlives the call.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            if EXITED.contains(&info.si_code) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        } else if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// An rmeta streams at the metadata line only for a compile without proc macros whose
    /// read variables name neither needle.
    #[test]
    fn settled_at_metadata_without_macros_or_scratch_variables() {
        let args = |externs: &[&str]| {
            let mut v = vec!["src/lib.rs", "--crate-type", "lib"];
            for e in externs {
                v.extend(["--extern", e]);
            }
            match crate::args::parse(&crate::test_util::os(&v), Path::new("/w")) {
                crate::args::Parsed::Args(a) => a,
                other => panic!("{other:?}"),
            }
        };
        let needles = vec![b"/s/scratch/1".to_vec(), b"/s/state".to_vec()];
        let d = b"/w/a.rmeta: /w/src/lib.rs\n\n/w/src/lib.rs:\n\n# env-dep:X=/w/y\n";
        let plain = args(&["a=/t/liba.rlib", "b=/t/libb.rmeta"]);
        assert!(settled_at_metadata(&plain, d, &needles));
        assert!(settled_at_metadata(&plain, b"", &needles));
        let ext = std::env::consts::DLL_EXTENSION;
        let macros = args(&["a=/t/liba.rlib", &format!("m=/t/libm.{ext}")]);
        assert!(!settled_at_metadata(&macros, d, &needles));
        let read = b"/w/a.rmeta: /w/src/lib.rs\n\n# env-dep:CARGO_MANIFEST_DIR=/s/scratch/1/w\n";
        assert!(!settled_at_metadata(&plain, read, &needles));
    }

    /// One front-end thread is for a crate whose rmeta goes ahead of the code still being
    /// generated; a check, a program and a crate with macros have nothing to send early.
    #[test]
    fn an_early_rmeta_needs_code_after_it_and_no_macros() {
        let early = |more: &[&str]| {
            let mut v = vec!["src/lib.rs", "--crate-type", "lib"];
            v.extend(more);
            match crate::args::parse(&crate::test_util::os(&v), Path::new("/w")) {
                crate::args::Parsed::Args(a) => streams_early(&a),
                other => panic!("{other:?}"),
            }
        };
        let lib = "--emit=dep-info,metadata,link";
        assert!(early(&[lib, "--extern", "a=/t/liba.rmeta"]));
        assert!(!early(&["--emit=dep-info,metadata"]));
        assert!(!early(&["--emit=dep-info,link"]));
        let m = format!("m=/t/libm.{}", std::env::consts::DLL_EXTENSION);
        assert!(!early(&[lib, "--extern", &m]));
    }

    use crate::remote::platform::{Linux, MacOs};
    use crate::toolchain::ToolchainId;

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn scratch_args_prefix_whole_paths_catch_all_first() {
        let args = strs(&[
            "--remap-path-prefix=/w=/mmrc-src",
            "--out-dir",
            "/t/debug/deps",
            "-L",
            "dependency=/t/debug/deps",
            "--extern",
            "a=/t/debug/deps/liba.rmeta",
            "/w/src/lib.rs",
            "/wx/y",
        ]);
        let roots = strs(&["/w", "/t"]);
        let want = strs(&[
            "--remap-path-prefix=/s/j/t=/t",
            "--remap-path-prefix=/s/j/w=/mmrc-src",
            "--remap-path-prefix=/s/j/w=/mmrc-src",
            "--out-dir",
            "/s/j/t/debug/deps",
            "-L",
            "dependency=/s/j/t/debug/deps",
            "--extern",
            "a=/s/j/t/debug/deps/liba.rmeta",
            "/s/j/w/src/lib.rs",
            "/wx/y",
        ]);
        let scratch = Path::new("/s/j");
        assert_eq!(scratch_args(&args, &roots, scratch, &MacOs, false), want);
        assert_eq!(scratch_args(&args, &roots, scratch, &Linux, false), want);
        let mut linked = want.clone();
        linked.extend(strs(&["-C", "link-arg=-Wl,-oso_prefix,/s/j"]));
        assert_eq!(scratch_args(&args, &roots, scratch, &MacOs, true), linked);
        assert_eq!(scratch_args(&args, &roots, scratch, &Linux, true), want);
    }

    /// A remap's FROM gets the prefix when it is a root, under one or above one; its TO never.
    #[test]
    fn scratch_args_rewrite_remap_from_only() {
        let args = strs(&[
            "--remap-path-prefix",
            "/home/u/.cargo=/cargo",
            "--remap-path-prefix=/x=/w",
            "--remap-path-prefix=/w/src=/src",
            "--remap-path-prefix=/elsewhere=/e",
        ]);
        let roots = strs(&["/home/u/.cargo/registry/src/x-1/src", "/w"]);
        assert_eq!(
            scratch_args(&args, &roots, Path::new("/s/j"), &Linux, false),
            strs(&[
                "--remap-path-prefix=/s/j/w=/w",
                "--remap-path-prefix=/s/j/home/u/.cargo/registry/src/x-1/src=\
                 /cargo/registry/src/x-1/src",
                "--remap-path-prefix",
                "/s/j/home/u/.cargo=/cargo",
                "--remap-path-prefix=/x=/w",
                "--remap-path-prefix=/s/j/w/src=/src",
                "--remap-path-prefix=/elsewhere=/e",
            ])
        );
    }

    /// One pass, longest root first: a root that is a prefix of the scratch dir is not applied
    /// twice.
    #[test]
    fn scratch_args_one_pass() {
        let args = strs(&["/s/a.rs", "/s/j2/b.rs"]);
        let roots = strs(&["/s/j2", "/s"]);
        assert_eq!(
            scratch_args(&args, &roots, Path::new("/s/j"), &Linux, false)[2..],
            strs(&["/s/j/s/a.rs", "/s/j/s/j2/b.rs"])
        );
    }

    #[test]
    fn scratch_env_prefixes_manifest_dir_and_out_dir() {
        let pairs = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let env = pairs(&[
            ("CARGO_MANIFEST_DIR", "/w/app"),
            ("OUT_DIR", "/t/debug/build/app-1/out"),
            ("CARGO_PKG_NAME", "app"),
            ("OTHER", "/wx:/usr/bin"),
        ]);
        assert_eq!(
            scratch_env(&env, &strs(&["/w", "/t"]), Path::new("/s/j"), &[]),
            pairs(&[
                ("CARGO_MANIFEST_DIR", "/s/j/w/app"),
                ("OUT_DIR", "/s/j/t/debug/build/app-1/out"),
                ("CARGO_PKG_NAME", "app"),
                ("OTHER", "/wx:/usr/bin"),
            ])
        );
        // One the crate keeps as a string stays what it is on the client.
        let own = strs(&["CARGO_MANIFEST_DIR"]);
        assert_eq!(
            scratch_env(&env, &strs(&["/w", "/t"]), Path::new("/s/j"), &own)[..2],
            pairs(&[
                ("CARGO_MANIFEST_DIR", "/w/app"),
                ("OUT_DIR", "/s/j/t/debug/build/app-1/out"),
            ])
        );
    }

    /// A file read by the client's own path is this machine's: found by the `.d`.
    #[test]
    fn a_file_read_by_a_client_path_is_found() {
        let read = |d: &str| read_by_own_path(d.as_bytes(), Path::new("/s/j"), &strs(&["/w"]));
        assert_eq!(
            read("/s/j/t/a.d: /s/j/w/src/lib.rs src/m.rs /usr/x.rs\n"),
            None
        );
        assert_eq!(
            read("/s/j/t/a.d: /s/j/w/src/lib.rs /w/data.txt\n").as_deref(),
            Some("/w/data.txt")
        );
    }

    #[test]
    fn strip_scratch_whole_path_only() {
        let s = Path::new("/s/j");
        assert_eq!(
            strip_scratch(b"/s/j/w/src/lib.rs", s, false),
            b"/w/src/lib.rs"
        );
        assert_eq!(
            strip_scratch(b"a /s/j/t/x b /s/j/w", s, false),
            b"a /t/x b /w"
        );
        assert_eq!(
            strip_scratch(b"/s/jx/w", s, false),
            b"/s/jx/w",
            "a longer name"
        );
        assert_eq!(
            strip_scratch(b"/x/s/j/w", s, false),
            b"/x/s/j/w",
            "inside a path"
        );
        assert_eq!(
            strip_scratch(b"\xff /s/j/w", s, false),
            b"\xff /w",
            "not UTF-8"
        );
    }

    #[test]
    fn strip_scratch_rewrites_artifact_json_and_diagnostics() {
        let s = Path::new("/s/j");
        assert_eq!(
            strip_scratch(
                br#"{"artifact":"/s/j/t/debug/deps/liba.rmeta","emit":"metadata"}"#,
                s,
                false
            ),
            br#"{"artifact":"/t/debug/deps/liba.rmeta","emit":"metadata"}"#
        );
        assert_eq!(
            strip_scratch(b"  --> /s/j/w/src/lib.rs:1:1\n", s, false),
            b"  --> /w/src/lib.rs:1:1\n"
        );
    }

    /// A clippy unit's fingerprint is over `[clippy-driver, rustc]`; the lookup finds that
    /// tool set (and the plain rustc's for a plain unit). A job's private view of a
    /// dependency dir of 1500 rmetas, cloned from the store (or hard-linked where clones are
    /// unsupported), and its time (printed for the report). The view is independent of the
    /// store: evicting a blob leaves it whole. An input blob of another size than the
    /// input's (cut short by a crash) is asked for again; one of the right size is not, unless
    /// the client has not shown it holds it; each digest once.
    #[test]
    fn missing_inputs_checks_sizes() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let f = td.path().join("a.rs");
        std::fs::write(&f, "pub fn a() {}\n").unwrap();
        let d = store.put_blob(&f).unwrap();
        let input = |path: &str, digest: Digest| InputFile {
            path: path.into(),
            digest,
            executable: false,
            size: 14,
            proof: Default::default(),
        };
        let inputs = [
            input("/w/a.rs", d),
            input("/w/b/../a.rs", d),
            input("/w/c.rs", [3; 32]),
        ];
        let shown = HashSet::from([d, [3; 32]]);
        assert_eq!(missing_inputs(&store, &inputs, &shown), vec![[3; 32]]);
        let mut all = vec![d, [3; 32]];
        all.sort_unstable();
        assert_eq!(
            missing_inputs(&store, &inputs, &HashSet::new()),
            all,
            "one the client has not shown is asked for as if lacking"
        );
        let blob = store.blob_file_for_tests(&d);
        std::fs::set_permissions(&blob, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&blob)
            .unwrap()
            .set_len(7)
            .unwrap();
        assert!(store.has_blob(&d), "there, cut short");
        let mut want = vec![d, [3; 32]];
        want.sort_unstable();
        assert_eq!(missing_inputs(&store, &inputs, &shown), want);
    }

    /// A blob one client is sending is not asked of it twice, and is another client's to be
    /// asked for all the same; what came whole is the sender's only.
    #[test]
    fn claims_are_each_clients_own() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        let (a, b, d, e) = ([1; 16], [2; 16], [7; 32], [8; 32]);
        let (mut first, others) = Claims::take(root, &a, &[d, e]);
        assert!(others.is_empty());
        let (again, others) = Claims::take(root, &a, &[d]);
        assert!(again.held.is_empty() && others == [d]);
        let (other, others) = Claims::take(root, &b, &[d]);
        assert!(other.held == [d] && others.is_empty());
        assert_eq!(
            wait_received(root, &a, &[d], &|| true),
            None,
            "being sent still"
        );
        first.received(&d);
        drop(first);
        drop(other);
        let came = |c| wait_received(root, c, &[d, e], &|| true);
        assert_eq!(came(&a), Some(vec![d]));
        assert_eq!(came(&b), Some(vec![]));
    }

    #[test]
    fn view_of_a_1500_file_dependency_dir() {
        const N: usize = 1500;
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = td.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut inputs = Vec::new();
        for i in 0..N {
            let f = src.join(format!("{i}"));
            std::fs::write(&f, format!("rmeta {i} {}", "x".repeat(8 << 10))).unwrap();
            inputs.push(InputFile {
                path: format!("/t/debug/deps/libd{i}-h.rmeta"),
                digest: store.put_blob(&f).unwrap(),
                executable: false,
                size: std::fs::metadata(&f).unwrap().len(),
                proof: Default::default(),
            });
        }
        let args = strs(&[
            "--crate-name",
            "x",
            "/w/src/lib.rs",
            "--out-dir",
            "/t/debug/deps",
            "-L",
            "dependency=/t/debug/deps",
        ]);
        let spec = JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: args.clone(),
            cwd: "/w".into(),
            env: vec![],
            inputs,
            dirs: strs(&["/w", "/t/debug/deps"]),
            roots: strs(&["/t/debug/deps", "/w"]),
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let client = parse_args(&args, Path::new("/w"), &host_cfg()).unwrap();
        let job = td.path().join("job");
        let t = std::time::Instant::now();
        let outputs = crate::outputs::expected_outputs(&client);
        let progressed = std::cell::Cell::new(0usize);
        let progress = || progressed.set(progressed.get() + 1);
        materialize(&store, &spec, &client, &outputs, &job, &progress).unwrap();
        let took = t.elapsed();
        eprintln!("view of {N} files: {took:?}");
        // A long view vouches for the job as it goes (heartbeats stop after `stall`
        // without progress, and the client would fall back on silence).
        assert!(progressed.get() >= N, "progress {} times", progressed.get());
        let first = &spec.inputs[0];
        let viewed = job.join("t/debug/deps/libd0-h.rmeta");
        let want = std::fs::read(store.blob_file_for_tests(&first.digest)).unwrap();
        assert_eq!(std::fs::read(&viewed).unwrap(), want);
        // Evicting every blob (none is referenced) leaves the view whole.
        store.forget_uses_for_tests();
        store.evict_to(|_| 0).unwrap();
        assert!(!store.has_blob(&first.digest));
        assert_eq!(std::fs::read(&viewed).unwrap(), want);
    }

    /// A proc-macro dylib, executable as cargo makes them and from a dir no `-L` names, is a
    /// hard link to its blob where the OS checks each new file it loads: the jobs after the
    /// first load a file that was checked.
    #[test]
    fn view_links_a_proc_macro_where_new_code_is_checked() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let f = td.path().join("m");
        std::fs::write(&f, "a proc-macro").unwrap();
        let input = |name: &str| InputFile {
            path: format!("/t/debug/build/m-1/out/{name}"),
            digest: store.put_blob(&f).unwrap(),
            executable: true,
            size: 12,
            proof: Default::default(),
        };
        let args = strs(&[
            "--crate-name",
            "x",
            "/w/src/lib.rs",
            "--out-dir",
            "/t/debug/deps",
        ]);
        let spec = JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: args.clone(),
            cwd: "/w".into(),
            env: vec![],
            inputs: vec![input("libm-1.dylib"), input("tool")],
            dirs: strs(&["/w", "/t/debug/deps"]),
            roots: strs(&["/t/debug/deps", "/w"]),
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let client = parse_args(&args, Path::new("/w"), &host_cfg()).unwrap();
        let job = td.path().join("job");
        materialize(&store, &spec, &client, &[], &job, &|| {}).unwrap();
        let ino = |p: &Path| crate::sys::fs::stat(p).unwrap().ino;
        let blob = ino(&store.blob_file_for_tests(&spec.inputs[0].digest));
        let at = |name: &str| job.join("t/debug/build/m-1/out").join(name);
        assert_eq!(
            ino(&at("libm-1.dylib")) == blob,
            crate::sys::fs::CHECKS_NEW_CODE
        );
        assert_ne!(ino(&at("tool")), blob, "only what a job loads");
    }

    /// An input at one of the job's expected output paths (here the unit's own rmeta
    /// from a previous build) is not placed in the view, so rustc finds nothing read-only
    /// where it writes; the other inputs of that dir are.
    #[test]
    fn view_places_no_input_at_an_output_path() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = td.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let input = |name: &str| {
            let f = src.join(name);
            std::fs::write(&f, name).unwrap();
            InputFile {
                path: format!("/t/debug/deps/{name}"),
                digest: store.put_blob(&f).unwrap(),
                executable: false,
                size: name.len() as u64,
                proof: Default::default(),
            }
        };
        let inputs = vec![input("libx-h.rmeta"), input("libd-1.rmeta")];
        let args = strs(&[
            "--crate-name",
            "x",
            "/w/src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-h",
            "--out-dir",
            "/t/debug/deps",
            "-L",
            "dependency=/t/debug/deps",
        ]);
        let spec = JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: args.clone(),
            cwd: "/w".into(),
            env: vec![],
            inputs,
            dirs: strs(&["/w", "/t/debug/deps"]),
            roots: strs(&["/t/debug/deps", "/w"]),
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let client = parse_args(&args, Path::new("/w"), &host_cfg()).unwrap();
        let job = td.path().join("job");
        let outputs = crate::outputs::expected_outputs(&client);
        materialize(&store, &spec, &client, &outputs, &job, &|| {}).unwrap();
        assert!(!job.join("t/debug/deps/libx-h.rmeta").exists());
        assert_eq!(
            std::fs::read(job.join("t/debug/deps/libd-1.rmeta")).unwrap(),
            b"libd-1.rmeta"
        );
    }

    /// A cfg for the tests' targets.
    fn host_cfg() -> Arc<TargetCfg> {
        Arc::new(TargetCfg::parse("target_os=\"macos\"\ntarget_vendor=\"apple\"\n").unwrap())
    }

    #[test]
    fn rustc_spec_execs_directly() {
        let rustc = Path::new("/tc/bin/rustc");
        let env = vec![("A".to_string(), "1".to_string())];
        let args = strs(&["--crate-name", "x"]);
        let c = rustc_spec(rustc, false, &args, &env, Path::new("/s/j/w"));
        assert_eq!(c.program, rustc);
        assert_eq!(c.args, ["--crate-name", "x"]);
        assert_eq!(c.cwd.as_deref(), Some(Path::new("/s/j/w")));
        assert_eq!(
            c.env,
            [
                (OsString::from("A"), OsString::from("1")),
                (OsString::from("MMRC_WRAPPED"), OsString::from("1"))
            ],
            "only `env`, and the mark"
        );

        // Clippy: the sibling clippy-driver, given the rustc first (as cargo runs it).
        let c = rustc_spec(rustc, true, &args, &env, Path::new("/s/j/w"));
        assert_eq!(c.program, Path::new("/tc/bin/clippy-driver"));
        assert_eq!(c.args, ["/tc/bin/rustc", "--crate-name", "x"]);
        assert_ne!(c.program, Path::new("/bin/sh"));
    }

    /// A served rustc that dies by a signal, killed by us (its client gone, the
    /// session failed: the guard drops) or by another, may have held this machine's codegen
    /// tokens: a new jobserver epoch starts. One that exits by itself, failing or not, starts
    /// none.
    #[test]
    fn signal_death_recounts_tokens() {
        let td = tempfile::tempdir().unwrap();
        let js = crate::daemon::jobserver::Jobserver::start(
            td.path(),
            2,
            std::time::Duration::from_secs(3600),
            std::time::Duration::ZERO,
        )
        .expect("a jobserver");
        let admission = Admission::new(2, 2, Some(js));
        let rotations = || admission.counters().1;
        let sh = |script: &str| Spec {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), script.into()],
            env: Vec::new(),
            cwd: None,
        };
        let spawn = |script: &str| {
            spawn_long_lived(&sh(script), [Io::Null, Io::Null, Io::Null], &[], false).unwrap()
        };
        // Exits by itself: no recount, failing or not.
        let mut c = Child::new(spawn("exit 3"), &admission);
        assert_eq!(c.wait().unwrap(), 3);
        drop(c);
        assert_eq!(rotations(), 0);
        // Dropped while it runs (a send failed, the client is gone): killed, recounted.
        drop(Child::new(spawn("sleep 30"), &admission));
        assert_eq!(rotations(), 1);
        // Killed by another (the on-dead hook's SIGKILL, the OOM killer): recounted.
        let mut c = Child::new(spawn("kill -9 $$"), &admission);
        assert_eq!(c.wait().unwrap(), -1);
        drop(c);
        assert_eq!(rotations(), 2, "once");
    }

    /// `sh -c script`, its output piped.
    #[cfg(unix)]
    fn shell(script: &str) -> LongChild {
        let run = Spec {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), script.into()],
            env: Vec::new(),
            cwd: None,
        };
        spawn_long_lived(&run, [Io::Null, Io::Pipe, Io::Pipe], &[], false).unwrap()
    }

    /// The output of a rustc that left a process behind holding it is read to rustc's own end,
    /// not to that process's.
    #[cfg(unix)]
    #[test]
    fn output_ends_with_rustc_not_with_what_it_left_behind() {
        let mut c = shell("echo said; sleep 30 &");
        let began = Instant::now();
        let lines: Vec<_> = spawn_readers(&mut c).unwrap().collect();
        assert_eq!(lines, [(true, b"said\n".to_vec())]);
        assert!(began.elapsed() < Duration::from_secs(10));
        c.wait().unwrap();
    }

    /// Ending a job ends what its rustc started too (a linker, say).
    #[cfg(unix)]
    #[test]
    fn ending_a_rustc_ends_its_children() {
        use crate::daemon::procwatch::sample_cpu;
        let mut c = shell("sleep 30 & echo $!; wait");
        let (_, line) = spawn_readers(&mut c).unwrap().next().unwrap();
        let sleeper: crate::sys::Pid = String::from_utf8(line).unwrap().trim().parse().unwrap();
        assert!(sample_cpu(sleeper).is_some());
        end_tree(c.pid);
        c.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while sample_cpu(sleeper).is_some() {
            assert!(Instant::now() < deadline, "it runs on");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A clippy job reads the client's clippy config, never one of this
    /// machine's above its scratch dir. A job shipping its own config finds that one first;
    /// a job shipping none would find this machine's: refused.
    #[test]
    fn own_clippy_config_found_only_when_none_shipped() {
        let td = tempfile::tempdir().unwrap();
        let home = td.path().canonicalize().unwrap().join("home");
        let scratch = home.join("state/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let job = |inputs: &[&str], env: &[(&str, &str)]| JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: true,
            args: vec![],
            cwd: "/w".into(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            inputs: inputs
                .iter()
                .map(|p| InputFile {
                    path: p.to_string(),
                    digest: [0; 32],
                    executable: false,
                    size: 0,
                    proof: Default::default(),
                })
                .collect(),
            dirs: vec![],
            roots: vec![],
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let member = [("CARGO_MANIFEST_DIR", "/w/crates/a")];
        let none = job(&["/w/crates/a/src/lib.rs"], &member);
        assert_eq!(
            own_clippy_config(&none, &scratch),
            None,
            "no config anywhere"
        );
        // This machine has a config of its own in its home.
        std::fs::write(home.join("clippy.toml"), "").unwrap();
        assert_eq!(
            own_clippy_config(&none, &scratch),
            Some(home.join("clippy.toml"))
        );
        let shipped = job(&["/w/crates/a/src/lib.rs", "/w/clippy.toml"], &member);
        assert_eq!(
            own_clippy_config(&shipped, &scratch),
            None,
            "the client's first"
        );
        let dotted = job(&["/w/crates/a/.clippy.toml"], &member);
        assert_eq!(own_clippy_config(&dotted, &scratch), None);
        // A config below the start dir is never looked at.
        let below = job(&["/w/crates/a/src/clippy.toml"], &member);
        assert!(own_clippy_config(&below, &scratch).is_some());
    }

    fn names(dir: &Path) -> BTreeSet<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// A sweep removes the scratch of jobs no process runs (an exited daemon's,
    /// this process's own left behind), and keeps this process's running jobs' and
    /// those of a process still running (a daemon draining on the same state dir).
    #[test]
    fn sweep_keeps_running_jobs_scratch() {
        use std::process::{Command, Stdio};
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("scratch");
        let live = Scratch::create(&dir).unwrap();
        std::fs::write(live.path().join("lib.rs"), "x").unwrap();
        let live_name = live.name.clone().into_string().unwrap();
        let mut exited = Command::new("true").spawn().unwrap();
        let gone = exited.id();
        exited.wait().unwrap();
        std::fs::create_dir_all(dir.join(format!("{gone}-0/w/src"))).unwrap();
        let mut running = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let other = pinned(running.id(), 0);
        std::fs::create_dir_all(dir.join(&other).join("w")).unwrap();
        std::fs::create_dir_all(dir.join(format!("{}-999999999/w", std::process::id()))).unwrap();
        // Not a job's name: not mmrc's, kept.
        std::fs::write(dir.join("stray"), "x").unwrap();
        let stray = "stray".to_string();

        assert!(!sweep_scratch(&dir), "a running process's scratch stays");
        assert_eq!(
            names(&dir),
            BTreeSet::from([live_name.clone(), other.clone(), stray.clone()])
        );
        drop(running.stdin.take());
        running.wait().unwrap();
        assert!(sweep_scratch(&dir));
        assert_eq!(names(&dir), BTreeSet::from([live_name, stray.clone()]));
        drop(live);
        assert_eq!(names(&dir), BTreeSet::from([stray]));
        assert!(sweep_scratch(&td.path().join("missing")));
    }

    /// The name a running process `pid`'s `n`th scratch dir has, pinned `by` its start time.
    fn pinned_by(pid: u32, by: u64, n: u64) -> String {
        let start = crate::daemon::procwatch::start_time(pid as crate::sys::Pid).unwrap();
        format!("{pid}-{}-{n}", start + by)
    }

    fn pinned(pid: u32, n: u64) -> String {
        pinned_by(pid, 0, n)
    }

    /// A killed daemon's scratch names its start time, so a process that has
    /// its pid now (after a reboot, any process) does not keep it; a running owner's stays and
    /// is looked at again. An unpinned dir (no start time) stays while its pid runs, but
    /// asks for no sweep at every job: every one would find the same.
    #[test]
    fn sweep_removes_the_scratch_of_a_reused_pid() {
        use std::process::{Command, Stdio};
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("scratch");
        let mut running = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let pid = running.id();
        let killed = pinned_by(pid, 1, 3);
        let owned = pinned(pid, 0);
        for n in [&killed, &owned] {
            std::fs::create_dir_all(dir.join(n).join("w")).unwrap();
        }
        assert!(!sweep_scratch(&dir), "the running owner's: looked at again");
        assert_eq!(names(&dir), BTreeSet::from([owned.clone()]));

        std::fs::remove_dir_all(dir.join(&owned)).unwrap();
        let unpinned = format!("{pid}-0");
        std::fs::create_dir_all(dir.join(&unpinned)).unwrap();
        assert!(sweep_scratch(&dir), "no sweep again for an unpinned dir");
        assert_eq!(names(&dir), BTreeSet::from([unpinned]));
        drop(running.stdin.take());
        running.wait().unwrap();
        assert!(sweep_scratch(&dir));
        assert!(names(&dir).is_empty());
        assert!(scratch_name(5).ends_with("-5"));
        assert_eq!(
            scratch_owner(OsStr::new(&scratch_name(5))),
            Some((std::process::id(), own_start()))
        );
    }

    /// A job's scratch that can't be removed when the job ends is left to a later
    /// sweep, which the next job there starts (off its own path).
    #[test]
    fn scratch_not_removable_at_the_end_is_swept_later() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("scratch");
        let job = Scratch::create(&dir).unwrap();
        let path = job.path().to_path_buf();
        let held = path.join("held");
        std::fs::create_dir(&held).unwrap();
        std::fs::write(held.join("out.o"), "x").unwrap();
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o555)).unwrap();
        drop(job);
        let stayed = path.exists();
        std::fs::set_permissions(&held, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(stayed, "not removable while read-only");
        assert!(lock(&UNSWEPT).remove(&dir), "left for a later sweep");
        assert!(sweep_scratch(&dir));
        assert!(!path.exists());
    }

    /// A scratch name an earlier process with this pid left (after a reboot) is reused.
    /// A sweep removes only what a job's name says mmrc made; anything else
    /// in the scratch root stays. A scratch root is made private to the user.
    #[test]
    fn sweep_leaves_foreign_files_and_scratch_is_private() {
        use crate::sys::fs::PermissionsExt;
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("scratch");
        let job = Scratch::create(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        drop(job);
        std::fs::create_dir_all(dir.join("My Project/edit")).unwrap();
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        std::fs::create_dir_all(dir.join("999999999-5")).unwrap();
        assert!(sweep_scratch(&dir));
        assert!(dir.join("My Project/edit").is_dir());
        assert!(dir.join("notes.txt").is_file());
        assert!(
            !dir.join("999999999-5").exists(),
            "a dead process's job dir goes"
        );
    }

    #[test]
    fn scratch_name_of_an_earlier_process_reused() {
        let td = tempfile::tempdir().unwrap();
        let dir = td.path().join("scratch");
        let n = NEXT_JOB.load(Ordering::Relaxed);
        for k in n..n + 64 {
            let old = dir.join(scratch_name(k));
            std::fs::create_dir_all(old.join("w")).unwrap();
            std::fs::write(old.join("w/lib.rs"), "old").unwrap();
        }
        let job = Scratch::create(&dir).unwrap();
        assert_eq!(std::fs::read_dir(job.path()).unwrap().count(), 0, "fresh");
    }

    #[test]
    fn sysroot_remaps_name_the_peer_sysroot() {
        let hash = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf";
        let other = "1111111111111111111111111111111111111111";
        let src =
            |h: &str| format!("--remap-path-prefix=/client/tc/lib/rustlib/src/rust=/rustc/{h}");
        let dev =
            format!("--remap-path-prefix=/client/tc/lib/rustlib/rustc-src/rust=/rustc-dev/{hash}");
        let scratch = "--remap-path-prefix=/s/j/w=/w".to_string();
        let args = vec![
            scratch.clone(),
            src(hash),
            dev.clone(),
            "--remap-path-prefix=/w/lib/rustlib/src/rust=/elsewhere".to_string(),
            // The shape past the wrapper's positions is the user's.
            src(hash),
            "--crate-name".to_string(),
        ];
        let peer = PathBuf::from("/peer/tc");
        let ours = format!("--remap-path-prefix=/peer/tc/lib/rustlib/src/rust=/rustc/{hash}");
        let ours_dev =
            format!("--remap-path-prefix=/peer/tc/lib/rustlib/rustc-src/rust=/rustc-dev/{hash}");
        let mut want = args.clone();
        want[1] = ours.clone();
        want[2] = ours_dev.clone();
        assert_eq!(peer_sysroot_remaps(&args, 1, &peer, hash, false), want);
        // rustc-src only (no rust-src installed there).
        let only_dev = vec![scratch.clone(), dev.clone(), src(hash)];
        assert_eq!(
            peer_sysroot_remaps(&only_dev, 1, &peer, hash, false),
            [scratch.clone(), ours_dev, src(hash)]
        );
        // Another toolchain's hash is not this one's remap.
        let foreign = vec![scratch.clone(), src(other)];
        assert_eq!(
            peer_sysroot_remaps(&foreign, 1, &peer, hash, false),
            foreign
        );
        // Nothing at the wrapper's positions (the scratch remaps come first).
        assert_eq!(peer_sysroot_remaps(&args, 0, &peer, hash, false), args);
    }

    #[test]
    fn under_stays_inside() {
        let j = Path::new("/s/j");
        assert_eq!(under(j, "/w/src").unwrap(), PathBuf::from("/s/j/w/src"));
        assert!(under(j, "w/src").is_err());
        assert!(under(j, "/w/../../etc").is_err());
        assert!(under(j, "/..").is_err());
        // A `..` that stays inside keeps its text: rustc gets the path as the client spelled
        // it, and the scratch dirs before the `..` are real.
        assert_eq!(
            under(j, "/w/../t/x").unwrap(),
            PathBuf::from("/s/j/w/../t/x")
        );
    }

    /// An arg or env path past a root that climbs above `/` refuses the job; a
    /// `..` that stays inside doesn't.
    #[test]
    fn job_paths_past_a_root_stay_inside() {
        let spec = |args: &[&str], env: &[(&str, &str)]| JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: strs(args),
            cwd: "/w".into(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            inputs: vec![],
            dirs: vec![],
            roots: strs(&["/w", "/t"]),
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let ok = spec(
            &["-L", "dependency=/w/../t/debug/deps", "/w/src/lib.rs"],
            &[("OUT_DIR", "/t/debug/build/x/out")],
        );
        assert_eq!(paths_stay_inside(&ok), Ok(()));
        let arg = spec(&["-L", "dependency=/w/../../../x"], &[]);
        assert_eq!(paths_stay_inside(&arg), Err("/w/../../../x".into()));
        let env = spec(&[], &[("PATHS", "/bin:/t/../../etc")]);
        assert_eq!(paths_stay_inside(&env), Err("/t/../../etc".into()));
        // Not past a root: never prefixed, nothing to check.
        let other = spec(&["--cfg=x", "/../y"], &[]);
        assert_eq!(paths_stay_inside(&other), Ok(()));
    }

    /// The job gets this machine's own value of a variable, once: a program that finds a name
    /// twice takes the first.
    #[test]
    fn this_machines_variables_replace_the_clients() {
        let var = |k: &str, v: &str| (k.to_string(), v.to_string());
        let mut env = vec![var("SDKROOT", "/client/sdk"), var("CARGO_PKG_NAME", "a")];
        set_own(
            &mut env,
            vec![var("SDKROOT", "/own/sdk"), var("PATH", "/bin")],
        );
        let want = [
            var("CARGO_PKG_NAME", "a"),
            var("SDKROOT", "/own/sdk"),
            var("PATH", "/bin"),
        ];
        assert_eq!(env, want);
    }

    /// A job that links doesn't run where its developer dir's SDK is gone (an Xcode being
    /// replaced): it would link with another one. One that doesn't link needs none.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_links_without_the_sdk_that_was_compared() {
        let td = tempfile::tempdir().unwrap();
        let gone = td.path().join("no/Developer");
        assert!(peer_env(td.path(), Some(&gone), true).is_err());
        let env = peer_env(td.path(), Some(&gone), false).unwrap();
        assert!(env.iter().all(|(k, _)| k != "SDKROOT"));
    }

    /// A job that writes outside its roots is not run, nor one whose outputs can't be told
    /// (a program for a target whose names mmrc doesn't know): it could write anywhere.
    #[test]
    fn a_job_whose_outputs_are_not_known_is_not_run() {
        let uefi = "target_family=\"\"\ntarget_os=\"uefi\"\n";
        let cfg = Arc::new(TargetCfg::parse(uefi).unwrap());
        let roots = strs(&["/w", "/t"]);
        let outputs = |more: &[&str]| {
            let mut v = strs(&["--crate-name", "x", "src/main.rs"]);
            v.extend(strs(more));
            let args = parse_args(&v, Path::new("/w"), &cfg).unwrap();
            job_outputs(&args, &roots)
        };
        let lib = ["--crate-type", "lib", "--out-dir"];
        let inside = outputs(&[&lib[..], &["/t"]].concat());
        assert_eq!(inside.unwrap(), [PathBuf::from("/t/libx.rlib")]);
        assert!(outputs(&[&lib[..], &["/other"]].concat()).is_err());
        for dir in ["/other", "/t"] {
            let bin = ["--crate-type", "bin", "--out-dir", dir];
            assert!(outputs(&bin).is_err(), "{dir}");
            let asm = [&bin[..], &["--emit=asm=/other/x.s,link"]].concat();
            assert!(outputs(&asm).is_err(), "{dir}");
        }
    }

    /// An output that a root moves nowhere would be this machine's own file.
    #[test]
    fn outputs_outside_the_job_are_found() {
        let job = Path::new("/s/j");
        let out = |dir: &str, root: &str| {
            let args = strs(&["--out-dir", dir]);
            let args = scratch_args(&args, &strs(&[root]), job, &Linux, false);
            vec![PathBuf::from(args.last().unwrap()).join("a.rlib")]
        };
        let outside = |v: Vec<PathBuf>| written_outside(&v, job).is_some();
        assert!(!outside(out("/t/deps", "/t")));
        assert!(outside(out("/t/deps", "/")));
        assert!(outside(out("/t/deps", "/x/../t")));
        assert!(outside(vec!["/s/j/../k/a.rlib".into()]));
    }

    #[test]
    fn collapse_resolves_parent_dirs_lexically() {
        let c = |p: &str| collapse(Path::new(p));
        assert_eq!(c("/w/../t/./x"), Some(PathBuf::from("/t/x")));
        assert_eq!(c("/w/a/b/../../t"), Some(PathBuf::from("/w/t")));
        assert_eq!(c("/w/.."), Some(PathBuf::from("/")));
        assert_eq!(c("/w/../.."), None);
        assert_eq!(c("w/x"), None);
    }

    /// A linking job runs only with the client's linker pieces; one that doesn't link, or is
    /// named by its target identity, runs whatever they are.
    #[test]
    fn linking_jobs_need_the_same_linker_pieces() {
        let tc = Toolchain {
            fingerprint: [1; 32],
            cross_base: [2; 32],
            link_tools: [3; 32],
            host: "h".into(),
            release: "1".into(),
            commit: "c".into(),
            sysroot: PathBuf::from("/s"),
        };
        let spec = |links: bool, link_tools: Option<Digest>| JobSpec {
            toolchain: [1; 32],
            toolchain_id: tc.id(),
            clippy: false,
            args: Vec::new(),
            cwd: "/w".into(),
            env: vec![],
            inputs: Vec::new(),
            dirs: Vec::new(),
            roots: Vec::new(),
            links,
            link: None,
            link_tools,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        assert_eq!(link_tools_fit(&spec(true, Some([3; 32])), &tc), Ok(()));
        assert_eq!(link_tools_fit(&spec(false, None), &tc), Ok(()));
        assert!(matches!(
            link_tools_fit(&spec(true, Some([4; 32])), &tc),
            Err(Refusal::Link { .. })
        ));
        assert!(link_tools_fit(&spec(true, None), &tc).is_err());
        let cross = JobSpec {
            cross: Some(crate::remote::proto::CrossJob {
                target: "wasm32-unknown-unknown".into(),
                identity: [5; 32],
            }),
            ..spec(true, Some([4; 32]))
        };
        assert_eq!(link_tools_fit(&cross, &tc), Ok(()));
        // An Apple link that strips nothing runs none of them.
        let mac = Toolchain {
            host: "aarch64-apple-darwin".into(),
            ..tc.clone()
        };
        let mut job = spec(true, Some([4; 32]));
        assert_eq!(link_tools_fit(&job, &mac), Ok(()));
        job.args = vec!["-Cstrip=debuginfo".into()];
        assert!(link_tools_fit(&job, &mac).is_err(), "it strips");
    }

    /// Two inputs whose names differ only in case are both there, or the job is refused where
    /// this disk takes them for one. The same file named so twice is no matter.
    #[test]
    fn inputs_that_differ_in_case_are_not_mixed_up() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let input = |path: &str, text: &str| {
            let src = td.path().join("src.txt");
            std::fs::write(&src, text).unwrap();
            InputFile {
                path: path.into(),
                digest: store.put_blob(&src).unwrap(),
                executable: false,
                size: text.len() as u64,
                proof: Default::default(),
            }
        };
        let args = strs(&["--crate-name", "x", "/w/lib.rs"]);
        let view = |name: &str, inputs: Vec<InputFile>| {
            let spec = JobSpec {
                toolchain: [0; 32],
                toolchain_id: ToolchainId {
                    release: "1".into(),
                    commit: "c".into(),
                    host: "h".into(),
                },
                clippy: false,
                args: args.clone(),
                cwd: "/w".into(),
                env: vec![],
                inputs,
                dirs: vec![],
                roots: strs(&["/w"]),
                links: false,
                link: None,
                link_tools: None,
                cross: None,
                wire: Default::default(),
                job: Default::default(),
                speculative: false,
                push: false,
                ahead: vec![],
                own_env: vec![],
                earlier: vec![],
                proofs: vec![],
            };
            let client = parse_args(&args, Path::new("/w"), &host_cfg()).unwrap();
            let job = td.path().join(name);
            materialize(&store, &spec, &client, &[], &job, &|| {}).map(|()| job)
        };
        std::fs::write(td.path().join("case"), "").unwrap();
        let one = td.path().join("CASE").exists();
        match view("a", vec![input("/w/m.rs", "one"), input("/w/M.rs", "two")]) {
            Err(e) => assert!(one && e.is::<OneFileHere>(), "{e}"),
            Ok(job) => {
                assert!(!one, "mixed up");
                assert_eq!(std::fs::read(job.join("w/m.rs")).unwrap(), b"one");
            }
        }
        view("b", vec![input("/w/m.rs", "one"), input("/w/M.rs", "one")]).unwrap();
    }

    /// On the peer: an input spelled with `..` lands where the `..` leads (the dirs
    /// before it made), and one that names a file already placed by another spelling is
    /// placed once; neither may land on an output, whatever its spelling.
    #[test]
    fn materialize_places_parent_dir_spellings() {
        let td = tempfile::tempdir().unwrap();
        let store = Store::open(&td.path().join("store"), u64::MAX).unwrap();
        let src = td.path().join("src.txt");
        std::fs::write(&src, b"data").unwrap();
        let digest = store.put_blob(&src).unwrap();
        let input = |path: &str| InputFile {
            path: path.into(),
            digest,
            executable: false,
            size: 4,
            proof: Default::default(),
        };
        let args = strs(&[
            "--crate-name",
            "x",
            "--crate-type",
            "lib",
            "/w/src/lib.rs",
            "--out-dir",
            "/t/debug/deps",
        ]);
        let spec = JobSpec {
            toolchain: [0; 32],
            toolchain_id: ToolchainId {
                release: "1".into(),
                commit: "c".into(),
                host: "h".into(),
            },
            clippy: false,
            args: args.clone(),
            cwd: "/w".into(),
            env: vec![],
            inputs: vec![
                input("/w/src/../../shared/data.txt"),
                input("/shared/data.txt"),
                input("/w/../t/debug/deps/libx.rlib"),
            ],
            dirs: strs(&["/w/src", "/w/../t/debug/deps"]),
            roots: strs(&["/w/../t/debug/deps", "/w"]),
            links: false,
            link: None,
            link_tools: None,
            cross: None,
            wire: Default::default(),
            job: Default::default(),
            speculative: false,
            push: false,
            ahead: vec![],
            own_env: vec![],
            earlier: vec![],
            proofs: vec![],
        };
        let client = parse_args(&args, Path::new("/w"), &host_cfg()).unwrap();
        let job = td.path().join("job");
        let outputs = crate::outputs::expected_outputs(&client);
        materialize(&store, &spec, &client, &outputs, &job, &|| {}).unwrap();
        assert_eq!(std::fs::read(job.join("shared/data.txt")).unwrap(), b"data");
        assert!(job.join("w/src").is_dir());
        assert!(job.join("t/debug/deps").is_dir());
        assert!(
            !job.join("t/debug/deps/libx.rlib").exists(),
            "an output, spelled another way"
        );
    }
}

/// Remote jobs waiting for a slot here.
fn others_wait(state: &State) -> bool {
    state.admission.waiting() > state.admission.waiting_local()
}

/// The speculative jobs this machine runs for peers, each with its rustc's pid while
/// unreaped.
#[derive(Debug, Default)]
pub struct SpecRuns(Mutex<Vec<Arc<SpecRun>>>);

/// One running speculative job.
#[derive(Debug)]
pub struct SpecRun {
    pid: Arc<Mutex<Option<crate::sys::Pid>>>,
    preempted: std::sync::atomic::AtomicBool,
}

/// A running speculative job's registration; dropped, it leaves.
struct Speculative<'a> {
    runs: &'a SpecRuns,
    run: Arc<SpecRun>,
}

impl SpecRuns {
    fn all(&self) -> MutexGuard<'_, Vec<Arc<SpecRun>>> {
        lock(&self.0)
    }

    fn register(&self, pid: Arc<Mutex<Option<crate::sys::Pid>>>) -> Speculative<'_> {
        let run = Arc::new(SpecRun {
            pid,
            preempted: std::sync::atomic::AtomicBool::new(false),
        });
        self.all().push(run.clone());
        Speculative { runs: self, run }
    }

    /// End the newest speculative job, if any.
    fn preempt_one(&self) {
        let newest = (self.all().iter().rev())
            .find(|r| !r.preempted.load(Ordering::SeqCst))
            .cloned();
        if let Some(r) = newest {
            r.end();
        }
    }
}

impl Speculative<'_> {
    /// End its rustc: the slot goes to other work.
    fn preempt(&self) {
        self.run.end();
    }

    fn preempted(&self) -> bool {
        self.run.preempted.load(Ordering::SeqCst)
    }
}

impl SpecRun {
    fn end(&self) {
        self.preempted.store(true, Ordering::SeqCst);
        if let Some(pid) = *lock(&self.pid) {
            end_tree(pid);
        }
        crate::log::limited("speculative_preempted", |n| {
            tracing::info!(
                "a speculative job gave its slot up to other work{}",
                crate::log::more(n)
            )
        });
    }
}

impl Drop for Speculative<'_> {
    fn drop(&mut self) {
        self.runs.all().retain(|r| !Arc::ptr_eq(r, &self.run));
    }
}

#[cfg(test)]
mod any_os_tests {
    use super::*;

    /// Speculative jobs giving their slots up are one line a minute, the rest counted; each
    /// job ends once, the newest first.
    #[test]
    fn preempted_speculative_jobs_are_one_line() {
        let runs = SpecRuns::default();
        let jobs: Vec<Speculative> = (0..5).map(|_| runs.register(Default::default())).collect();
        runs.preempt_one();
        assert!(jobs[4].preempted() && !jobs[3].preempted());
        for _ in 0..5 {
            runs.preempt_one();
        }
        assert!(jobs.iter().all(Speculative::preempted));
        assert!(crate::log::suppressed("speculative_preempted") >= 4);
    }

    /// A Windows client's sysroot remaps (the dir joined with `\`) name the peer's sysroot too.
    #[test]
    fn windows_client_sysroot_remaps_name_the_peer_sysroot() {
        let hash = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf";
        let tc = r"C:\Users\a\.rustup\toolchains\stable-x86_64-pc-windows-msvc";
        let args = vec![
            r"--remap-path-prefix=C:\s\j\C\w=C:\w".to_string(),
            format!(r"--remap-path-prefix={tc}\lib/rustlib/src/rust=/rustc/{hash}"),
            format!(r"--remap-path-prefix={tc}\lib/rustlib/rustc-src/rust=/rustc-dev/{hash}"),
            "--crate-name".to_string(),
        ];
        let peer = PathBuf::from("/peer/tc");
        let mut want = args.clone();
        want[1] = format!(
            "--remap-path-prefix={}=/rustc/{hash}",
            peer.join("lib/rustlib/src/rust").display()
        );
        want[2] = format!(
            "--remap-path-prefix={}=/rustc-dev/{hash}",
            peer.join("lib/rustlib/rustc-src/rust").display()
        );
        assert_eq!(peer_sysroot_remaps(&args, 1, &peer, hash, false), want);
        // A dir name that only ends like the source dir is not the sysroot's.
        let near = vec![format!(
            r"--remap-path-prefix={tc}\xlib/rustlib/src/rust=/rustc/{hash}"
        )];
        assert_eq!(peer_sysroot_remaps(&near, 0, &peer, hash, false), near);
    }
}
