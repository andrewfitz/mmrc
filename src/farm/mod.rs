//! The farm monitor's data (2026-12-18): each machine's summary, carried on the peer
//! sessions both ways (`Load` from a peer, `Alive` from a client), the details and actions asked
//! for over a session, and the farm view `mmrc top`, `mmrc farm` and `mmrc metrics`
//! show.
//!
//! Every message here is platform-neutral: postcard, integers of fixed meaning (no
//! `usize`, no floats), paths never (only a machine name and a checkout folder's name cross
//! machines: the privacy rule), and every sampled figure an `Option` (`—` when a platform can't
//! say). Durations, never timestamps: two machines' clocks never have to agree.

pub mod actions;
pub mod book;
pub mod ephemeral;
pub mod exchange;
pub mod gpu;
pub mod join;
pub mod manage;
pub mod members;
pub mod membership;
pub mod nearby;
pub mod pin;
pub mod progress;
pub mod sample;
pub mod secret;
pub mod serve;
pub mod switches;
pub mod upgrade;
pub mod upgrade_exchange;
pub mod view;
pub mod vpn;

use crate::remote::proto::NodeId;
use serde::{Deserialize, Serialize};

/// An on/off switch an operator sets (serve, send), with who set it and how long ago.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Switch {
    pub on: bool,
    /// The machine that set it (never a user name); `None` for the default.
    pub by: Option<String>,
    /// Seconds since it was set (`None` for the default).
    pub ago_secs: Option<u64>,
    /// Off because a placement rule keeps the machine free (`mmrc send`), not by the switch.
    #[serde(default)]
    pub held: bool,
    /// When that rule ends, in unix seconds (`None`: when it is changed).
    #[serde(default)]
    pub until: Option<u64>,
}

impl Default for Switch {
    fn default() -> Self {
        Switch {
            on: true,
            by: None,
            ago_secs: None,
            held: false,
            until: None,
        }
    }
}

/// A problem a cheap, continuous check finds now, with its one-line fix. Each one says what
/// is wrong at the moment (a count says over which recent span), so it goes once fixed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Stable code (`disk_low`, `swap`, `version`, `toolchain`, `local_toolchain`,
    /// `unreachable`, `fallbacks`, `cross_drive`, `config`, `wrapper_drift`, `storage_missing`,
    /// `storage_hung`, `farm_port`, `farm_unreadable`, `old_protocol`, `new_protocol`,
    /// `other_build`, `outside_mmrc`, `missing_tools`).
    pub code: String,
    pub text: String,
    pub fix: String,
}

impl Problem {
    /// Worth knowing, but nothing is wrong: builds work, only not through mmrc. It is shown as
    /// a note, and is no part of any count, warning or badge.
    pub fn is_notice(&self) -> bool {
        self.code == "outside_mmrc" || self.code == crate::buildtools::MISSING
    }
}

/// One machine as every other machine sees it, about once per load period.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Identity (the host name is for display only).
    pub node: NodeId,
    pub host: String,
    pub labels: Vec<String>,
    /// The package version (`1.0.0`) and the build (`git describe`, or the version).
    pub version: String,
    pub build: String,
    pub host_triple: String,
    /// The toolchains it runs (`1.100.0 rustup`), and the rustup targets installed for them
    /// (`None`: not known, no rustup).
    pub toolchains: Vec<String>,
    pub rustup_targets: Option<Vec<String>>,
    pub serve: Switch,
    pub send: Switch,
    /// Whether it takes actions from other machines (`remote_admin`).
    pub remote_admin: bool,
    /// CPU busy, % of the whole machine, and per core.
    pub cpu: Option<u8>,
    pub cpu_cores: Option<Vec<u8>>,
    /// The share of the whole machine mmrc's compiles use (wrappers' trees and the
    /// daemon's, served jobs included), %.
    pub cpu_mmrc: Option<u8>,
    /// How busy its GPU is, all programs together, % ([`gpu::busy`]; `None`: it has none, or
    /// can't say).
    #[serde(default)]
    pub gpu: Option<u8>,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    pub swap_used: Option<u64>,
    pub swap_total: Option<u64>,
    /// Free bytes on the storage volume (the store's).
    pub disk_free: Option<u64>,
    /// What its config gives it, whatever runs.
    pub slots_total: u32,
    pub slots_in_use: u32,
    pub slots_stopped: u32,
    /// Compiles running outside mmrc (rustc that no mmrc ran), and the slots their CPU takes
    /// (in `slots_in_use`).
    pub outside_jobs: u32,
    pub slots_outside: u32,
    pub queued: u32,
    pub local_jobs: u32,
    pub served_jobs: u32,
    pub builds: u32,
    pub cache_bytes: u64,
    /// A store of these is still being counted (after a start): there is more than that.
    pub cache_counting: bool,
    pub cache_budget: Option<u64>,
    /// The storage folder's parts and budget (`None`: no folder, or not measured yet).
    pub storage: Option<crate::protocol::FolderUsage>,
    /// Today's cache hit rate (%), `None` before the first request.
    pub hit_percent: Option<u8>,
    /// The hits and requests it comes from: the farm's rate is over all machines' requests.
    pub hits: u64,
    pub requests: u64,
    /// Compile time saved today, seconds, by cache hits and followers and by compiles on
    /// peers ([`crate::daemon::saved`]), as last sampled.
    pub saved_hits_secs: u64,
    pub saved_remote_secs: u64,
    /// Compile time saved today and since `saved_since`, seconds, as of this summary.
    pub saved_today_secs: u64,
    pub saved_total_secs: u64,
    /// When the first saving was counted, seconds since the epoch (0: none yet).
    pub saved_since: u64,
    pub problems: Vec<Problem>,
    pub uptime_secs: u64,
    /// Its kinds of cores, fastest first.
    pub core_kinds: Vec<crate::power::CoreKind>,
    /// In a low power mode: peers' jobs run on its slowest cores, fewer of them.
    pub low_power: bool,
    /// The network interface it uses for farm traffic (`None`: not known).
    pub net: Option<crate::net::iface::Iface>,
    /// Its placement rule and the units waiting for a chosen machine, in a line
    /// (`office-mac only until 16:40 · 3 waiting: office-mac is offline`); `None`: no rule.
    #[serde(default)]
    pub placement: Option<String>,
    /// How far off its placement's estimates were lately, in a line
    /// ([`crate::protocol::accuracy_line`]); `None` before any was measured.
    #[serde(default)]
    pub estimates: Option<String>,
    /// How its development builds compile: a [`crate::dev::Mode`], as `mmrc dev` takes it. Empty
    /// from a machine that doesn't say.
    #[serde(default)]
    pub dev: String,
    /// What it has of the tools and libraries builds need (`None`: not looked yet).
    #[serde(default)]
    pub tools: Option<Box<crate::buildtools::Tools>>,
}

impl Summary {
    /// Other machines' jobs here that hold no compile slot and wait for none: their files are
    /// still coming, or their results going back.
    pub fn moving_files(&self) -> u32 {
        let held = self.slots_in_use.saturating_sub(self.slots_outside);
        (self.local_jobs.saturating_add(self.served_jobs))
            .saturating_sub(held.saturating_add(self.queued))
            .min(self.served_jobs)
    }

    /// Its compile slots in a few characters, busy of all: `3/12`.
    pub fn slots_text(&self) -> String {
        format!("{}/{}", self.slots_in_use, self.slots_total)
    }

    /// The summary as relayed one hop further: no per-core figures (they are for the machine's
    /// own detail) and no tools (they are for those that send it commands), so 50 relayed rows
    /// stay small.
    pub fn relayed(&self) -> Summary {
        Summary {
            cpu_cores: None,
            tools: None,
            ..self.clone()
        }
    }
}

/// A job as a machine's details list it, under way or ended in the last few seconds
/// ([`book::JOB_SHOWN`]). `origin` is `machine:checkout-folder-name`, never a path.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct JobRow {
    /// Its id on that machine, for `cancel` (0: not cancellable).
    pub id: u64,
    pub krate: String,
    /// The platform it compiles for (a target triple).
    pub target: String,
    pub origin: String,
    /// Where it runs: the machine's name.
    pub runs_on: String,
    /// Under way: `running`, what holds it here (`queued 3 of 25`, [`WAITS_FOR_MEMORY`]; with
    /// why it is not on a peer: `queued 3 of 25; not sent: other platform`), `following <origin>`,
    /// `remote <machine>`, `served`;
    /// ended: its outcome's word ([`JobEnd::word`]).
    pub state: String,
    /// Under way: since it came; ended: how long it took.
    pub elapsed_ms: u64,
    /// How it ended and how long ago (`None`: under way).
    pub ended: Option<Ended>,
    /// Whether `cancel` may end it: a queued or remote job (it reruns locally), or a job served
    /// for another machine (that machine reruns it). Never a compile of a build running here.
    pub cancellable: bool,
}

/// The state of a unit that waits for memory here, itself or behind one that does.
pub const WAITS_FOR_MEMORY: &str = "waiting for memory";

/// The state of a unit that waits here for room on the drive it writes to.
pub const WAITS_FOR_SPACE: &str = "waiting for disk space";

/// `s` with its first letter a capital, unless it starts with a command (`mmrc`, `cargo`).
pub(crate) fn capital(s: &str) -> String {
    if ["mmrc", "cargo"]
        .iter()
        .any(|c| s.split_whitespace().next() == Some(c))
    {
        return s.to_string();
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Stands in a [`JobRow::state`] between what holds a unit here and why it is not on a peer.
/// Machines of other versions read it: it stays as it is.
pub const NOT_SENT: &str = "; not sent: ";

impl JobRow {
    /// What it does, or what holds it here, and why it is not on a peer. (A daemon that names
    /// only the second says `queued: other platform`.)
    fn state_parts(&self) -> (&str, Option<&str>) {
        let s = self.state.as_str();
        match s.split_once(NOT_SENT) {
            Some((here, why)) => (here, Some(why)),
            None => match s.strip_prefix("queued: ") {
                Some(why) => ("queued", Some(why)),
                None => (s, None),
            },
        }
    }

    /// Its state without why it is not on a peer ([`JobRow::not_sent`]).
    pub fn state_here(&self) -> &str {
        self.state_parts().0
    }

    /// Why a unit waiting here is not on a peer, in a word or two (`other platform`).
    pub fn not_sent(&self) -> Option<&str> {
        self.state_parts().1
    }

    /// It waits here for a slot, for memory or for room on its drive.
    pub fn waits_here(&self) -> bool {
        let here = self.state_here();
        self.ended.is_none()
            && (here == WAITS_FOR_MEMORY || here == WAITS_FOR_SPACE || here.starts_with("queued"))
    }

    /// How long ago it came: the jobs' order (oldest first).
    pub fn started_ago_ms(&self) -> u64 {
        self.elapsed_ms
            .saturating_add(self.ended.as_ref().map_or(0, |e| e.ago_ms))
    }
}

/// How a job ended, and how long ago.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub end: JobEnd,
    pub ago_ms: u64,
}

/// A job's outcome.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum JobEnd {
    /// Compiled here.
    Done,
    /// Served from the cache (this machine's store or a peer's).
    Hit,
    /// Compiled on the named peer.
    DoneOn(String),
    /// Took the result of the same compile running for another build.
    Shared,
    /// A peer could not compile it: compiled here.
    FellBack,
    /// rustc failed (errors, or a crash).
    Failed,
    /// Cancelled, or its build stopped.
    Cancelled,
    /// Ended without an outcome (its wrapper went away, or ran rustc itself).
    Gone,
}

impl JobEnd {
    /// `done`, `cache hit`, `done on node-s`, `shared`, `fell back`, `failed`, `cancelled`,
    /// `ended`.
    pub fn word(&self) -> String {
        match self {
            JobEnd::Done => "done".into(),
            JobEnd::Hit => "cache hit".into(),
            JobEnd::DoneOn(peer) => format!("done on {peer}"),
            JobEnd::Shared => "shared".into(),
            JobEnd::FellBack => "fell back".into(),
            JobEnd::Failed => "failed".into(),
            JobEnd::Cancelled => "cancelled".into(),
            JobEnd::Gone => "ended".into(),
        }
    }

    /// Whether it gave its build a result (`Some(false)`: a failure; `None`: neither).
    pub fn ok(&self) -> Option<bool> {
        match self {
            JobEnd::Done | JobEnd::Hit | JobEnd::DoneOn(_) | JobEnd::Shared | JobEnd::FellBack => {
                Some(true)
            }
            JobEnd::Failed => Some(false),
            JobEnd::Cancelled | JobEnd::Gone => None,
        }
    }

    /// The outcome once `next` is told after `self`: a compile here after a fallback stays a
    /// fallback; anything else is the newer word.
    pub fn then(self, next: JobEnd) -> JobEnd {
        match (self, next) {
            (JobEnd::FellBack, JobEnd::Done) => JobEnd::FellBack,
            (_, n) => n,
        }
    }
}

/// A build (one cargo) with its progress.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildRow {
    pub origin: String,
    /// What tells it from the other builds of its checkout: its cargo command
    /// ([`progress::command_text`]) and its build dir ([`progress::dir_text`]).
    pub command: String,
    pub dir: String,
    /// The platforms it builds for (target triples).
    pub targets: Vec<String>,
    /// It waits for another cargo to be done with that dir.
    pub waits: bool,
    /// Units done and running so far.
    pub done: u32,
    pub running: u32,
    pub queued: u32,
    pub remote: u32,
    /// `~71%`, only when the history makes it meaningful ([`progress`]).
    pub percent: Option<u8>,
    pub elapsed_ms: u64,
}

/// What one origin machine used here today.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageRow {
    pub machine: String,
    /// Its jobs this machine took (not those refused `Busy` or for a toolchain).
    pub jobs_received: u64,
    pub jobs_sent: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// The wall time those jobs ran here (not their CPU time).
    pub busy_ms: u64,
}

/// One peer session as seen from a machine.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct NetRow {
    pub machine: String,
    pub state: String,
    /// Milliseconds since its last `Load`.
    pub load_age_ms: Option<u64>,
    pub session_drops: u64,
    /// Bytes its sessions moved on the wire.
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Plaintext bytes of the blobs those sessions moved.
    pub plain_sent: u64,
    pub plain_received: u64,
    /// The zstd level (0: raw) the last job asked it to send at.
    pub level: Option<u8>,
    pub compiles: u64,
    pub fallbacks: u64,
}

/// A machine's details (asked for when it is selected).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub jobs: Vec<JobRow>,
    pub builds: Vec<BuildRow>,
    pub usage: Vec<UsageRow>,
    pub network: Vec<NetRow>,
}

/// An action on a machine. An upgrade is not one: it is an exchange of its own, which every
/// version speaks.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Serve peers' jobs (off: the running ones finish, no new ones). Persists.
    Serve(bool),
    /// Send this machine's work to peers. Persists.
    Send(bool),
    /// Cancel job `id` (a queued or remote one reruns locally).
    Cancel(u64),
    /// `cores` and/or `serve_slots` (config edit, then reload).
    Slots {
        cores: Option<u32>,
        serve_slots: Option<u32>,
    },
    /// Link to the member called `host`, or never (kept on that machine).
    Peer {
        host: String,
        enabled: bool,
    },
    /// How its development builds compile: a [`crate::dev::Mode`] as `mmrc dev` takes it, or `on`:
    /// fast, with the settings it last had. Persists.
    Dev(String),
    Reload,
    Tidy,
    /// Install the tools it is missing ([`crate::extras`]), but for those that need root.
    Install,
    /// Install `names` of [`crate::buildtools::ITEMS`], as that machine does it, or go
    /// `without` them from now on. Names, never an address, a path or a command.
    Tools {
        names: Vec<String>,
        without: bool,
    },
    ClearCache,
    Restart,
}

impl Action {
    /// What it is called on the command line and in logs.
    pub fn describe(&self) -> String {
        let on = |b: &bool| if *b { "on" } else { "off" };
        match self {
            Action::Serve(b) => format!("serve {}", on(b)),
            Action::Send(b) => format!("send {}", on(b)),
            Action::Cancel(id) => format!("cancel job {id}"),
            Action::Slots { cores, serve_slots } => {
                let mut v = Vec::new();
                if let Some(c) = cores {
                    v.push(format!("cores = {c}"));
                }
                if let Some(s) = serve_slots {
                    v.push(format!("serve_slots = {s}"));
                }
                format!("slots {}", v.join(", "))
            }
            Action::Peer { host, enabled } => {
                format!(
                    "{} peer {host}",
                    if *enabled { "enable" } else { "disable" }
                )
            }
            Action::Dev(mode) => match mode.as_str() {
                "on" | "off" => format!("fast development builds {mode}"),
                _ => format!("development builds {mode}"),
            },
            Action::Reload => "reload config".into(),
            Action::Tidy => "tidy now".into(),
            Action::Install => "install missing tools".into(),
            Action::Tools { names, without } => {
                let what = if *without { "go without" } else { "install" };
                format!("{what} {}", names.join(", "))
            }
            Action::ClearCache => "clear cache".into(),
            Action::Restart => "restart daemon".into(),
        }
    }
}

/// What asks for a farm action from this process: `what` (a command or a UI) and its pid.
pub fn asker(what: &str) -> String {
    format!("{what}, pid {}", std::process::id())
}

/// [`FarmRequest::Act`]'s `from` as a peer gave it, for this machine's log: at most
/// [`FROM_MAX`] characters, control characters as `?`.
pub fn from_text(from: &str) -> String {
    from.chars()
        .take(FROM_MAX)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The characters of a peer's `from` that are logged.
pub const FROM_MAX: usize = 120;

/// A request over a peer control session, client to server only.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum FarmRequest {
    Details,
    /// The last `lines` lines of the daemon's log.
    Log {
        lines: u32,
    },
    /// The full `doctor` report.
    Doctor,
    /// An action, issued by machine `by` from `from` there (the command or UI and its pid).
    Act {
        action: Action,
        by: String,
        from: String,
    },
    /// Something machine `by` does to this one from outside (an upgrade): logged here.
    Note {
        by: String,
        text: String,
    },
}

/// The answer to a [`FarmRequest`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum FarmReply {
    Details(Box<Details>),
    Log(Vec<String>),
    Doctor(String),
    /// The action was done: what happened.
    Done(String),
    /// Not done: why.
    Refused(String),
}

/// A farm query from this machine's CLI to its daemon. `machine` is a row's
/// name in the view (this machine's own name, or `local`, for itself).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum FarmControl {
    View,
    Details {
        machine: String,
    },
    Log {
        machine: String,
        lines: u32,
    },
    Doctor {
        machine: String,
    },
    /// `action` on `machine`, asked from `from` (the command or UI and its pid: [`asker`]).
    Act {
        machine: String,
        action: Action,
        from: String,
    },
    /// Upgrade `machine` to this machine's mmrc (it runs in the background; the row shows
    /// its progress).
    Upgrade {
        machine: String,
    },
    /// Open a join code on this machine.
    Invite,
    /// Join the farm at `at` with join code `code`.
    Join {
        code: String,
        at: Vec<String>,
    },
    /// Join the farm a token names (at `at`, else the token's addresses).
    JoinToken {
        token: String,
        at: Vec<String>,
    },
    /// The members and the machines removed.
    Members,
    /// Remove `machine` from the farm.
    Remove {
        machine: String,
    },
    /// Leave the farm: this machine starts one of its own.
    Leave,
    /// Put removed `machine` back.
    Restore {
        machine: String,
    },
    /// Look for members at `at` too (`host:port`).
    AddAddress {
        at: String,
    },
    /// Make a token.
    TokenCreate {
        ephemeral: bool,
        expires_secs: Option<u64>,
    },
    /// Revoke the token whose id starts with `id`.
    TokenRevoke {
        id: String,
    },
    /// The live tokens.
    Tokens,
    /// Mark network `id` (else the one this machine is on) private or not.
    Network {
        private: bool,
        id: Option<String>,
    },
    /// The networks this machine is on and those the farm decided.
    Networks,
    /// Acknowledge the private-network joins.
    Ack,
    /// The farms nearby that offer to take this machine.
    Offers,
    /// Join the farm nearby with id `farm` (else the only one offering).
    JoinNearby {
        farm: Option<String>,
    },
    /// Set this machine's PIN (`None`: off).
    Pin {
        pin: Option<String>,
    },
    /// Prove `pin` to `machine`.
    PinEnter {
        machine: String,
        pin: String,
    },
}

/// The daemon's answer to a [`FarmControl`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum FarmControlReply {
    View(Box<book::FarmView>),
    Details(Box<Details>),
    Log(Vec<String>),
    Doctor(String),
    Done(String),
    Refused(String),
    Members(Vec<manage::MemberRow>),
    Tokens(Vec<manage::TokenRow>),
    Networks(Vec<nearby::NetworkRow>),
    Offers(Vec<nearby::Offer>),
}

/// This machine's name in the farm: its host name (a test daemon's own, under the test hooks).
pub fn host_name(hooks: &crate::daemon::hooks::Hooks) -> String {
    hooks
        .host()
        .unwrap_or_else(crate::remote::discovery::own_host)
}

/// The privacy rule for text that leaves this machine (summaries' problems, details' states,
/// the log, doctor): no user name and no full path, however the text words it.
/// The user part of paths goes ([`serve::redact`]), then a `user@` before a host, then every
/// absolute path is shortened to `…/<its last component>`.
pub fn scrub(text: &str) -> String {
    short_paths(&drop_user_at(&serve::redact(text)))
}

/// `text` without the `user@` of a `user@host` (ssh's errors name the account it used).
fn drop_user_at(text: &str) -> String {
    let user = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(k) = rest.find('@') {
        let (before, after) = (&rest[..k], &rest[k + 1..]);
        let start = before
            .char_indices()
            .rev()
            .find(|(_, c)| !user(*c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        if start < before.len() && after.starts_with(|c: char| c.is_alphanumeric()) {
            out.push_str(&before[..start]);
        } else {
            out.push_str(before);
            out.push('@');
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Shorten every absolute path in `text` to `…/<its last component>`: a `/` or `~/` that
/// starts the text or follows a space, a quote, a bracket, `=`, `,` or `;`, up to the next
/// space, quote or bracket (a trailing `:` or `.` is the sentence's).
pub fn short_paths(text: &str) -> String {
    const BEFORE: &[char] = &['"', '\'', '`', '(', '[', '{', '<', '=', ',', ';'];
    const AFTER: &[char] = &['"', '\'', '`', ')', ']', '}', '>', ',', ';'];
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let starts = prev.is_none_or(|p| p.is_whitespace() || BEFORE.contains(&p));
        let b = rest.as_bytes();
        let drive = b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
        let path = rest.starts_with('/')
            || rest.starts_with("\\\\")
            || rest.starts_with("~/")
            || rest.starts_with("~\\")
            || (drive && matches!(b[2], b'/' | b'\\'));
        if starts && path {
            let end = rest
                .find(|ch: char| ch.is_whitespace() || AFTER.contains(&ch))
                .unwrap_or(rest.len());
            let word = &rest[..end];
            let core = word.trim_end_matches([':', '.']);
            let tail = &word[core.len()..];
            let trimmed = core.trim_end_matches(['/', '\\']);
            let last = trimmed.rsplit(['/', '\\']).next().unwrap_or("");
            if trimmed.contains(['/', '\\']) && !last.is_empty() {
                out.push_str("…/");
                out.push_str(last);
                out.push_str(tail);
            } else {
                out.push_str(word);
            }
            prev = word.chars().last();
            rest = &rest[end..];
        } else {
            out.push(c);
            prev = Some(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// `machine:checkout-folder-name` for a checkout at `dir` (only its last component: the privacy
/// rule; on Windows `\` separates components too).
pub fn origin(machine: &str, dir: &str) -> String {
    let sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let folder = dir
        .trim_end_matches(sep)
        .rsplit(sep)
        .next()
        .filter(|f| !f.is_empty())
        .unwrap_or("?");
    format!("{machine}:{folder}")
}

/// The compact ARCH column for a host triple: `arm64 macOS`, `x86_64 Linux`.
pub fn arch_text(triple: &str) -> String {
    if triple.is_empty() {
        return "—".into();
    }
    let mut parts = triple.split('-');
    let arch = match parts.next().unwrap_or("") {
        "aarch64" | "arm64" | "arm64e" => "arm64",
        "riscv64gc" => "riscv64",
        "powerpc64le" => "ppc64le",
        a => a,
    };
    if arch.starts_with("wasm") {
        return arch.into();
    }
    let os = if triple.contains("-apple-darwin") {
        "macOS"
    } else if triple.contains("-apple-ios") {
        "iOS"
    } else if triple.contains("-android") {
        "Android"
    } else if triple.contains("-none") {
        "bare metal"
    } else if triple.contains("-linux") {
        "Linux"
    } else if triple.contains("-windows") {
        "Windows"
    } else if triple.contains("-freebsd") {
        "FreeBSD"
    } else {
        triple.rsplit('-').next().unwrap_or("?")
    };
    format!("{arch} {os}")
}

/// The ARCH column of a build for `targets`: the first, and how many more.
pub fn archs_text(targets: &[String]) -> String {
    let mut all: Vec<String> = Vec::new();
    for a in targets.iter().map(|t| arch_text(t)) {
        if !all.contains(&a) {
            all.push(a);
        }
    }
    match all.as_slice() {
        [] => "—".into(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    }
}

/// A duration as top shows it: `42s`, `4m12s`, `3h05m`, `2d03h`.
pub fn ago(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s if s < 86_400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d{:02}h", s / 86_400, (s % 86_400) / 3600),
    }
}

/// What machine `s` caches: `38G`, `2.4G+` while a store is still being counted.
pub fn cache(s: &Summary) -> String {
    let more = if s.cache_counting { "+" } else { "" };
    format!("{}{more}", bytes(s.cache_bytes))
}

/// Bytes as top shows them: `59G`, `6.1T`, `410M`.
pub fn bytes(b: u64) -> String {
    const K: f64 = 1024.0;
    let f = b as f64;
    let (v, u) = if f >= K * K * K * K {
        (f / (K * K * K * K), "T")
    } else if f >= K * K * K {
        (f / (K * K * K), "G")
    } else if f >= K * K {
        (f / (K * K), "M")
    } else if f >= K {
        (f / K, "K")
    } else {
        return format!("{b}B");
    };
    if v < 10.0 {
        format!("{v:.1}{u}")
    } else {
        format!("{v:.0}{u}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every platform in the width of its column.
    /// Jobs of other machines that hold no slot and wait for none move files; never more than
    /// it serves, whatever its own compiles do.
    #[test]
    fn jobs_that_move_files_are_told_apart() {
        let moving = |in_use, queued, local_jobs, served_jobs| {
            let s = Summary {
                slots_total: 12,
                slots_in_use: in_use,
                queued,
                local_jobs,
                served_jobs,
                ..Summary::default()
            };
            assert_eq!(s.slots_text(), format!("{in_use}/12"));
            s.moving_files()
        };
        assert_eq!(moving(0, 0, 0, 7), 7);
        assert_eq!(moving(10, 3, 0, 19), 6);
        assert_eq!(moving(12, 8, 20, 0), 0, "its own only");
        assert_eq!(moving(2, 0, 9, 3), 3, "at most those it serves");
        assert_eq!(moving(12, 0, 0, 3), 0, "compiles that take several");
        let s = Summary {
            slots_total: 12,
            slots_in_use: 10,
            slots_outside: 8,
            served_jobs: 5,
            ..Summary::default()
        };
        assert_eq!(s.moving_files(), 3, "8 are outside mmrc");
    }

    #[test]
    fn platforms_are_short_and_told_apart() {
        for (triple, short) in [
            ("aarch64-apple-darwin", "arm64 macOS"),
            ("aarch64-apple-ios-sim", "arm64 iOS"),
            ("x86_64-unknown-linux-musl", "x86_64 Linux"),
            ("riscv64gc-unknown-linux-gnu", "riscv64 Linux"),
            ("powerpc64le-unknown-linux-gnu", "ppc64le Linux"),
            ("aarch64-linux-android", "arm64 Android"),
            ("aarch64-pc-windows-msvc", "arm64 Windows"),
            ("wasm32-wasip1", "wasm32"),
            ("", "—"),
        ] {
            assert_eq!(arch_text(triple), short);
            assert!(short.chars().count() <= 14, "{short}");
        }
        assert_eq!(arch_text("thumbv7em-none-eabihf"), "thumbv7em bare metal");
        let two = ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"].map(String::from);
        assert_eq!(archs_text(&two), "x86_64 Linux");
        assert_eq!(archs_text(&[]), "—");
    }

    #[test]
    fn arch_column_names_cpu_and_os() {
        assert_eq!(arch_text("aarch64-apple-darwin"), "arm64 macOS");
        assert_eq!(arch_text("x86_64-unknown-linux-gnu"), "x86_64 Linux");
        assert_eq!(arch_text("aarch64-unknown-linux-musl"), "arm64 Linux");
        assert_eq!(arch_text("x86_64-apple-darwin"), "x86_64 macOS");
        assert_eq!(arch_text("riscv64gc-unknown-linux-gnu"), "riscv64 Linux");
        assert_eq!(arch_text(""), "—");
    }

    /// The privacy rule: only the checkout folder's name crosses machines.
    #[test]
    fn origin_keeps_only_the_folder_name() {
        assert_eq!(origin("mac", "/Users/someone/src/core"), "mac:core");
        assert_eq!(origin("mac", "/home/u/api/"), "mac:api");
        assert_eq!(origin("mac", ""), "mac:?");
    }

    #[test]
    fn paths_in_texts_are_shortened() {
        assert_eq!(
            short_paths("the storage folder /Volumes/x/mmrc is missing"),
            "the storage folder …/mmrc is missing"
        );
        assert_eq!(
            short_paths("/Users/a/.config/mmrc/config.toml: bad key"),
            "…/config.toml: bad key"
        );
        assert_eq!(short_paths("no paths / here"), "no paths / here");
        // Windows paths: a drive's, either separator, a share's.
        assert_eq!(short_paths(r"D:\clients\acme\app failed"), "…/app failed");
        assert_eq!(short_paths("in d:/work/app."), "in …/app.");
        assert_eq!(short_paths(r"share \\srv\proj\x"), "share …/x");
        assert_eq!(
            scrub(r#"rustc outside mmrc: CARGO_HOME="C:\Users\dave\.cargo""#),
            r#"rustc outside mmrc: CARGO_HOME="…/.cargo""#
        );
    }

    /// What leaves the machine carries no user name and no full path, however
    /// ssh words its error (quoted, in brackets, `user@host`).
    #[test]
    fn scrub_drops_user_names_and_paths() {
        assert_eq!(
            scrub("unreachable: alice@node-s.local: Permission denied (publickey)."),
            "unreachable: node-s.local: Permission denied (publickey)."
        );
        assert_eq!(
            scrub("Load key \"/Users/alice/.ssh/id_ed25519\": invalid format"),
            "Load key \"…/id_ed25519\": invalid format"
        );
        assert_eq!(
            scrub("unix_listener: cannot bind to path /Users/alice/.mmrc/f.sock: in use"),
            "unix_listener: cannot bind to path …/f.sock: in use"
        );
        assert_eq!(
            scrub("bad (/home/bob/x/config.toml)"),
            "bad (…/config.toml)"
        );
        assert_eq!(scrub("dir=/opt/rf/store, ok"), "dir=…/store, ok");
        assert_eq!(scrub("'/srv/a b'"), "'…/a b'");
        for same in [
            "no paths / here",
            "mmrc 1.0.0, newest 1.0.1",
            "peer node-s: 3 serve slots",
            "a@ b",
        ] {
            assert_eq!(scrub(same), same);
        }
        for t in [
            "x alice@node-s y /Users/alice/q",
            "bob@host.example.com refused [/home/bob]",
        ] {
            let s = scrub(t);
            assert!(!s.contains("alice") && !s.contains("bob"), "{s}");
        }
    }

    #[test]
    fn durations_and_bytes_read_short() {
        assert_eq!(ago(3), "3s");
        assert_eq!(ago(252), "4m12s");
        assert_eq!(ago(3 * 3600 + 300), "3h05m");
        assert_eq!(ago(2 * 86_400 + 3 * 3600), "2d03h");
        assert_eq!(bytes(59 << 30), "59G");
        assert_eq!(bytes(6_700_000_000_000), "6.1T");
        assert_eq!(bytes(512), "512B");
    }

    /// The messages are postcard with no platform in them; a summary from either OS
    /// decodes the same on the other (here: round-trips, and the encoding has no usize).
    #[test]
    fn summary_round_trips() {
        let s = Summary {
            node: [7; 16],
            host: "node-s".into(),
            host_triple: "x86_64-unknown-linux-gnu".into(),
            cpu: Some(41),
            cpu_cores: Some(vec![10, 90]),
            mem_total: Some(64 << 30),
            problems: vec![Problem {
                code: "disk_low".into(),
                text: "6 GB free".into(),
                fix: "mmrc clean".into(),
            }],
            ..Summary::default()
        };
        let b = postcard::to_stdvec(&s).unwrap();
        assert_eq!(postcard::from_bytes::<Summary>(&b).unwrap(), s);
        assert_eq!(s.relayed().cpu_cores, None);
        let r = FarmRequest::Act {
            action: Action::Slots {
                cores: Some(8),
                serve_slots: None,
            },
            by: "mac".into(),
            from: asker("mmrc top"),
        };
        let b = postcard::to_stdvec(&r).unwrap();
        assert_eq!(postcard::from_bytes::<FarmRequest>(&b).unwrap(), r);
    }
}
