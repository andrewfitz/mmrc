//! A new connection's hello and first frame, routed to its handler, and the control queries.

use crate::config::{Config, ConfigError};
use crate::daemon::conn::{Conn, WRITE_TIMEOUT};
use crate::daemon::handle::Handler;
use crate::daemon::state::{End, State};
use crate::hashcache::hex;
use crate::protocol::{
    Channel, ClientMsg, Control, ControlReply, FlightStatus, PROTOCOL_VERSION, ServerMsg,
    StartedBy, Status, StorageStatus, StoreStatus, accept_hello_claiming, read_frame,
    read_frame_bounded, write_frame,
};
use crate::sys::net::UnixStream;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// How long a new connection may take to send its hello, and then its first frame.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// A first frame that does not belong on the channel the hello named: a local client (wrapper,
/// CLI) opening a peer session, or a peer sending a request or a control query. The
/// connection is closed unanswered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelMismatch {
    /// The channel the hello named.
    pub hello: Channel,
    /// The first frame's kind: `request`, `control`, `peer` or `admit`.
    pub frame: &'static str,
}

impl std::fmt::Display for ChannelMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "a {} frame after a {:?} hello", self.frame, self.hello)
    }
}

impl std::error::Error for ChannelMismatch {}

/// Serve one connection until the wrapper is done with it. Every connection starts with the
/// byte hello: a client whose protocol differs is counted and closed, and a first
/// frame that does not belong on the hello's channel is refused ([`ChannelMismatch`]).
pub fn handle_connection(state: &State, stream: UnixStream) -> anyhow::Result<()> {
    handle(state, stream, None)
}

/// A connection the farm's listener relays: the member's proven key, where it came from, and
/// how it arrived here.
#[derive(Clone, Copy, Debug)]
pub struct Relayed {
    pub key: crate::net::identity::PublicKey,
    pub from: std::net::SocketAddr,
    pub arrival: crate::daemon::listen::Arrival,
}

/// A socket option that can't be set because the client already closed its end (macOS:
/// `EINVAL`) reads as the client leaving.
fn gone(e: std::io::Error) -> std::io::Error {
    if e.raw_os_error() == Some(libc::EINVAL) {
        std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the client left")
    } else {
        e
    }
}

/// Serve a connection the farm's listener relayed from a member: the peer channel only, its
/// node id the key's.
pub fn handle_relayed(state: &State, stream: UnixStream, relayed: Relayed) -> anyhow::Result<()> {
    handle(state, stream, Some(relayed))
}

/// Who was refused, for the log: the daemon of `member`, else a program here, by its pid.
fn refused_who(member: Option<&str>, pid: Option<crate::sys::Pid>) -> String {
    match (member, pid) {
        (Some(name), _) => format!("the daemon of {name}"),
        (None, Some(pid)) => format!("a client (pid {pid})"),
        (None, None) => "a client".to_string(),
    }
}

fn handle(state: &State, stream: UnixStream, relayed: Option<Relayed>) -> anyhow::Result<()> {
    // A drain waits for this connection until it turns out to be a peer's.
    let held = state.conns.hold();
    // Who connected, read before anything it sends is believed.
    let peer = crate::daemon::procwatch::peer(&stream);
    let fails = &state.opts.fail_clones;
    let cloned = if fails.load(Ordering::Relaxed) > 0 && fails.fetch_sub(1, Ordering::Relaxed) > 0 {
        Err(std::io::Error::other("second handles disabled"))
    } else {
        stream.try_clone()
    };
    let mut reader = match cloned {
        Ok(r) => r,
        Err(e) => {
            // Told, as when no thread can be had: a wrapper would retry a dropped connection.
            if relayed.is_none() {
                crate::daemon::server::turn_away(stream);
            }
            return Err(e.into());
        }
    };
    reader
        .set_read_timeout(Some(FIRST_FRAME_TIMEOUT))
        .map_err(gone)?;
    reader
        .set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(gone)?;
    let hooks = &state.opts.hooks;
    let channel = match accept_hello_claiming(
        &mut reader,
        hooks.protocol(),
        hooks.peer_protocol(),
        hooks.build_time(),
    ) {
        Ok(Ok(channel)) => channel,
        Ok(Err(theirs)) => {
            state.stats.version_mismatch.fetch_add(1, Ordering::Relaxed);
            let member = relayed
                .as_ref()
                .map(|r| (state.membership.name_of(&r.key)).unwrap_or_else(|| r.from.to_string()));
            let who = refused_who(member.as_deref(), peer.as_ref().map(|p| p.pid));
            // Each member by its name, all the programs here together.
            crate::log::limited_for("version_mismatch", member.as_deref().unwrap_or(""), |n| {
                tracing::info!(
                    "refused {who} of another version: {theirs}{}",
                    crate::log::more(n)
                )
            });
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            // Not a mmrc hello at all.
            state.stats.version_mismatch.fetch_add(1, Ordering::Relaxed);
            crate::log::limited("version_mismatch", |n| {
                tracing::info!(
                    "refused a client without a hello: {e}{}",
                    crate::log::more(n)
                )
            });
            return Ok(());
        }
        // A link's probe: it proved the key and left.
        Err(e) if relayed.is_some() && e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if relayed.is_some() != (channel == Channel::Peer) {
        tracing::info!(
            "refused a {} connection on the {channel:?} channel",
            if relayed.is_some() {
                "relayed"
            } else {
                "local"
            }
        );
        return Ok(());
    }
    reader.set_write_timeout(None)?;
    let first = match relayed {
        None => read_frame::<_, ClientMsg>(&mut reader)?,
        Some(_) => {
            use crate::remote::proto::{PEER_HELLO_DECODED, PEER_HELLO_MAX};
            read_frame_bounded::<_, ClientMsg>(&mut reader, PEER_HELLO_MAX, PEER_HELLO_DECODED)?
        }
    };
    // A leader's wrapper may legitimately run rustc for hours before its next frame.
    reader.set_read_timeout(None)?;
    let mismatch = |frame| ChannelMismatch {
        hello: channel,
        frame,
    };
    match (channel, first) {
        (Channel::Local, ClientMsg::Control(c)) => control(state, stream, c),
        (Channel::Local, ClientMsg::Request(r)) => {
            let conn = Conn::registered(
                stream,
                reader,
                state.opts.heartbeat,
                state.opts.watchdog,
                &state.conns,
            )?;
            Handler::new(state, conn, peer).request(r)
        }
        (Channel::Local, ClientMsg::Admit(a)) => {
            let conn = Conn::registered(
                stream,
                reader,
                state.opts.heartbeat,
                state.opts.watchdog,
                &state.conns,
            )?;
            Handler::new(state, conn, peer).admit_work(a)
        }
        (Channel::Local, ClientMsg::ScriptLookup { run, again }) => {
            let conn = Conn::registered(
                stream,
                reader,
                state.opts.heartbeat,
                state.opts.watchdog,
                &state.conns,
            )?;
            crate::daemon::scripts::lookup_run(state, conn, peer, run, again)
        }
        (
            Channel::Local,
            ClientMsg::ScriptStore {
                run,
                stdout,
                ms,
                fresh,
            },
        ) => {
            let conn = Conn::registered(
                stream,
                reader,
                state.opts.heartbeat,
                state.opts.watchdog,
                &state.conns,
            )?;
            crate::daemon::scripts::store_run(state, conn, run, stdout, ms, fresh)
        }
        (Channel::Local, ClientMsg::Run(r)) => {
            let conn = Conn::registered(
                stream,
                reader,
                state.opts.heartbeat,
                state.opts.watchdog,
                &state.conns,
            )?;
            crate::remote::run::ask(state, conn, *r)
        }
        (Channel::Peer, ClientMsg::Peer(h)) => {
            // Peer sessions last as long as the link: a drain does not wait for them.
            drop(held);
            let Some(Relayed { key, from, arrival }) = relayed else {
                return Ok(());
            };
            if h.node != crate::net::identity::node_of(&key) {
                anyhow::bail!("a member's hello names another node id");
            }
            if h.port != 0 {
                let at = std::net::SocketAddr::new(from.ip(), h.port);
                state.membership.heard(&key, &[at]);
                state.membership.told(&key, &h.vpn, h.port);
            }
            state.membership.told_direct(&key, &h.direct);
            state.peers.heard_from(&key);
            crate::remote::server::serve_peer(state, stream, h, key, arrival)
        }
        (_, ClientMsg::Request(_)) => Err(mismatch("request").into()),
        (_, ClientMsg::Control(_)) => Err(mismatch("control").into()),
        (_, ClientMsg::Peer(_)) => Err(mismatch("peer").into()),
        (_, ClientMsg::Admit(_)) => Err(mismatch("admit").into()),
        (_, ClientMsg::ScriptLookup { .. }) => Err(mismatch("script lookup").into()),
        (_, ClientMsg::ScriptStore { .. }) => Err(mismatch("script store").into()),
        // No first frame on any channel: not a channel mismatch.
        (_, other) => {
            let what = match other {
                ClientMsg::Stdout(_) => "stdout",
                ClientMsg::Stderr(_) => "stderr",
                ClientMsg::Exit { .. } => "exit",
                ClientMsg::Started { .. } => "started",
                ClientMsg::Run(_) => "run",
                ClientMsg::Stdin(_) => "stdin",
                _ => "unknown",
            };
            anyhow::bail!("unexpected first frame: {what}")
        }
    }
}

fn control(state: &State, mut stream: UnixStream, c: Control) -> anyhow::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let reply = match c {
        Control::Status => ControlReply::Status(Box::new(status(state))),
        Control::Stats => ControlReply::Stats(Box::new(state.stats_snapshot())),
        // The wrapper's liveness probe: answered on a fresh connection's own
        // thread, so a stuck handler elsewhere does not stop it.
        Control::Ping => ControlReply::Pong,
        // `mmrc clean` emptied stores behind our back: rebuild their indexes (and run a
        // pass each) before answering.
        Control::Recount => {
            for s in state.stores.open_stores() {
                state.stores.recount(&s);
            }
            ControlReply::Done
        }
        Control::Reload => match reload_later(state) {
            Err(e) => ControlReply::Reloaded(Some(e.to_string())),
            Ok(later) if later.is_empty() => ControlReply::Reloaded(None),
            Ok(later) => ControlReply::ReloadedLater(later.into_iter().map(String::from).collect()),
        },
        // Farm requests may wait on a peer (a doctor run there): no write timeout meanwhile
        // matters, the reply is written once.
        Control::Farm(fc) => ControlReply::Farm(crate::farm::serve::control(state, fc)),
        Control::Placement(pc) => {
            ControlReply::Placement(crate::placement::control::control(state, pc))
        }
        Control::Machines => ControlReply::Machines(machines(state)),
        Control::Room(wish) => ControlReply::Room(crate::offload::room(state, &wish)),
        Control::Unroom(machine) => {
            state.offloaded.give_back(&machine);
            ControlReply::Done
        }
        Control::Shutdown => {
            write_frame(&mut stream, &ServerMsg::Control(ControlReply::Done))?;
            shutdown(state);
            return Ok(());
        }
    };
    write_frame(&mut stream, &ServerMsg::Control(reply))?;
    Ok(())
}

/// The members of the farm whose platform is known, for where a cargo command runs.
fn machines(state: &State) -> Vec<crate::platforms::Machine> {
    let mut all: Vec<_> = (state.peers.sessions().iter())
        .map(|h| {
            let w = h.welcome();
            let load = h.load().map(|(l, _)| l).unwrap_or_default();
            crate::platforms::Machine {
                name: h.host().to_string(),
                host: w.host_triple,
                runs: w.runs,
                takes: w.takes_commands && !load.pin_needed,
                coming: None,
                queued: load.queued,
                slots: load.slots_total,
            }
        })
        .collect();
    for m in state.peers.away() {
        if !all.iter().any(|a| a.name == m.name) {
            all.push(m);
        }
    }
    all
}

/// The daemon as `mmrc status` shows it.
pub fn status(state: &State) -> Status {
    let swap = crate::daemon::memory::inputs().ok();
    let flights = state
        .flights
        .list()
        .into_iter()
        .map(|(k, n)| FlightStatus {
            key: hex(&k),
            followers: u32::try_from(n).unwrap_or(u32::MAX),
        })
        .collect();
    // The running totals: walking a full store would take seconds.
    let stores: Vec<StoreStatus> = state
        .stores
        .open_stores()
        .iter()
        .map(|s| StoreStatus {
            root: s.root().to_path_buf(),
            bytes: s.bytes(),
            cap: s.cap_bytes(),
        })
        .collect();
    let store_bytes = stores.iter().map(|s| s.bytes).sum();
    let (slots_total, slots_in_use) = state.slots_summary();
    let started_by = state
        .started_by
        .get()
        .copied()
        .unwrap_or(StartedBy::InProcess);
    let getenv = |k: &str| std::env::var_os(k);
    // A daemon inside another program (tests) runs no binary of its own to drift from, and
    // never reads that program's user's cargo config (as handle.rs does).
    let configured = (started_by != StartedBy::InProcess)
        .then(|| crate::cargo_config::configured_wrapper(&crate::cargo_config::cargo_home(&getenv)))
        .flatten();
    let exe = crate::service::daemon_exe().ok();
    Status {
        pid: std::process::id(),
        build: crate::build().to_string(),
        protocol: PROTOCOL_VERSION,
        // Only `server::run` sets it; a daemon without it runs inside another program.
        started_by,
        config_file: state.paths.config_file.clone(),
        config_error: state
            .config_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(ConfigError::to_string),
        slots_total,
        slots_in_use,
        waiting: u32::try_from(state.admission.waiting()).unwrap_or(u32::MAX),
        flights,
        store_bytes,
        stores,
        pool_bytes: pool_bytes(&state.cfg()),
        peers: state.peers.status(),
        queue: state.queue_status(),
        slots_follow_rustc: crate::daemon::procwatch::ProcWatch::global().running(),
        jobserver_off: state
            .jobserver_off
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone(),
        liveness_off: state.liveness.unavailable(),
        swap_used: swap.map_or(0, |i| i.swap_used),
        swap_total: swap.map_or(0, |i| i.swap_total),
        wrapper_drift: exe.and_then(|e| wrapper_drift(configured.as_deref(), &e)),
        started_by_service: by_service(started_by, getenv("XPC_SERVICE_NAME").as_deref()),
        maintenance: state.maintenance_events(),
        plain_copy_mounts: state.stores.plain_copy_mounts(),
        last_unknown_flag: state
            .last_unknown_flag
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone(),
        bound_crates: state
            .bound_crates
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone(),
        build_scripts: crate::daemon::scripts::counts(&state.stats),
        shared_targets: state.target_users.shared(&state.cfg().pool_root_dir()),
        slots_stopped: state.slots_stopped(),
        slots_outside: state.slots_outside(),
        builds: builds(state.conns.board(), std::time::Instant::now(), &|pid| {
            state.farm.progress.shown(pid)
        }),
        storage: storage(state, store_bytes),
        placement: placement(state),
        farm_problems: farm_problems(state),
        farm_notes: crate::farm::nearby::notes(state),
        vpns: (state.vpn.on().iter())
            .map(crate::farm::vpn::On::text)
            .collect(),
        rules: state.placement.report(state),
        estimates: state.tuning.report(),
        // After `storage`, which samples today's.
        days: state.daily.days(),
    }
}

/// What keeps this machine out of its farm ([`Status::farm_problems`]; also on its own row of
/// the farm view).
pub(crate) fn farm_problems(state: &State) -> Vec<crate::farm::Problem> {
    let mut out = Vec::new();
    if let Some(e) = state
        .farm_listen_error
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
    {
        out.push(crate::farm::Problem {
            code: "farm_port".into(),
            text: format!(
                "the farm port cannot be opened ({e}): no other machine can reach this one"
            ),
            fix: "set farm_port to a free port".into(),
        });
    }
    if let Some(why) = state.membership.unsaved() {
        out.push(crate::farm::Problem {
            code: "farm_unreadable".into(),
            text: format!("{why}: this machine is alone, under a key made for this run"),
            fix: "make it readable, then restart the daemon".into(),
        });
    }
    if let Some(farm) = state.membership.copied_from() {
        out.push(crate::farm::Problem {
            code: "farm_copied".into(),
            text: "this machine's state dir was copied from another machine: it has its own \
                   identity now, and is in no farm with others"
                .into(),
            fix: format!(
                "`mmrc farm invite` on that machine, then `mmrc farm join <code>` here. To stay \
                 alone, delete {}",
                farm.display()
            ),
        });
    }
    out
}

/// The config's placement for `status`, `None` for the defaults; `send_to` names that match no
/// member (by name, the name it reports, or its labels) are named.
fn placement(state: &State) -> Option<String> {
    let cfg = state.cfg();
    let (rules, _) = crate::placement::Rules::for_request(cfg.local_compiles(), cfg.send_to(), &[]);
    let line = rules.describe()?;
    let known: Vec<Vec<String>> = (state.membership.peers().iter())
        .map(|p| {
            let mut names = vec![p.host.clone()];
            names.extend(state.farm.peer_names(&p.host));
            names
        })
        .collect();
    let unknown = rules.unknown(&known);
    Some(if unknown.is_empty() {
        line
    } else {
        let names: Vec<String> = unknown.iter().map(|n| format!("{n:?}")).collect();
        format!("{line}; send_to names no peer {}", names.join(", "))
    })
}

/// Pool roots being measured ([`measure_pools`]): one walk per root at a time.
static MEASURING: Mutex<std::collections::BTreeSet<std::path::PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());

/// The bytes the pools take, as last measured: `status` never walks the
/// slots' target dirs (millions of files, longer than the CLI waits, one walk per caller).
/// `None` until known: this starts the measurement in the background.
fn pool_bytes(cfg: &std::sync::Arc<Config>) -> Option<u64> {
    let known = crate::pool::cached_pool_bytes(cfg);
    if known.is_none() {
        measure_pools(cfg.clone());
    }
    known
}

/// Measure the pools of `cfg` on a thread of its own, unless that is under way already for
/// its pool root (single-flight), so the next [`pool_bytes`] knows. The daemon starts one at
/// once; its eviction passes keep the figure current after that.
pub fn measure_pools(cfg: std::sync::Arc<Config>) {
    let root = cfg.pool_root_dir();
    let lock = || MEASURING.lock().unwrap_or_else(|p| p.into_inner());
    if !lock().insert(root.clone()) {
        return;
    }
    let done = root.clone();
    let spawned = std::thread::Builder::new()
        .name("mmrc-pool-size".into())
        .spawn(move || {
            crate::pool::pool_bytes(&cfg);
            lock().remove(&done);
        });
    if let Err(e) = spawned {
        lock().remove(&root);
        tracing::warn!("measuring the target-dir pools: {e}");
    }
}

/// The storage line's facts: `cache_bytes` in the open stores, the default store's
/// budget (sized from its volume unless `cache_size_gb` is set) and free space, the week's
/// tidying.
fn storage(state: &State, cache_bytes: u64) -> StorageStatus {
    let root = &state.opts.store_root;
    let hung = state.stores.drive_hung();
    let missing = hung.is_some() || state.stores.storage_missing().is_some();
    // The store may not exist yet: its nearest existing ancestor's volume (none while the
    // storage folder is missing: that would be another drive's).
    let free = if missing {
        None
    } else {
        let at = root.ancestors().find(|a| a.exists()).unwrap_or(root);
        state
            .opts
            .hooks
            .free_bytes(at)
            .unwrap_or_else(|| crate::store::free_bytes(at))
    };
    let week = state.janitor.week();
    let sealing = state.stores.sealing();
    let open = state.stores.open_stores();
    StorageStatus {
        cache_bytes,
        cache_counting: open.iter().any(|s| !s.indexed()),
        cache_budget: state.stores.room(),
        auto: state.cfg().cache_size_auto() && state.opts.hooks.cap_bytes().is_none(),
        free_bytes: free,
        week_bytes: week.bytes,
        week_dirs: week.dirs,
        week_units: week.units,
        tidy: state.janitor.tidy_on(),
        short_passes: state.janitor.low_streak(),
        drive_low: (state.admission.lowest_drive()).map(|l| crate::daemon::room::said(&l)),
        folder: state.opts.storage.clone(),
        folder_missing: missing,
        drive_hung_secs: hung.map(|t| t.as_secs()),
        copied_week_bytes: {
            state.sample_daily(&state.stats_snapshot());
            state
                .daily
                .week(crate::daemon::daily::local_day_now())
                .copied_bytes
        },
        encrypt: sealing.on(),
        converting: (open.iter()).any(|s| s.converting() && (sealing.on() || s.holds_sealed())),
        key_problem: (sealing.on() || open.iter().any(|s| s.holds_sealed()))
            .then(|| sealing.problem())
            .flatten(),
        usage: state
            .janitor
            .folder_usage()
            .map(|u| crate::protocol::FolderUsage {
                store: state.stores.folder_store_bytes(),
                ..u
            }),
    }
}

/// `"<configured> vs <exe>"` if cargo's configured wrapper is not `exe` (both canonicalized
/// where they exist: a bare `mmrc` resolves through each agent's PATH, so it is drift too).
/// `None` without a configured wrapper.
fn wrapper_drift(configured: Option<&std::path::Path>, exe: &std::path::Path) -> Option<String> {
    drift_paths(configured, exe).map(|(c, e)| format!("{} vs {}", c.display(), e.display()))
}

/// [`wrapper_drift`]'s two paths, canonicalized.
fn drift_paths(
    configured: Option<&std::path::Path>,
    exe: &std::path::Path,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let canon = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (c, e) = (canon(configured?), canon(exe));
    (c != e).then_some((c, e))
}

/// The keys whose change from `old` to `new` a reload can't apply: read only at daemon start
/// (documented so in [`Config`]).
fn restart_only_changes(old: &Config, new: &Config) -> Vec<&'static str> {
    [
        ("farm_port", old.farm_port != new.farm_port),
        ("storage", old.storage != new.storage),
        (
            "hash_cache_entries",
            old.hash_cache_entries != new.hash_cache_entries,
        ),
        (
            "jobserver_epoch_minutes",
            old.jobserver_epoch_minutes != new.jobserver_epoch_minutes,
        ),
    ]
    .into_iter()
    .filter_map(|(k, changed)| changed.then_some(k))
    .collect()
}

/// `new` as put in force by a reload over `old`: the keys of [`restart_only_changes`] keep
/// `old`'s values, the ones the daemon runs with, so a later reload still names a change
/// until the restart.
fn in_force(old: &Config, new: Config) -> Config {
    Config {
        farm_port: old.farm_port,
        storage: old.storage.clone(),
        hash_cache_entries: old.hash_cache_entries,
        jobserver_epoch_minutes: old.jobserver_epoch_minutes,
        ..new
    }
}

/// The board's requests as builds (a cargo and its target dir), for `status` at `now`
/// (status's concern, kept out of the connection module); `progress`: how far a cargo's build
/// is, by its pid.
fn builds(
    board: Vec<crate::daemon::conn::BoardEntry>,
    now: std::time::Instant,
    progress: &dyn Fn(u32) -> Option<crate::farm::progress::Shown>,
) -> Vec<crate::protocol::BuildStatus> {
    let mut by: std::collections::HashMap<(u32, std::path::PathBuf), crate::protocol::BuildStatus> =
        std::collections::HashMap::new();
    for (id, wait) in board {
        let b = by
            .entry((id.cargo_pid, id.target_dir.clone()))
            .or_insert_with(|| crate::protocol::BuildStatus {
                dir: id.dir.clone(),
                target_dir: id.target_dir.clone(),
                ..Default::default()
            });
        let Some((wait, since)) = wait else {
            b.running.push(id.krate);
            continue;
        };
        let waited =
            u32::try_from(now.saturating_duration_since(since).as_secs()).unwrap_or(u32::MAX);
        b.oldest_wait_secs = b.oldest_wait_secs.max(waited);
        match wait() {
            Some(crate::notice::WaitState::Following { leader_dir, .. }) => {
                b.following.push((id.krate, leader_dir))
            }
            Some(crate::notice::WaitState::Remote { peer, .. }) => b.remote.push((id.krate, peer)),
            Some(
                crate::notice::WaitState::RuleWait { machines, .. }
                | crate::notice::WaitState::PeerWait { peers: machines },
            ) => b.waiting.push((id.krate, machines)),
            // Queued, held back by memory, or (lock busy) not known this instant.
            _ => {
                if let Some(k) = id.kept {
                    b.kept.push((id.krate.clone(), k.detail));
                }
                b.queued.push(id.krate)
            }
        }
    }
    let mut v: Vec<_> = by
        .into_iter()
        .map(|((pid, _), mut b)| {
            if let Some(p) = progress(pid) {
                let active = b.running.len()
                    + b.queued.len()
                    + b.following.len()
                    + b.remote.len()
                    + b.waiting.len();
                b.done = (p.seen).saturating_sub(u32::try_from(active).unwrap_or(u32::MAX));
                b.percent = p.percent;
                b.elapsed_ms = p.elapsed_ms;
                b.command = p.command;
            }
            b
        })
        .collect();
    for b in &mut v {
        b.running.sort();
        b.queued.sort();
        b.kept.sort();
        b.following.sort();
        b.remote.sort();
        b.waiting.sort();
    }
    v.sort_by(|a, b| (&a.dir, &a.target_dir).cmp(&(&b.dir, &b.target_dir)));
    v
}

/// Cargo's configured rustc-wrapper (in the `CARGO_HOME` that `getenv` names: a request's
/// own environment) and this daemon's binary, if they differ: what a `WrapperDrift` notice
/// says. Asked on every request, so the answer is kept while cargo's config file is
/// unchanged (its path, and the file's identity, size and mtime).
pub(crate) fn this_wrapper_drift(
    getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    use crate::sys::fs::MetadataExt;
    type Drift = Option<(std::path::PathBuf, std::path::PathBuf)>;
    type Stamp = (std::path::PathBuf, Option<(u64, u64, u64, i64, i64)>);
    static MEMO: Mutex<Option<(Stamp, Drift)>> = Mutex::new(None);
    let file = crate::cargo_config::config_path(&crate::cargo_config::cargo_home(getenv));
    let meta = std::fs::metadata(&file).ok().and_then(|m| {
        let st = crate::sys::fs::stat_of(&file, &m).ok()?;
        Some((st.dev, st.ino, m.size(), m.mtime(), m.mtime_nsec()))
    });
    let stamp = (file, meta);
    let mut memo = MEMO.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((s, drift)) = memo.as_ref()
        && *s == stamp
    {
        return drift.clone();
    }
    let configured = crate::cargo_config::configured_wrapper(
        stamp.0.parent().unwrap_or(std::path::Path::new("/")),
    );
    let drift = drift_paths(configured.as_deref(), &crate::service::daemon_exe().ok()?);
    *memo = Some((stamp, drift.clone()));
    drift
}

/// Whether a daemon started `by` was started by its service: launchd's job (not the on-demand
/// one a wrapper asked for, told apart by launchd's `XPC_SERVICE_NAME`), or systemd's socket
/// unit.
fn by_service(by: StartedBy, xpc_service_name: Option<&std::ffi::OsStr>) -> bool {
    match by {
        StartedBy::Launchd => xpc_service_name
            .is_none_or(|n| !n.to_str().is_some_and(crate::service::is_ondemand_label)),
        StartedBy::Systemd | StartedBy::TaskScheduler => true,
        StartedBy::Autostart | StartedBy::Foreground | StartedBy::InProcess => false,
    }
}

/// How often the daemon looks for edits to its config file ([`reload_if_edited`]).
pub const CONFIG_EVERY: Duration = Duration::from_secs(2);

/// The config file's [`crate::daemon::ingest::FileStamp`]: any edit changes it.
pub fn config_stamp(file: &std::path::Path) -> crate::daemon::ingest::FileStamp {
    let mut stamps = crate::daemon::ingest::fingerprint(&[file.to_path_buf()]);
    stamps.pop().and_then(|(_, s)| s)
}

/// [`reload`] when the config file is there and changed since it was last read: an edit is
/// put in force without a reload being asked for. Returns whether it reloaded.
pub fn reload_if_edited(state: &State) -> bool {
    let now = config_stamp(&state.paths.config_file);
    let read = *state.config_read.lock().unwrap_or_else(|p| p.into_inner());
    if now.is_none() || now == read {
        return false;
    }
    reload(state);
    true
}

/// Re-read the config file and put it in force (`Control::Reload`, SIGHUP, `mmrc setup`, an
/// edit to it: [`reload_if_edited`]): its
/// limits, peers, stores (`[[store]]` included) and log level follow. The keys read only at
/// daemon start ([`restart_only_changes`]) do not: a change to one is logged as taking effect
/// at the next restart. If the file can't be used, the config in force stays, the error is
/// recorded for `status`, and returned.
pub fn reload(state: &State) -> Option<ConfigError> {
    reload_later(state).err()
}

/// [`reload`], returning the keys changed that take effect only at the next restart
/// ([`restart_only_changes`]; what `mmrc setup` says).
fn reload_later(state: &State) -> Result<Vec<&'static str>, ConfigError> {
    // One reload at a time, so an error never pairs with a config another reload put in.
    static RELOADING: Mutex<()> = Mutex::new(());
    let _one = RELOADING.lock().unwrap_or_else(|p| p.into_inner());
    *state.config_read.lock().unwrap_or_else(|p| p.into_inner()) =
        config_stamp(&state.paths.config_file);
    match Config::load_and_keep(&state.paths) {
        Ok(cfg) => {
            let old = state.cfg();
            let later = restart_only_changes(&old, &cfg);
            let cfg = in_force(&old, cfg);
            if !later.is_empty() {
                tracing::warn!(
                    "config: {} take effect at the next daemon restart",
                    later.join(", ")
                );
            }
            crate::log::set_daemon_level(cfg.log_level());
            state.set_config(cfg.clone(), None);
            state.apply_limits(&cfg);
            let _ = crate::wrapper::fallback::write_cap(&state.paths.dir, cfg.cores());
            crate::notice::set_marker(&state.paths.dir, cfg.notices_on());
            state.peers.reload(&cfg);
            tracing::info!("config reloaded from {}", state.paths.config_file.display());
            Ok(later)
        }
        Err(e) => {
            tracing::error!("config: {e} (using last good config)");
            state.set_config((*state.cfg()).clone(), Some(e.clone()));
            Err(e)
        }
    }
}

fn shutdown(state: &State) {
    // A daemon handing over tells its successor to stop as well (or hands over to none).
    state.handoff.stop();
    if state.opts.exit_on_shutdown {
        // We hold the daemon lock, so the socket is ours.
        let _ = std::fs::remove_file(&state.paths.socket);
        std::process::exit(0);
    }
    // The running `serve` ends (without a drain: `mmrc shutdown` means now).
    state.end(End::Shutdown);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A refusal says whose program it was: another machine's daemon, or one here.
    #[test]
    fn a_refusal_says_who_was_refused() {
        assert_eq!(refused_who(Some("box"), Some(7)), "the daemon of box");
        assert_eq!(refused_who(None, Some(7)), "a client (pid 7)");
        assert_eq!(refused_who(None, None), "a client");
    }

    /// The keys a reload can't apply are named when they change, and only then.
    #[test]
    fn restart_only_keys_named_when_changed() {
        let old = Config::default();
        assert!(restart_only_changes(&old, &old).is_empty());
        let new = Config {
            hash_cache_entries: Some(5),
            jobserver_epoch_minutes: Some(1),
            log: Some("debug".into()),
            cores: Some(3),
            ..Config::default()
        };
        assert_eq!(
            restart_only_changes(&old, &new),
            ["hash_cache_entries", "jobserver_epoch_minutes"]
        );
        // Put in force, they keep the values the daemon started with: still named next time.
        let put = in_force(&old, new.clone());
        assert_eq!(put.cores, Some(3));
        assert_eq!(put.hash_cache_entries, None);
        assert_eq!(
            restart_only_changes(&put, &new),
            ["hash_cache_entries", "jobserver_epoch_minutes"]
        );
    }

    /// A build has its cargo's command and how far that is; the units still on the board are
    /// not done yet. A cargo no progress is known of has none.
    #[test]
    fn builds_say_how_far_they_are() {
        let now = std::time::Instant::now();
        let on = |cargo_pid: u32, krate: &str| {
            let id = crate::daemon::conn::BoardId {
                cargo_pid,
                dir: format!("/w/{cargo_pid}").into(),
                target_dir: format!("/w/{cargo_pid}/target").into(),
                krate: krate.into(),
                target: None,
                wrapper_pid: 0,
                since: now,
                kept: None,
            };
            (id, None)
        };
        let progress = |pid: u32| {
            (pid == 1).then(|| crate::farm::progress::Shown {
                command: "test -p core".into(),
                targets: Vec::new(),
                seen: 12,
                percent: Some(40),
                elapsed_ms: 9000,
            })
        };
        let b = builds(vec![on(1, "a"), on(1, "b"), on(2, "c")], now, &progress);
        assert_eq!(b.len(), 2);
        assert_eq!(
            (b[0].command.as_str(), b[0].done, b[0].percent),
            ("test -p core", 10, Some(40))
        );
        assert_eq!(b[0].elapsed_ms, 9000);
        assert_eq!(
            (b[1].command.as_str(), b[1].done, b[1].percent),
            ("", 0, None)
        );
    }

    use crate::config::Paths;
    /// `status` reports the pools' size as measured, never walking them on
    /// its own thread: `None` at first, while one measurement runs in the background, then
    /// the figure.
    #[test]
    fn status_pool_size_measured_in_background() {
        let td = tempfile::tempdir().unwrap();
        let pools = td.path().join("pools");
        let slot = pools.join("0123456789abcdef/slot-0/debug");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join("blob"), [0u8; 4096]).unwrap();
        let cfg = std::sync::Arc::new(Config {
            pool_root: Some(pools.clone()),
            ..Config::default()
        });
        // Unknown for this new root: the answer does not wait for a walk.
        assert_eq!(pool_bytes(&cfg), None, "walked on the status thread");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let got = loop {
            if let Some(n) = pool_bytes(&cfg) {
                break n;
            }
            assert!(std::time::Instant::now() < deadline, "never measured");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(got >= 4096, "{got}");
    }

    #[test]
    fn wrapper_drift_compares_canonical_paths() {
        let td = tempfile::tempdir().unwrap();
        let exe = td.path().join("bin/mmrc");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        let link = td.path().join("link");
        crate::sys::fs::symlink(&exe, &link).unwrap();
        let canon = exe.canonicalize().unwrap();
        assert_eq!(wrapper_drift(None, &exe), None);
        assert_eq!(wrapper_drift(Some(&link), &exe), None);
        assert_eq!(
            wrapper_drift(Some(std::path::Path::new("/tmp/x/mmrc")), &exe),
            Some(format!("/tmp/x/mmrc vs {}", canon.display()))
        );
        assert_eq!(
            wrapper_drift(Some(std::path::Path::new("mmrc")), &exe),
            Some(format!("mmrc vs {}", canon.display()))
        );
    }

    #[test]
    fn started_by_service_only_for_the_service() {
        use std::ffi::OsStr;
        let service = OsStr::new(crate::service::LAUNCHD_LABEL);
        assert!(by_service(StartedBy::Launchd, Some(service)));
        assert!(by_service(StartedBy::Launchd, None));
        let per_socket = crate::service::ondemand_label(std::path::Path::new("/x/d.sock"));
        assert!(!by_service(
            StartedBy::Launchd,
            Some(OsStr::new(&per_socket))
        ));
        assert!(by_service(StartedBy::Systemd, None));
        for by in [
            StartedBy::Autostart,
            StartedBy::Foreground,
            StartedBy::InProcess,
        ] {
            assert!(!by_service(by, Some(service)), "{by:?}");
        }
    }
    /// An edit to the config file is put in force by the next look at it, once; a file not
    /// edited since it was read is not read again.
    #[test]
    fn config_edit_reloads_once() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("config.toml"),
        };
        let pools = td.path().join("pools");
        let text = |log: &str| format!("log = {log:?}\npool_root = {:?}\n", pools);
        std::fs::write(&paths.config_file, text("info")).unwrap();
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        assert!(!reload_if_edited(&st), "read as the daemon started");
        std::fs::write(&paths.config_file, text("info,mmrc=debug")).unwrap();
        assert!(reload_if_edited(&st));
        assert_eq!(st.cfg().log_level(), Some("info,mmrc=debug"));
        assert!(!reload_if_edited(&st));
        crate::log::set_daemon_level(None);
    }

    /// Status carries the maintenance events, plain-copy mounts and the last unknown flag.
    #[test]
    fn status_reports_events() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let other =
            crate::farm::membership::Membership::open(&td.path().join("other"), Some("peer"))
                .unwrap();
        st.membership
            .add(crate::farm::members::Body::Member {
                key: other.key(),
                role: crate::farm::members::Role::Worker,
                how: crate::farm::members::How::Code,
            })
            .unwrap();
        other
            .adopt(st.membership.records(), st.membership.secret())
            .unwrap();
        st.membership.merge(&other.records().records);
        st.maintenance_event("reclaimed /t/x");
        *st.last_unknown_flag.lock().unwrap() = Some("--new-flag".into());
        let s = status(&st);
        assert_eq!(s.maintenance.len(), 1);
        assert_eq!(s.maintenance[0].what, "reclaimed /t/x");
        assert!(s.maintenance[0].unix_ms > 0);
        assert_eq!(s.last_unknown_flag.as_deref(), Some("--new-flag"));
        assert!(s.plain_copy_mounts.is_empty());
    }

    use crate::daemon::server::Options;
    use crate::protocol::{HelloReply, Request, client_hello};
    use crate::remote::proto::{PeerHello, Purpose};

    /// What `handle_connection` makes of a hello on `channel` followed by `first`.
    fn first_frame_after(channel: Channel, first: ClientMsg) -> anyhow::Result<()> {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let (mut c, d) = UnixStream::pair().unwrap();
        let client = std::thread::spawn(move || {
            assert_eq!(client_hello(&mut c, channel).unwrap(), HelloReply::Accept);
            write_frame(&mut c, &first).unwrap();
            // Nothing comes back: the connection is closed unanswered.
            assert!(read_frame::<_, ServerMsg>(&mut c).is_err());
        });
        let res = handle_connection(&st, d);
        client.join().unwrap();
        assert_eq!(st.stats.requests.load(Ordering::Relaxed), 0);
        res
    }

    fn mismatch(res: anyhow::Result<()>) -> ChannelMismatch {
        *res.unwrap_err().downcast_ref::<ChannelMismatch>().unwrap()
    }

    /// The hello's channel decides which first frames are served: a local hello can't open a
    /// peer session.
    #[test]
    fn first_frame_must_match_hello_channel() {
        let peer = ClientMsg::Peer(PeerHello {
            metered: false,
            vpn: Default::default(),
            direct: Default::default(),
            version: env!("CARGO_PKG_VERSION").into(),
            node: [1; 16],
            purpose: Purpose::Control,
            port: 0,
        });
        assert_eq!(
            mismatch(first_frame_after(Channel::Local, peer)),
            ChannelMismatch {
                hello: Channel::Local,
                frame: "peer"
            }
        );
    }

    /// A peer hello on the local socket is no member's: the connection is closed before any
    /// frame is read, and nothing is served.
    #[test]
    fn local_peer_channel_is_closed() {
        let td = tempfile::tempdir().unwrap();
        let paths = Paths {
            dir: td.path().join("state"),
            socket: td.path().join("state/d.sock"),
            config_file: td.path().join("none.toml"),
        };
        let st = State::new(&paths, Config::default(), Options::for_paths(&paths));
        let (mut c, d) = UnixStream::pair().unwrap();
        let client = std::thread::spawn(move || {
            assert_eq!(
                client_hello(&mut c, Channel::Peer).unwrap(),
                HelloReply::Accept
            );
            let request = ClientMsg::Request(Request {
                tools: vec!["rustc".into()],
                args: vec!["-vV".into()],
                cwd: "/".into(),
                env: Vec::new(),
                cargo_pid: 0,
            });
            let _ = write_frame(&mut c, &request);
            assert!(read_frame::<_, ServerMsg>(&mut c).is_err());
        });
        handle_connection(&st, d).unwrap();
        client.join().unwrap();
        assert_eq!(st.stats.requests.load(Ordering::Relaxed), 0);
    }

    /// A first frame that is no first frame on any channel (output, an exit) is
    /// refused as such, not reported as a channel mismatch.
    #[test]
    fn frame_that_opens_no_channel_is_not_a_mismatch() {
        for (channel, first, what) in [
            (Channel::Local, ClientMsg::Stdout(b"x".to_vec()), "stdout"),
            (
                Channel::Local,
                ClientMsg::Exit {
                    code: 0,
                    max_rss: 0,
                },
                "exit",
            ),
        ] {
            let e = first_frame_after(channel, first).unwrap_err();
            assert!(e.downcast_ref::<ChannelMismatch>().is_none(), "{e}");
            assert!(e.to_string().contains(what), "{e}");
        }
    }
}
