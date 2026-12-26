//! Agent feedback: what a blocked build says on
//! stderr while it waits, and how often.
//!
//! The daemon tracks each blocked request's [`WaitState`] and pushes [`Notice`]s on the
//! request's own connection ([`crate::protocol::ServerMsg::Notice`]); the wrapper prints each as
//! one stderr line ([`render`]). The wrapper's own waits (a restarting daemon, unmanaged mode)
//! and `mmrc cargo`'s (fetch, the package cache) render through the same table. Notices are
//! never stored and never change a compile's output or exit code.
//!
//! Every line starts `mmrc: <crate>: `, carries its state's progress fact (queue position
//! and ETA, leader CPU seconds, bytes from the peer, memory needed and free, seconds waited,
//! free disk) and ends with what to do. No line says "ask the user": each says what mmrc
//! does, or "nothing".

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// First notice after a request has been blocked this long.
pub const FIRST: Duration = Duration::from_secs(5);
/// Then at most one per this long, per build and kind of wait ([`WaitState::kind`]).
pub const EVERY: Duration = Duration::from_secs(30);
/// `MMRC_NOTICES=0` turns notices off for a process (and the wrappers it starts).
pub const ENV: &str = "MMRC_NOTICES";
/// A string field longer than this is shortened (from the front: a path's tail says the most)
/// before it travels, so a notice frame stays far below what the heartbeat timer may send
/// without blocking.
pub const MAX_FIELD: usize = 400;

/// What a blocked request waits on, with its progress fact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitState {
    /// An identical compile is in flight: this request takes its result.
    Following {
        /// The leader's checkout (or target dir).
        leader_dir: PathBuf,
        /// The peer it runs on, if not this machine.
        leader_peer: Option<String>,
        /// CPU seconds its rustc has used so far (a local leader's only: a remote leader's
        /// rustc isn't sampled here, and the line doesn't show it).
        leader_cpu_secs: u32,
        /// How long the leader has made no progress, once that is worth saying.
        no_progress_secs: Option<u32>,
        /// With `no_progress_secs`: in how long the leader is demoted, unless it moves first,
        /// and one of the waiting builds takes the compile over (`leader_stall` for unmoved
        /// CPU, `stopped_for` for a stopped rustc). `None`: it is not demoted, its unit's
        /// compiles having stalled the same way before.
        demoted_in_secs: Option<u32>,
    },
    /// Queued for a compile slot (the `Ticket::position`).
    Queued {
        /// It is `position`-th of `of` to be admitted.
        position: u32,
        of: u32,
        /// Seconds until admission, once compiles were timed.
        eta_secs: Option<u32>,
        /// Slots busy and in all, builds running.
        busy: u32,
        total: u32,
        builds: u32,
    },
    /// The head of the queue, held back by the memory gate (the `WaitOn::Memory`).
    Memory { need_mb: u32, headroom_mb: u32 },
    /// A dependency fetch or the package cache (`mmrc cargo`).
    Fetching { step: String },
    /// Compiling on a peer.
    Remote { peer: String, bytes_received: u64 },
    /// A peer could not take it: built here.
    PeerFallback { peer: String, reason: String },
    /// The wrapper is reconnecting to a restarting daemon.
    Restarting { waited_secs: u32 },
    /// The wrapper runs work outside the daemon's admission, through the fallback cap.
    Unmanaged { reason: String, cap: u32 },
    /// The store's disk is low: nothing new is cached while the janitor reclaims space.
    DiskLow { free_mb: u64, reclaimed_dirs: u32 },
    /// cargo's `build.rustc-wrapper` is not the daemon's binary.
    WrapperDrift {
        configured: PathBuf,
        daemon: PathBuf,
    },
    /// `mmrc cargo` waits for one of its checkout's `busy` pooled target dirs.
    TargetDir { busy: u32 },
    /// An identical compile runs on peer `peer`, which owns the unit: this request
    /// takes its result, or compiles here if it has none.
    PeerFlight { peer: String },
    /// The configured storage folder `dir` is missing (its drive unplugged), or its drive has not
    /// answered for `hung_secs`: compiles run uncached until it is back. Said once per build.
    StorageMissing {
        dir: PathBuf,
        hung_secs: Option<u64>,
    },
    /// Restores into target dirs on `mount` copied `copied_week_bytes` this week instead of
    /// cloning (no store on that drive). Said once per build.
    CrossDrive {
        mount: PathBuf,
        copied_week_bytes: u64,
    },
    /// Placement keeps it off this machine (`local_compiles`): it waits for one of `peers`
    /// to have room.
    PeerWait { peers: String },
    /// This build's placement, said once per build: a `send_to` name that is no peer, a bad
    /// `MMRC_LOCAL_COMPILES`, or no chosen peer can take its compiles.
    Placement { text: String },
    /// A placement rule (`mmrc send`) keeps it off this machine: it waits for `machines`,
    /// held up as `why` says (empty: they are busy).
    RuleWait { machines: String, why: String },
    /// The daemon this one took over from still runs an identical compile: this request takes
    /// its result, or compiles here if it has none.
    Predecessor,
    /// The drive it writes to is nearly full: no more than the `running` compiles go on there at
    /// once while mmrc frees space (the `WaitOn::Drive`).
    DriveFull { free_mb: u32, running: u32 },
}

/// One notice: the crate, how long it has waited, on what; `closing` once the wait is over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub krate: String,
    pub waited_secs: u32,
    pub state: WaitState,
    pub closing: bool,
}

impl WaitState {
    /// A wait that ends (a closing line follows it), not something said once: low disk,
    /// wrapper drift, a peer that could not take a unit (the build goes on here).
    pub fn is_wait(&self) -> bool {
        !matches!(
            self,
            WaitState::DiskLow { .. }
                | WaitState::WrapperDrift { .. }
                | WaitState::PeerFallback { .. }
                | WaitState::StorageMissing { .. }
                | WaitState::CrossDrive { .. }
                | WaitState::Placement { .. }
        )
    }

    /// The kind of wait: one build speaks of each at most once per [`EVERY`], however many of
    /// its units wait. Queued and held back by memory or a full drive are one: for a slot.
    pub fn kind(&self) -> &'static str {
        match self {
            WaitState::Queued { .. } | WaitState::Memory { .. } | WaitState::DriveFull { .. } => {
                "slot"
            }
            WaitState::Following { .. } | WaitState::PeerFlight { .. } | WaitState::Predecessor => {
                "identical"
            }
            WaitState::Remote { .. } => "remote",
            WaitState::PeerWait { .. } | WaitState::RuleWait { .. } => "peer",
            WaitState::Fetching { .. } => "fetch",
            WaitState::TargetDir { .. } => "target dir",
            WaitState::Restarting { .. } => "restart",
            WaitState::Unmanaged { .. }
            | WaitState::PeerFallback { .. }
            | WaitState::DiskLow { .. }
            | WaitState::WrapperDrift { .. }
            | WaitState::StorageMissing { .. }
            | WaitState::CrossDrive { .. }
            | WaitState::Placement { .. } => "told",
        }
    }

    /// Whether a line about this wait is true of a unit waiting on `o` too: the same kind, and
    /// the same leader or machine where the line names one.
    pub fn same_wait(&self, o: &WaitState) -> bool {
        use WaitState::{Following, PeerFlight, Remote};
        match (self, o) {
            (
                Following {
                    leader_dir: a,
                    leader_peer: p,
                    ..
                },
                Following {
                    leader_dir: b,
                    leader_peer: q,
                    ..
                },
            ) => (a, p) == (b, q),
            (Remote { peer: a, .. }, Remote { peer: b, .. })
            | (PeerFlight { peer: a }, PeerFlight { peer: b }) => a == b,
            (Following { .. } | PeerFlight { .. }, _) => false,
            _ => self.kind() == o.kind(),
        }
    }
}

/// How a notice names `krate` and the `others` of its build that wait on the same.
pub fn with_others(krate: &str, others: usize) -> String {
    match others {
        0 => krate.to_string(),
        n => format!("{krate} and {n} more"),
    }
}

/// The unit a notice that may name others too ([`with_others`]) was printed for: its closing
/// line is about that one alone.
pub fn own_unit(krate: &str) -> &str {
    krate.split(' ').next().unwrap_or(krate)
}

impl Notice {
    /// This notice with every string field at most [`MAX_FIELD`] bytes, and every path UTF-8
    /// (as shown): no other can be sent.
    pub fn bounded(mut self) -> Notice {
        let path = |p: &mut PathBuf| {
            let s = p.to_string_lossy();
            if s.len() > MAX_FIELD || p.to_str().is_none() {
                *p = PathBuf::from(tail(&s));
            }
        };
        let text = |t: &mut String| {
            if t.len() > MAX_FIELD {
                *t = tail(t);
            }
        };
        text(&mut self.krate);
        match &mut self.state {
            WaitState::Following {
                leader_dir,
                leader_peer,
                ..
            } => {
                path(leader_dir);
                if let Some(p) = leader_peer {
                    text(p);
                }
            }
            WaitState::Fetching { step } => text(step),
            WaitState::Remote { peer, .. } | WaitState::PeerFlight { peer } => text(peer),
            WaitState::PeerFallback { peer, reason } => {
                text(peer);
                text(reason);
            }
            WaitState::Unmanaged { reason, .. } => text(reason),
            WaitState::WrapperDrift { configured, daemon } => {
                path(configured);
                path(daemon);
            }
            WaitState::StorageMissing { dir, .. } => path(dir),
            WaitState::CrossDrive { mount, .. } => path(mount),
            WaitState::PeerWait { peers } => text(peers),
            WaitState::RuleWait { machines, why } => {
                text(machines);
                text(why);
            }
            WaitState::Placement { text: t } => text(t),
            WaitState::Queued { .. }
            | WaitState::Memory { .. }
            | WaitState::Restarting { .. }
            | WaitState::DiskLow { .. }
            | WaitState::TargetDir { .. }
            | WaitState::DriveFull { .. }
            | WaitState::Predecessor => {}
        }
        self
    }
}

/// `s`, or if longer than [`MAX_FIELD`] bytes its last bytes (on a char boundary) after `…`.
fn tail(s: &str) -> String {
    if s.len() <= MAX_FIELD {
        return s.to_string();
    }
    let keep = MAX_FIELD - '…'.len_utf8();
    let mut at = s.len() - keep;
    while !s.is_char_boundary(at) {
        at += 1;
    }
    format!("…{}", &s[at..])
}

/// `b` bytes: `512 B`, `1.5 KiB`, `3.0 MiB`, `1.2 GiB`.
fn bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut v = b as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

/// Why peer `peer` did not compile a unit (`reason`, a fallback reason's label): it could not
/// be used (`unavailable`, after `was` for a closing line); it compiled it, but its result was
/// not used (scan, env mismatch); or it was reached and its compile failed or was turned down
/// there (exit, changed, toolchain).
fn peer_failed(peer: &str, reason: &str, was: &str) -> String {
    let why = reason_words(reason);
    match reason {
        "connect" | "refuse" | "silence" | "transfer" => {
            format!("{peer} {was}unavailable ({why})")
        }
        "scan" | "env mismatch" => format!("{peer}'s result was not used ({why})"),
        _ => format!("{peer} could not compile it ({why})"),
    }
}

/// A fallback reason's label in plain words; an unknown label as it is.
pub fn reason_words(reason: &str) -> &str {
    match reason {
        "connect" => "could not connect",
        "refuse" => "it turned the job down",
        "silence" => "it stopped answering",
        "transfer" => "the transfer broke off",
        "scan" => "its output named a path on that machine",
        "env mismatch" => "it ran with other environment variables",
        "exit" => "the compile failed there",
        "changed" => "the sources changed during the job",
        "toolchain" => "its toolchain differs",
        other => other,
    }
}

/// `N build` or `N builds`.
fn builds(n: u32) -> String {
    format!("{n} build{}", if n == 1 { "" } else { "s" })
}

/// How a wait a notice was printed for ended: what its closing line says (a wait that did not
/// end as waited for never says it did).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// As waited for: a slot, the shared result, admitted (the state's own closing line).
    Done,
    /// `RunLocal`: rustc runs here now. A slot came free (as `Done`), or, after a remote
    /// compile, the peer did not finish it, or, after following, this build compiles the
    /// crate itself.
    RunsHere,
    /// The daemon restarted (handed the request back, or went away): it resubmits.
    Restarted,
    /// Queued past the daemon's safety net: it runs under the fallback cap.
    QueueTimeout,
    /// The daemon stopped answering this connection.
    Silent,
    /// Another give-up: it runs under the fallback cap, for this reason.
    Fallback(&'static str),
    /// Nobody waits any more (its cargo exited): no line.
    Quiet,
}

/// The closing line of wait `n` (its state and the seconds waited) that ended as `end`;
/// `None` for [`Ending::Quiet`].
pub fn render_ending(n: &Notice, end: Ending) -> Option<String> {
    let w = n.waited_secs;
    let body = match end {
        Ending::Quiet => return None,
        Ending::RunsHere if matches!(n.state, WaitState::Remote { .. }) => {
            let WaitState::Remote { peer, .. } = &n.state else {
                unreachable!()
            };
            format!(
                "{} did not finish it after {w} s; this build compiles it here; nothing to do",
                tail(peer)
            )
        }
        // The peer's compile ended without a result for this build.
        Ending::RunsHere if matches!(n.state, WaitState::PeerFlight { .. }) => {
            let WaitState::PeerFlight { peer } = &n.state else {
                unreachable!()
            };
            format!(
                "the identical compile on {} was not shared after {w} s; this build compiles \
                 it itself; nothing to do",
                tail(peer)
            )
        }
        // A follower is told `RunLocal` only to compile the crate itself: a rerun (the
        // leader's result was not usable, or it was stuck), or re-elected to lead after its
        // leader went away. Never the shared result's line. So too when the previous daemon's
        // compile left no result.
        Ending::RunsHere
            if matches!(
                n.state,
                WaitState::Following { .. } | WaitState::Predecessor
            ) =>
        {
            format!(
                "the identical compile was not shared after {w} s; this build compiles it \
                 itself; nothing to do"
            )
        }
        Ending::Done | Ending::RunsHere => {
            let mut c = n.clone();
            c.closing = true;
            return Some(render(&c));
        }
        Ending::Restarted => format!(
            "the daemon restarted after {w} s of waiting; nothing to do; this build resubmits and \
             mmrc is reconnecting"
        ),
        Ending::QueueTimeout => format!(
            "still queued after {w} s, past the queue limit; nothing to do; this build runs \
             uncached under the fallback cap; mmrc will retry"
        ),
        Ending::Silent => format!(
            "the daemon stopped answering after {w} s; nothing to do; mmrc checks on it and \
             this build carries on"
        ),
        Ending::Fallback(why) => format!(
            "stopped waiting after {w} s ({}); nothing to do; this build runs uncached under the \
             fallback cap; mmrc will retry",
            tail(why)
        ),
    };
    Some(one_line(&format!("mmrc: {}: {body}", tail(&n.krate))))
}

/// `s` as one line safe for a terminal: control characters (a path or a machine's name may hold
/// a newline or an escape sequence) become `?`.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// One line (no newline): starts `mmrc: `, names the crate and the wait, carries the
/// state's progress fact, and (open) ends with what to do.
pub fn render(n: &Notice) -> String {
    let w = n.waited_secs;
    let body = match (&n.state, n.closing) {
        (
            WaitState::Following {
                leader_dir,
                leader_peer,
                leader_cpu_secs: cpu,
                no_progress_secs,
                demoted_in_secs,
            },
            false,
        ) => {
            // A remote leader's CPU isn't sampled here: not shown (it would read 0 s). A
            // leader whose dir isn't known here (a peer's compile this machine stands in for)
            // is not "led by" an empty name.
            let by = if leader_dir.as_os_str().is_empty() {
                String::new()
            } else {
                format!(" led by {}", leader_dir.display())
            };
            let head = match leader_peer {
                Some(peer) => format!("waiting {w} s for an identical compile{by} on {peer}"),
                None => format!(
                    "waiting {w} s for an identical compile{by} on this machine (leader CPU \
                     {cpu} s)"
                ),
            };
            match (no_progress_secs, demoted_in_secs) {
                // Demoted: the first waiting build to join again compiles it, the others
                // follow that one.
                (Some(s), Some(0)) => format!(
                    "{head}; leader made no progress for {s} s; a waiting build takes the \
                     compile over now; nothing to do"
                ),
                (Some(s), Some(d)) => format!(
                    "{head}; leader made no progress for {s} s; a waiting build takes the \
                     compile over in {d} s unless it moves; nothing to do"
                ),
                (Some(s), None) => format!(
                    "{head}; leader made no progress for {s} s and stays the leader, as this \
                     crate's last compiles stalled the same way; nothing to do; if it never moves, \
                     the compile itself hangs (as it would under cargo alone), e.g. a proc \
                     macro waiting on a service"
                ),
                (None, _) => format!(
                    "{head}; nothing to do; this build continues with the shared result — don't \
                     cancel it"
                ),
            }
        }
        (
            WaitState::Following {
                leader_peer: Some(peer),
                ..
            },
            true,
        ) => format!(
            "identical compile on {peer} done after {w} s; this build continues with the \
             shared result"
        ),
        (
            WaitState::Following {
                leader_cpu_secs: cpu,
                ..
            },
            true,
        ) => format!(
            "identical compile done after {w} s (leader CPU {cpu} s); this build continues \
             with the shared result"
        ),
        (
            WaitState::Queued {
                position,
                of,
                eta_secs,
                busy,
                total,
                builds: running,
            },
            closing,
        ) => {
            let place = match eta_secs {
                Some(e) => format!("{position} of {of}, ~{e} s"),
                None => format!("{position} of {of}"),
            };
            if closing {
                format!("got a compile slot after {w} s (was {place})")
            } else {
                format!(
                    "queued {w} s for a compile slot, {place}; {busy} of {total} slots busy, \
                     {}; nothing to do; this build will proceed — avoid starting more builds in \
                     parallel",
                    builds(*running)
                )
            }
        }
        (
            WaitState::Memory {
                need_mb,
                headroom_mb,
            },
            closing,
        ) => {
            let fact = format!("needs {need_mb} MB, {headroom_mb} MB to spare");
            if closing {
                format!("memory freed after {w} s ({fact})")
            } else {
                format!(
                    "waiting for memory {w} s: {fact}; nothing to do; this build will proceed when \
                     memory frees up — avoid starting more builds in parallel"
                )
            }
        }
        (WaitState::DriveFull { free_mb, running }, false) => format!(
            "waiting {w} s for disk space: its drive has {free_mb} MB free, so only {} at once \
             there while mmrc frees space; nothing to do; this build will proceed — delete what \
             you don't need on that drive, and avoid starting more builds",
            match running {
                1 => "1 compile runs".to_string(),
                n => format!("{n} compiles run"),
            }
        ),
        (WaitState::DriveFull { free_mb, .. }, true) => {
            format!("got a compile slot after {w} s (its drive had {free_mb} MB free)")
        }
        (WaitState::Fetching { step }, false) => format!(
            "waiting {w} s on {step}; nothing to do; dependencies are fetched once for all builds"
        ),
        (WaitState::Fetching { step }, true) => format!("{step} done after {w} s"),
        (
            WaitState::Remote {
                peer,
                bytes_received,
            },
            false,
        ) => format!(
            "compiling on {peer} for {w} s, {} received; nothing to do",
            bytes(*bytes_received)
        ),
        (
            WaitState::Remote {
                peer,
                bytes_received,
            },
            true,
        ) => format!(
            "compiled on {peer} in {w} s, {} received",
            bytes(*bytes_received)
        ),
        (WaitState::PeerFallback { peer, reason }, false) => format!(
            "{}, building here after {w} s; nothing to do; mmrc keeps retrying the peer and \
             builds here meanwhile",
            peer_failed(peer, reason, "")
        ),
        (WaitState::PeerFallback { peer, reason }, true) => {
            format!(
                "built here after {w} s; {}",
                peer_failed(peer, reason, "was ")
            )
        }
        (WaitState::Restarting { waited_secs: s }, false) => {
            format!("the daemon is restarting, waited {s} s; nothing to do; mmrc is reconnecting")
        }
        (WaitState::Restarting { waited_secs: s }, true) => {
            format!("the daemon is back after {s} s")
        }
        (WaitState::Unmanaged { reason, cap }, false) => format!(
            "unmanaged mode ({reason}); nothing to do; this build runs uncached, capped at {cap} at \
             once; mmrc will retry"
        ),
        (WaitState::Unmanaged { reason, cap }, true) => {
            format!("ran unmanaged ({reason}), capped at {cap} at once, {w} s")
        }
        (
            WaitState::DiskLow {
                free_mb,
                reclaimed_dirs,
            },
            closing,
        ) => {
            let fact =
                format!("disk low, {free_mb} MB free, {reclaimed_dirs} idle target dirs reclaimed");
            if closing {
                fact
            } else {
                format!(
                    "{fact}; nothing to do; mmrc caches nothing new and reclaims space until \
                     there is room"
                )
            }
        }
        (WaitState::WrapperDrift { configured, daemon }, closing) => {
            let fact = format!(
                "cargo's rustc-wrapper is {}, the daemon runs {}",
                configured.display(),
                daemon.display()
            );
            if closing {
                fact
            } else {
                format!("{fact}; nothing for this build; `mmrc doctor` shows the fix")
            }
        }
        (WaitState::TargetDir { busy }, false) => format!(
            "waiting {w} s for a free target dir, {busy} of {busy} busy; nothing to do; this run \
             starts when another `mmrc cargo` run of this checkout ends — avoid starting \
             more in parallel"
        ),
        (WaitState::TargetDir { busy }, true) => {
            format!("got a free target dir after {w} s ({busy} were busy)")
        }
        (WaitState::PeerFlight { peer }, false) => format!(
            "waiting {w} s for an identical compile on {peer}, which owns this unit; nothing to do; \
             this build continues with its result, or compiles it here if {peer} has none or \
             goes away — don't cancel it"
        ),
        (WaitState::PeerFlight { peer }, true) => format!(
            "identical compile on {peer} done after {w} s; this build continues with its \
             result"
        ),
        (WaitState::Predecessor, false) => format!(
            "waiting {w} s for an identical compile that the daemon before the restart still \
             runs; nothing to do; this build continues with its result — don't cancel it"
        ),
        (WaitState::Predecessor, true) => format!(
            "identical compile of the previous daemon done after {w} s; this build continues \
             with its result"
        ),
        (
            WaitState::StorageMissing {
                dir,
                hung_secs: Some(s),
            },
            _,
        ) => format!(
            "the drive of the storage folder {} has not answered for {s} s; tell the user ({}); \
             this build runs uncached until it does",
            dir.display(),
            crate::daemon::drive::hint()
        ),
        (WaitState::StorageMissing { dir, .. }, _) => format!(
            "the storage folder {} is missing (its drive unplugged?, or a move `mmrc setup` \
             has not finished); nothing to do; this build runs uncached until it is back",
            dir.display()
        ),
        (
            WaitState::CrossDrive {
                mount,
                copied_week_bytes,
            },
            _,
        ) => format!(
            "{} copied between drives this week instead of cloned (target dirs on {}, the \
             store on another drive); nothing for this build; `mmrc doctor` shows the \
             one-line fix",
            gib(*copied_week_bytes),
            mount.display()
        ),
        (WaitState::PeerWait { peers }, false) => format!(
            "waiting {w} s for {peers} to take it (local_compiles keeps it off this machine); \
             nothing to do; it compiles here if no chosen peer can"
        ),
        (WaitState::PeerWait { peers }, true) => {
            format!("waited {w} s for {peers} (local_compiles)")
        }
        (WaitState::Placement { text }, _) => text.clone(),
        (WaitState::RuleWait { machines, why }, false) => {
            let why = if why.is_empty() {
                String::new()
            } else {
                format!(" ({why})")
            };
            format!(
                "waiting {w} s for {machines}{why}, as a placement rule says; `mmrc send \
                 release` compiles waiting units here, `mmrc send auto` turns the rule off \
                 (a folder's rule: with `--dir <path>`)"
            )
        }
        (WaitState::RuleWait { machines, .. }, true) => {
            format!("waited {w} s for {machines} (placement rule)")
        }
    };
    one_line(&format!("mmrc: {}: {body}", tail(&n.krate)))
}

/// `bytes` in GiB with one decimal (`12.0 GiB`).
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30))
}

/// `<dir>/notices.off`: present while the daemon's config says `notices = "off"`, so wrappers,
/// which read no config, stay quiet too.
pub const OFF_MARKER: &str = "notices.off";

/// Whether notices print for state dir `dir`: not under `MMRC_NOTICES=0`, and the config
/// does not turn them off ([`OFF_MARKER`]).
pub fn enabled_in(dir: &Path) -> bool {
    enabled() && !dir.join(OFF_MARKER).exists()
}

/// Write or remove [`OFF_MARKER`] in `dir` for a config whose notices are `on`. Best effort.
pub fn set_marker(dir: &Path, on: bool) {
    let marker = dir.join(OFF_MARKER);
    if on {
        let _ = std::fs::remove_file(&marker);
    } else if !marker.exists() {
        let _ = std::fs::write(&marker, b"notices = \"off\" in the config\n");
    }
}

/// Print `n` to stderr as one line. Errors (cargo closed the pipe) are ignored: a notice never
/// fails a build.
pub fn print(n: &Notice) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "{}", render(n));
    let _ = err.flush();
}

/// Whether this process prints notices: not under `MMRC_NOTICES=0`.
pub fn enabled() -> bool {
    enabled_with(&|k| std::env::var_os(k))
}

/// [`enabled`], reading the environment through `getenv`.
pub fn enabled_with(getenv: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    getenv(ENV).is_none_or(|v| v != "0")
}

/// When a blocked request's notices are due: the first once it has been blocked [`FIRST`],
/// then at most one per [`EVERY`], and a closing line when the wait ends if it lasted over
/// [`FIRST`] (and something was said). The clock is the caller's: every method takes `now`.
#[derive(Clone, Copy, Debug)]
pub struct Cadence {
    since: Instant,
    first: Duration,
    every: Duration,
    last: Option<Instant>,
    /// None due before this ([`Cadence::defer`]).
    not_before: Option<Instant>,
}

impl Cadence {
    pub fn new(since: Instant) -> Cadence {
        Cadence::with(since, FIRST, EVERY)
    }

    pub fn with(since: Instant, first: Duration, every: Duration) -> Cadence {
        Cadence {
            since,
            first,
            every,
            last: None,
            not_before: None,
        }
    }

    /// When the wait began.
    pub fn since(&self) -> Instant {
        self.since
    }

    /// When the next notice is due.
    pub fn next_due(&self) -> Instant {
        let at = match self.last {
            None => self.since + self.first,
            Some(l) => l + self.every,
        };
        self.not_before.map_or(at, |n| n.max(at))
    }

    /// None is due before `at`: another unit of the build just spoke for it.
    pub fn defer(&mut self, at: Instant) {
        self.not_before = Some(at);
    }

    /// Whether one is due at `now`.
    pub fn due(&self, now: Instant) -> bool {
        now >= self.next_due()
    }

    /// One was sent at `now`.
    pub fn sent(&mut self, now: Instant) {
        self.last = Some(now);
    }

    /// Whether a wait ending at `now` gets a closing line.
    pub fn closing(&self, now: Instant) -> bool {
        self.last.is_some() && now.saturating_duration_since(self.since) > self.first
    }

    /// Whole seconds waited at `now`.
    pub fn waited_secs(&self, now: Instant) -> u32 {
        u32::try_from(now.saturating_duration_since(self.since).as_secs()).unwrap_or(u32::MAX)
    }
}

/// Notices for a wait in this process, where no daemon sends them (`mmrc cargo`'s fetch
/// and target-dir steps): a thread prints them on the [`Cadence`] until dropped, then the
/// closing line if it printed any. It sleeps until each is due (no polling).
pub struct Waiting {
    /// `true`: the wait ended as waited for (closing line); `false`: it failed (none).
    done: Option<std::sync::mpsc::Sender<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Waiting {
    /// Notices about `krate` waiting on `state`, on stderr, if they are on for state dir
    /// `dir` ([`enabled_in`]).
    pub fn start(dir: &Path, krate: &str, state: WaitState) -> Waiting {
        if !enabled_in(dir) {
            return Waiting {
                done: None,
                thread: None,
            };
        }
        Waiting::start_with(krate, state, FIRST, EVERY, |line| {
            use std::io::Write;
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{line}");
            let _ = err.flush();
        })
    }

    /// [`Waiting::start`] on cadence `first`, `every`, each line to `out`.
    pub fn start_with(
        krate: &str,
        state: WaitState,
        first: Duration,
        every: Duration,
        out: impl Fn(String) + Send + 'static,
    ) -> Waiting {
        use std::sync::mpsc::RecvTimeoutError;
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let mut n = Notice {
            krate: krate.to_string(),
            waited_secs: 0,
            state,
            closing: false,
        }
        .bounded();
        let mut c = Cadence::with(Instant::now(), first, every);
        // No thread: no notices (the wait goes on regardless).
        let thread = std::thread::Builder::new()
            .name("mmrc-notices".into())
            .spawn(move || {
                let ok = loop {
                    let wait = c.next_due().saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Err(RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            n.waited_secs = c.waited_secs(now);
                            out(render(&n));
                            c.sent(now);
                        }
                        Ok(ok) => break ok,
                        Err(RecvTimeoutError::Disconnected) => break true,
                    }
                };
                let now = Instant::now();
                if ok && c.closing(now) {
                    n.waited_secs = c.waited_secs(now);
                    n.closing = true;
                    out(render(&n));
                }
            })
            .ok();
        Waiting {
            done: Some(tx),
            thread,
        }
    }
}

impl Waiting {
    /// The wait failed (the lock could not be had, the fetch failed): no closing line, whose
    /// words say it succeeded.
    pub fn fail(mut self) {
        if let Some(tx) = self.done.take() {
            let _ = tx.send(false);
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        drop(self.done.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(state: WaitState, waited_secs: u32, closing: bool) -> Notice {
        Notice {
            krate: "core_lib".into(),
            waited_secs,
            state,
            closing,
        }
    }

    /// One of every state, with the fact string each rendered line must carry.
    fn every_state() -> Vec<(WaitState, Vec<&'static str>)> {
        vec![
            (
                WaitState::Following {
                    leader_dir: "/w/main".into(),
                    leader_peer: None,
                    leader_cpu_secs: 42,
                    no_progress_secs: None,
                    demoted_in_secs: None,
                },
                vec!["leader CPU 42 s"],
            ),
            (
                WaitState::Following {
                    leader_dir: "/w/other".into(),
                    leader_peer: Some("build-box.local".into()),
                    leader_cpu_secs: 0,
                    no_progress_secs: None,
                    demoted_in_secs: None,
                },
                vec!["on build-box.local"],
            ),
            (
                WaitState::Queued {
                    position: 3,
                    of: 9,
                    eta_secs: Some(30),
                    busy: 8,
                    total: 8,
                    builds: 3,
                },
                vec!["3 of 9", "~30 s"],
            ),
            (
                WaitState::Queued {
                    position: 1,
                    of: 2,
                    eta_secs: None,
                    busy: 4,
                    total: 4,
                    builds: 2,
                },
                vec!["1 of 2"],
            ),
            (
                WaitState::Memory {
                    need_mb: 1536,
                    headroom_mb: 900,
                },
                vec!["needs 1536 MB, 900 MB to spare"],
            ),
            (
                WaitState::DriveFull {
                    free_mb: 5120,
                    running: 1,
                },
                vec!["5120 MB free"],
            ),
            (
                WaitState::Fetching {
                    step: "another build's dependency fetch".into(),
                },
                vec!["another build's dependency fetch"],
            ),
            (
                WaitState::Remote {
                    peer: "build-box.local".into(),
                    bytes_received: 3 << 20,
                },
                vec!["3.0 MiB received"],
            ),
            (
                WaitState::PeerFallback {
                    peer: "build-box.local".into(),
                    reason: "silence".into(),
                },
                vec!["build-box.local", "(it stopped answering)"],
            ),
            (
                WaitState::PeerFlight {
                    peer: "build-box.local".into(),
                },
                vec!["build-box.local"],
            ),
            (WaitState::Predecessor, vec![" 9 s"]),
            (WaitState::Restarting { waited_secs: 12 }, vec!["12 s"]),
            (
                WaitState::Unmanaged {
                    reason: "no daemon".into(),
                    cap: 8,
                },
                vec!["capped at 8 at once"],
            ),
            (
                WaitState::DiskLow {
                    free_mb: 1800,
                    reclaimed_dirs: 3,
                },
                vec!["1800 MB free"],
            ),
            (WaitState::TargetDir { busy: 4 }, vec!["4", " 9 s"]),
            (
                WaitState::WrapperDrift {
                    configured: "/a/mmrc".into(),
                    daemon: "/b/mmrc".into(),
                },
                vec!["/a/mmrc"],
            ),
            (
                WaitState::StorageMissing {
                    dir: "/mnt/ext/mmrc".into(),
                    hung_secs: None,
                },
                vec!["/mnt/ext/mmrc", "missing", "uncached"],
            ),
            (
                WaitState::StorageMissing {
                    dir: "/mnt/ext/mmrc".into(),
                    hung_secs: Some(14),
                },
                vec!["/mnt/ext/mmrc", "not answered for 14 s", "uncached"],
            ),
            (
                WaitState::CrossDrive {
                    mount: "/mnt/ext".into(),
                    copied_week_bytes: 12 << 30,
                },
                vec!["12.0 GiB", "/mnt/ext", "mmrc doctor"],
            ),
            (
                WaitState::PeerWait {
                    peers: "office-mac".into(),
                },
                vec!["office-mac", "local_compiles"],
            ),
            (
                WaitState::Placement {
                    text: "send_to names no peer \"x\"".into(),
                },
                vec!["send_to names no peer"],
            ),
            (
                WaitState::RuleWait {
                    machines: "office-mac".into(),
                    why: String::new(),
                },
                vec!["office-mac", "placement rule"],
            ),
        ]
    }

    /// A wait in this process (`mmrc cargo`'s fetch and pool steps): its notices follow
    /// the cadence, a closing line ends a wait that printed any, a wait that ends before its
    /// first notice prints nothing, and a failed one no closing line. Each step waits on the
    /// lines themselves, never on a sleep.
    #[test]
    fn waiting_in_process_prints_on_cadence() {
        use std::sync::mpsc::channel;
        let fetch = || WaitState::Fetching {
            step: "the fetch lock".into(),
        };
        let ms = Duration::from_millis;
        let hour = Duration::from_secs(3600);
        let opened = |l: &String| {
            l.starts_with("mmrc: ws: waiting ")
                && l.contains(" s on the fetch lock; nothing to do;")
        };
        // Two notices on a short cadence, then the wait ends: the closing line.
        let (tx, rx) = channel();
        let w = Waiting::start_with("ws", fetch(), ms(10), ms(10), move |l| {
            let _ = tx.send(l);
        });
        let first: Vec<String> = rx.iter().take(2).collect();
        drop(w);
        let got: Vec<String> = first.into_iter().chain(rx.iter()).collect();
        let (last, open) = got.split_last().unwrap();
        assert!(open.len() >= 2 && open.iter().all(opened), "{got:?}");
        assert!(
            last.starts_with("mmrc: ws: the fetch lock done after "),
            "{got:?}"
        );
        // Ended before its first notice: nothing at all.
        let (tx, rx) = channel();
        drop(Waiting::start_with("ws", fetch(), hour, hour, move |l| {
            let _ = tx.send(l);
        }));
        assert_eq!(rx.iter().collect::<Vec<_>>(), Vec::<String>::new());
        // A failed wait prints its notices but no closing line (`fail` joins the thread).
        let (tx, rx) = channel();
        let w = Waiting::start_with("ws", fetch(), ms(10), hour, move |l| {
            let _ = tx.send(l);
        });
        let one = rx.recv().unwrap();
        w.fail();
        let got: Vec<String> = std::iter::once(one).chain(rx.iter()).collect();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(opened(&got[0]), "{got:?}");
    }

    #[test]
    fn standing_conditions_are_not_waits() {
        for (st, _) in every_state() {
            let standing = matches!(
                st,
                WaitState::DiskLow { .. }
                    | WaitState::WrapperDrift { .. }
                    | WaitState::PeerFallback { .. }
                    | WaitState::StorageMissing { .. }
                    | WaitState::CrossDrive { .. }
                    | WaitState::Placement { .. }
            );
            assert_eq!(st.is_wait(), !standing, "{st:?}");
        }
    }

    /// The exact lines, open and closing, of every state.
    #[test]
    fn render_table() {
        let open = |s: WaitState| render(&n(s, 35, false));
        let closing = |s: WaitState| render(&n(s, 47, true));
        let following = WaitState::Following {
            leader_dir: "/w/main".into(),
            leader_peer: None,
            leader_cpu_secs: 42,
            no_progress_secs: None,
            demoted_in_secs: None,
        };
        assert_eq!(
            open(following.clone()),
            "mmrc: core_lib: waiting 35 s for an identical compile led by /w/main on this \
             machine (leader CPU 42 s); nothing to do; this build continues with the shared result — \
             don't cancel it"
        );
        assert_eq!(
            closing(following),
            "mmrc: core_lib: identical compile done after 47 s (leader CPU 42 s); this \
             build continues with the shared result"
        );
        // A remote leader's CPU isn't sampled here: never "leader CPU 0 s".
        let remote_leader = WaitState::Following {
            leader_dir: "/w/other".into(),
            leader_peer: Some("build-box.local".into()),
            leader_cpu_secs: 0,
            no_progress_secs: None,
            demoted_in_secs: None,
        };
        assert_eq!(
            open(remote_leader.clone()),
            "mmrc: core_lib: waiting 35 s for an identical compile led by /w/other on \
             build-box.local; nothing to do; this build continues with the shared result — don't \
             cancel it"
        );
        assert_eq!(
            closing(remote_leader),
            "mmrc: core_lib: identical compile on build-box.local done after 47 s; this \
             build continues with the shared result"
        );
        // A peer's compile this machine stands in for (it owns the unit): no leader dir is
        // known here, so none is named.
        let stand_in = WaitState::Following {
            leader_dir: PathBuf::new(),
            leader_peer: Some("build-box.local".into()),
            leader_cpu_secs: 0,
            no_progress_secs: None,
            demoted_in_secs: None,
        };
        assert_eq!(
            open(stand_in),
            "mmrc: core_lib: waiting 35 s for an identical compile on build-box.local; \
             nothing to do; this build continues with the shared result — don't cancel it"
        );
        let stalled = |demoted_in_secs| WaitState::Following {
            leader_dir: "/w/main".into(),
            leader_peer: None,
            leader_cpu_secs: 3,
            no_progress_secs: Some(60),
            demoted_in_secs,
        };
        assert_eq!(
            open(stalled(Some(60))),
            "mmrc: core_lib: waiting 35 s for an identical compile led by /w/main on this \
             machine (leader CPU 3 s); leader made no progress for 60 s; a waiting build takes \
             the compile over in 60 s unless it moves; nothing to do"
        );
        assert_eq!(
            open(stalled(None)),
            "mmrc: core_lib: waiting 35 s for an identical compile led by /w/main on this \
             machine (leader CPU 3 s); leader made no progress for 60 s and stays the leader, \
             as this crate's last compiles stalled the same way; nothing to do; if it never moves, \
             the compile itself hangs (as it would under cargo alone), e.g. a proc macro \
             waiting on a service"
        );
        let queued = WaitState::Queued {
            position: 3,
            of: 9,
            eta_secs: Some(30),
            busy: 8,
            total: 8,
            builds: 3,
        };
        assert_eq!(
            open(queued.clone()),
            "mmrc: core_lib: queued 35 s for a compile slot, 3 of 9, ~30 s; 8 of 8 slots \
             busy, 3 builds; nothing to do; this build will proceed — avoid starting more builds in \
             parallel"
        );
        assert_eq!(
            closing(queued),
            "mmrc: core_lib: got a compile slot after 47 s (was 3 of 9, ~30 s)"
        );
        let no_eta = WaitState::Queued {
            position: 1,
            of: 2,
            eta_secs: None,
            busy: 4,
            total: 4,
            builds: 1,
        };
        assert_eq!(
            open(no_eta),
            "mmrc: core_lib: queued 35 s for a compile slot, 1 of 2; 4 of 4 slots busy, \
             1 build; nothing to do; this build will proceed — avoid starting more builds in parallel"
        );
        let memory = WaitState::Memory {
            need_mb: 1536,
            headroom_mb: 900,
        };
        assert_eq!(
            open(memory.clone()),
            "mmrc: core_lib: waiting for memory 35 s: needs 1536 MB, 900 MB to spare; \
             nothing to do; this build will proceed when memory frees up — avoid starting more \
             builds in parallel"
        );
        assert_eq!(
            closing(memory),
            "mmrc: core_lib: memory freed after 47 s (needs 1536 MB, 900 MB to spare)"
        );
        let drive = |running| WaitState::DriveFull {
            free_mb: 5120,
            running,
        };
        assert_eq!(
            open(drive(3)),
            "mmrc: core_lib: waiting 35 s for disk space: its drive has 5120 MB free, so only 3 \
             compiles run at once there while mmrc frees space; nothing to do; this build will \
             proceed — delete what you don't need on that drive, and avoid starting more builds"
        );
        assert!(open(drive(1)).contains("only 1 compile runs at once"));
        assert_eq!(
            closing(drive(1)),
            "mmrc: core_lib: got a compile slot after 47 s (its drive had 5120 MB free)"
        );
        let fetching = WaitState::Fetching {
            step: "another build's dependency fetch".into(),
        };
        assert_eq!(
            open(fetching.clone()),
            "mmrc: core_lib: waiting 35 s on another build's dependency fetch; nothing to do; \
             dependencies are fetched once for all builds"
        );
        assert_eq!(
            closing(fetching),
            "mmrc: core_lib: another build's dependency fetch done after 47 s"
        );
        let remote = WaitState::Remote {
            peer: "build-box.local".into(),
            bytes_received: 3 << 20,
        };
        assert_eq!(
            open(remote.clone()),
            "mmrc: core_lib: compiling on build-box.local for 35 s, 3.0 MiB received; \
             nothing to do"
        );
        assert_eq!(
            closing(remote),
            "mmrc: core_lib: compiled on build-box.local in 47 s, 3.0 MiB received"
        );
        let fallback = WaitState::PeerFallback {
            peer: "build-box.local".into(),
            reason: "silence".into(),
        };
        assert_eq!(
            open(fallback.clone()),
            "mmrc: core_lib: build-box.local unavailable (it stopped answering), building here after 35 \
             s; nothing to do; mmrc keeps retrying the peer and builds here meanwhile"
        );
        assert_eq!(
            closing(fallback),
            "mmrc: core_lib: built here after 47 s; build-box.local was unavailable (it stopped answering)"
        );
        // A peer whose result was not used (a scan hit, an env mismatch) compiled
        // it; it is neither unavailable nor unable to compile.
        for reason in ["scan", "env mismatch"] {
            let why = reason_words(reason);
            let unused = WaitState::PeerFallback {
                peer: "build-box.local".into(),
                reason: reason.into(),
            };
            assert_eq!(
                open(unused.clone()),
                format!(
                    "mmrc: core_lib: build-box.local's result was not used ({why}), \
                     building here after 35 s; nothing to do; mmrc keeps retrying the peer and \
                     builds here meanwhile"
                )
            );
            assert_eq!(
                closing(unused),
                format!(
                    "mmrc: core_lib: built here after 47 s; build-box.local's result was \
                     not used ({why})"
                )
            );
        }
        // A peer that was reached, whose compile failed or was turned down there, is not
        // called unavailable.
        for reason in ["exit", "changed", "toolchain"] {
            let why = reason_words(reason);
            let failed = WaitState::PeerFallback {
                peer: "build-box.local".into(),
                reason: reason.into(),
            };
            assert_eq!(
                open(failed.clone()),
                format!(
                    "mmrc: core_lib: build-box.local could not compile it ({why}), \
                     building here after 35 s; nothing to do; mmrc keeps retrying the peer and \
                     builds here meanwhile"
                )
            );
            assert_eq!(
                closing(failed),
                format!(
                    "mmrc: core_lib: built here after 47 s; build-box.local could not \
                     compile it ({why})"
                )
            );
        }
        let restarting = WaitState::Restarting { waited_secs: 12 };
        assert_eq!(
            open(restarting.clone()),
            "mmrc: core_lib: the daemon is restarting, waited 12 s; nothing to do; mmrc is \
             reconnecting"
        );
        assert_eq!(
            closing(restarting),
            "mmrc: core_lib: the daemon is back after 12 s"
        );
        let unmanaged = WaitState::Unmanaged {
            reason: "no daemon".into(),
            cap: 8,
        };
        assert_eq!(
            open(unmanaged.clone()),
            "mmrc: core_lib: unmanaged mode (no daemon); nothing to do; this build runs \
             uncached, capped at 8 at once; mmrc will retry"
        );
        assert_eq!(
            closing(unmanaged),
            "mmrc: core_lib: ran unmanaged (no daemon), capped at 8 at once, 47 s"
        );
        let disk = WaitState::DiskLow {
            free_mb: 1800,
            reclaimed_dirs: 3,
        };
        assert_eq!(
            open(disk.clone()),
            "mmrc: core_lib: disk low, 1800 MB free, 3 idle target dirs reclaimed; \
             nothing to do; mmrc caches nothing new and reclaims space until there is room"
        );
        assert_eq!(
            closing(disk),
            "mmrc: core_lib: disk low, 1800 MB free, 3 idle target dirs reclaimed"
        );
        let drift = WaitState::WrapperDrift {
            configured: "/a/mmrc".into(),
            daemon: "/b/mmrc".into(),
        };
        assert_eq!(
            open(drift.clone()),
            "mmrc: core_lib: cargo's rustc-wrapper is /a/mmrc, the daemon runs \
             /b/mmrc; nothing for this build; `mmrc doctor` shows the fix"
        );
        assert_eq!(
            closing(drift),
            "mmrc: core_lib: cargo's rustc-wrapper is /a/mmrc, the daemon runs \
             /b/mmrc"
        );
        let pool = WaitState::TargetDir { busy: 4 };
        assert_eq!(
            open(pool.clone()),
            "mmrc: core_lib: waiting 35 s for a free target dir, 4 of 4 busy; nothing to do; \
             this run starts when another `mmrc cargo` run of this checkout ends — avoid \
             starting more in parallel"
        );
        assert_eq!(
            closing(pool),
            "mmrc: core_lib: got a free target dir after 47 s (4 were busy)"
        );
        let owned = WaitState::PeerFlight {
            peer: "build-box.local".into(),
        };
        assert_eq!(
            open(owned.clone()),
            "mmrc: core_lib: waiting 35 s for an identical compile on build-box.local, \
             which owns this unit; nothing to do; this build continues with its result, or compiles \
             it here if build-box.local has none or goes away — don't cancel it"
        );
        assert_eq!(
            closing(owned.clone()),
            "mmrc: core_lib: identical compile on build-box.local done after 47 s; this \
             build continues with its result"
        );
        // Its compile ended without a result for this build: it compiles here.
        assert_eq!(
            render_ending(&n(owned.clone(), 47, false), Ending::RunsHere).unwrap(),
            "mmrc: core_lib: the identical compile on build-box.local was not shared after 47 \
             s; this build compiles it itself; nothing to do"
        );
    }

    /// No notice tells an agent to ask the user; each says what mmrc does.
    #[test]
    fn no_notice_says_ask_the_user() {
        for (s, _) in every_state() {
            for closing in [false, true] {
                let line = render(&n(s.clone(), 9, closing));
                assert!(!line.to_lowercase().contains("ask the user"), "{line}");
                assert!(line.starts_with("mmrc: core_lib: "), "{line}");
                assert!(!line.contains('\n'), "{line}");
            }
        }
    }

    /// A wait's closing line names how it ended: only `Done` gives the state's success line;
    /// every other ending says what happened instead, with the seconds waited, and never
    /// "ask the user"; `Quiet` prints nothing.
    #[test]
    fn closing_line_names_how_the_wait_ended() {
        let ends = [
            Ending::Restarted,
            Ending::QueueTimeout,
            Ending::Silent,
            Ending::Fallback("the daemon is overloaded"),
        ];
        for (s, _) in every_state() {
            let open = n(s.clone(), 9, false);
            let done = render_ending(&open, Ending::Done).unwrap();
            assert_eq!(done, render(&n(s.clone(), 9, true)));
            assert_eq!(render_ending(&open, Ending::Quiet), None);
            for e in ends {
                let line = render_ending(&open, e).unwrap();
                assert_ne!(line, done, "{e:?}");
                assert!(line.starts_with("mmrc: core_lib: "), "{line}");
                assert!(line.contains(" 9 s"), "{line}");
                assert!(!line.contains("got a compile slot"), "{line}");
                assert!(!line.contains("shared result"), "{line}");
                assert!(!line.to_lowercase().contains("ask the user"), "{line}");
                assert!(!line.contains('\n'), "{line}");
            }
        }
        // `RunLocal` after a remote compile: the peer did not finish it; otherwise a slot.
        let remote = n(
            WaitState::Remote {
                peer: "build-box".into(),
                bytes_received: 0,
            },
            12,
            false,
        );
        assert_eq!(
            render_ending(&remote, Ending::RunsHere).unwrap(),
            "mmrc: core_lib: build-box did not finish it after 12 s; this build compiles it \
             here; nothing to do"
        );
        // A follower is only ever told `RunLocal` to compile the crate itself (a rerun, or
        // re-elected to lead): never the shared result's line.
        let following = n(every_state()[0].0.clone(), 40, false);
        assert!(matches!(following.state, WaitState::Following { .. }));
        assert_eq!(
            render_ending(&following, Ending::RunsHere).unwrap(),
            "mmrc: core_lib: the identical compile was not shared after 40 s; this build \
             compiles it itself; nothing to do"
        );
        // A peer's flight that ended without its result has its own line (`render_table`).
        for (s, _) in every_state() {
            if !matches!(
                s,
                WaitState::Remote { .. }
                    | WaitState::PeerFlight { .. }
                    | WaitState::Following { .. }
                    | WaitState::Predecessor
            ) {
                let open = n(s.clone(), 9, false);
                assert_eq!(
                    render_ending(&open, Ending::RunsHere),
                    render_ending(&open, Ending::Done)
                );
            }
        }
        let q = n(every_state()[1].0.clone(), 40, false);
        assert_eq!(
            render_ending(&q, Ending::Restarted).unwrap(),
            "mmrc: core_lib: the daemon restarted after 40 s of waiting; nothing to do; this \
             build resubmits and mmrc is reconnecting"
        );
    }

    /// Every line, open and closing, carries its state's progress fact.
    #[test]
    fn every_notice_has_progress_fact() {
        for (s, facts) in every_state() {
            for closing in [false, true] {
                let line = render(&n(s.clone(), 9, closing));
                for f in &facts {
                    assert!(line.contains(f), "{f:?} missing from {line}");
                }
            }
        }
    }

    /// A leader that made no progress for 60 s: the line says so and when a waiting build
    /// takes the compile over (the daemon's countdown: `leader_stall`, or `stopped_for` for a
    /// stopped one), then "nothing to do". It never promises "this build" compiles it (only
    /// the first follower to join again does), never counts "in 0 s", and
    /// promises nothing when the leader is not demoted.
    #[test]
    fn stalled_leader_notice_switches_wording() {
        let s = |demoted_in_secs| WaitState::Following {
            leader_dir: "/w/main".into(),
            leader_peer: None,
            leader_cpu_secs: 3,
            no_progress_secs: Some(60),
            demoted_in_secs,
        };
        let line = render(&n(s(Some(4)), 70, false));
        assert!(line.contains("no progress for 60 s"), "{line}");
        assert!(line.contains("takes the compile over in 4 s"), "{line}");
        assert!(line.ends_with("nothing to do"), "{line}");
        assert!(!line.contains("don't cancel"), "{line}");
        let line = render(&n(s(Some(0)), 200, false));
        assert!(line.contains("takes the compile over now"), "{line}");
        let line = render(&n(s(None), 200, false));
        assert!(line.contains("stays the leader"), "{line}");
        assert!(!line.contains("takes the compile over"), "{line}");
        for d in [Some(0), Some(4), None] {
            let line = render(&n(s(d), 70, false));
            assert!(!line.contains("this build will compile"), "{line}");
            assert!(!line.contains(" in 0 s"), "{line}");
        }
    }

    /// The first notice once blocked 5 s, then at most one per 30 s; a closing line only for a
    /// wait over 5 s that said something.
    #[test]
    fn cadence_first_after_5s_then_30s() {
        let t0 = Instant::now();
        let s = |secs: u64| t0 + Duration::from_millis(secs * 1000);
        let mut c = Cadence::new(t0);
        assert_eq!(c.since(), t0);
        assert!(!c.due(s(0)));
        assert!(!c.due(t0 + Duration::from_millis(4999)));
        assert!(!c.closing(s(4)), "a short wait closes silently");
        assert_eq!(c.next_due(), s(5));
        assert!(c.due(s(5)));
        c.sent(s(5));
        assert_eq!(c.waited_secs(s(5)), 5);
        assert!(!c.due(s(6)));
        assert!(!c.due(t0 + Duration::from_millis(34_999)));
        assert_eq!(c.next_due(), s(35));
        assert!(c.due(s(35)));
        // Sent late (a busy timer): the next is 30 s after that one.
        c.sent(s(40));
        assert_eq!(c.next_due(), s(70));
        assert!(c.closing(s(41)));
        // Shortened (tests): the same rules.
        let mut q = Cadence::with(t0, Duration::from_millis(100), Duration::from_millis(300));
        assert!(q.due(t0 + Duration::from_millis(100)));
        q.sent(t0 + Duration::from_millis(100));
        assert_eq!(q.next_due(), t0 + Duration::from_millis(400));
        // Over 5 s but nothing said (the notices were off): no closing line either.
        let quiet = Cadence::new(t0);
        assert!(!quiet.closing(s(60)));
    }

    /// A path that is not UTF-8 is sent as it is shown: it can't be serialized as it is.
    #[cfg(unix)]
    #[test]
    fn a_notice_of_a_path_that_is_not_utf8_is_sent() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::ffi::OsStr::from_bytes(b"/w/\xff/main");
        let missing = n(
            WaitState::StorageMissing {
                dir: dir.into(),
                hung_secs: None,
            },
            9,
            false,
        );
        let shown = render(&missing);
        let b = missing.bounded();
        crate::protocol::write_frame(&mut Vec::new(), &b).unwrap();
        assert_eq!(render(&b), shown);
    }

    /// A path or a machine's name with an escape sequence or a newline in it neither reaches the
    /// terminal as one nor makes a second line.
    #[test]
    fn a_notice_is_one_line_without_control_characters() {
        let bad = "a\u{1b}[2J\r\nb\u{9b}c";
        let states = [
            WaitState::Following {
                leader_dir: bad.into(),
                leader_peer: Some(bad.into()),
                leader_cpu_secs: 1,
                no_progress_secs: None,
                demoted_in_secs: None,
            },
            WaitState::Remote {
                peer: bad.into(),
                bytes_received: 0,
            },
            WaitState::PeerFlight { peer: bad.into() },
        ];
        let safe = |line: String| {
            assert!(!line.contains(char::is_control), "{line:?}");
            assert!(line.contains("a?[2J??b?c"), "{line:?}");
        };
        for s in states {
            for closing in [false, true] {
                safe(render(&n(s.clone(), 9, closing)));
            }
            if !matches!(s, WaitState::Following { .. }) {
                safe(render_ending(&n(s, 9, false), Ending::RunsHere).unwrap());
            }
        }
        let why = Notice {
            krate: bad.into(),
            ..n(WaitState::Predecessor, 9, false)
        };
        safe(render_ending(&why, Ending::Silent).unwrap());
    }

    /// A notice's strings are bounded before it travels; paths keep their tail.
    #[test]
    fn notice_fields_bounded() {
        let long = format!("/{}/main", "x".repeat(5000));
        let b = n(
            WaitState::Following {
                leader_dir: long.clone().into(),
                leader_peer: Some("p".repeat(5000)),
                leader_cpu_secs: 1,
                no_progress_secs: None,
                demoted_in_secs: None,
            },
            1,
            false,
        )
        .bounded();
        let WaitState::Following {
            leader_dir,
            leader_peer,
            ..
        } = &b.state
        else {
            panic!("{b:?}")
        };
        let dir = leader_dir.to_string_lossy();
        assert!(dir.len() <= MAX_FIELD, "{}", dir.len());
        assert!(dir.starts_with('…') && dir.ends_with("x/main"), "{dir}");
        assert!(leader_peer.as_ref().unwrap().len() <= MAX_FIELD);
        let mut frame = Vec::new();
        crate::protocol::write_frame(&mut frame, &b).unwrap();
        assert!(frame.len() < 2048, "{}", frame.len());
        // A crate name is shortened alike in every line, open, closing and ending.
        let mut long = n(WaitState::TargetDir { busy: 2 }, 9, false);
        long.krate = "k".repeat(5000);
        let short = long.clone().bounded();
        assert_eq!(render(&long), render(&short));
        assert_eq!(
            render_ending(&long, Ending::Done),
            render_ending(&short, Ending::Done)
        );
        assert_eq!(
            render_ending(&long, Ending::Restarted),
            render_ending(&short, Ending::Restarted)
        );
    }
}
