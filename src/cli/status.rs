//! `mmrc status` and `mmrc stats`.

use super::{control, human_bytes};
use crate::config;
use crate::protocol::{BuildStatus, Control, ControlReply, Status, StorageStatus};
use anyhow::Context;
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn not_running(socket: &Path, e: &io::Error) -> anyhow::Error {
    if let Some(m) = super::version_mismatch(e) {
        return anyhow::anyhow!("{m}");
    }
    // A daemon that answered is running.
    if let Some(u) = e
        .get_ref()
        .and_then(|r| r.downcast_ref::<UnexpectedReply>())
    {
        return anyhow::anyhow!("{u}");
    }
    // Only nothing listening means no daemon. A daemon that accepted the
    // connection but did not answer in time (busy, or stuck) is running: starting or
    // installing one is the wrong advice.
    if !super::no_daemon(e) {
        let timed_out = matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        );
        return anyhow::anyhow!(
            "the daemon on {} did not answer ({e}){}. Try again shortly.",
            socket.display(),
            if timed_out {
                ": it is running but busy or stuck"
            } else {
                ""
            }
        );
    }
    anyhow::anyhow!(
        "daemon not reachable on {} ({e}). Start it with `mmrc daemon` or \
         `mmrc service install`.",
        socket.display()
    )
}

/// A reply that does not answer the query.
fn unexpected(r: &ControlReply) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        UnexpectedReply(format!("unexpected reply {r:?}")),
    )
}

/// What [`unexpected`] reports: the daemon answered, with the wrong reply.
#[derive(Debug)]
struct UnexpectedReply(String);

impl std::fmt::Display for UnexpectedReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnexpectedReply {}

/// The status of the daemon on `socket`.
pub(super) fn daemon_status(socket: &Path) -> io::Result<Status> {
    match control(socket, Control::Status)? {
        ControlReply::Status(s) => Ok(*s),
        other => Err(unexpected(&other)),
    }
}

/// The line `status` and `doctor` show for a config file the daemon could not use.
pub(super) fn config_error_line(e: &str) -> String {
    format!("ERROR {e} (using last good config)")
}

pub(super) fn status(json: bool) -> anyhow::Result<i32> {
    let paths = config::paths();
    status_at(&paths.socket, &paths.dir, json)
}

/// The daemon's status on `socket`, with the saving kept in state dir `dir` (as last saved:
/// up to the daemon's save period old).
fn status_at(socket: &Path, dir: &Path, json: bool) -> anyhow::Result<i32> {
    let s = daemon_status(socket).map_err(|e| not_running(socket, &e))?;
    let saved = crate::daemon::saved::Saved::open(dir).figures();
    let own = own_problems(socket);
    if json {
        let mut v = serde_json::to_value(&s)?;
        if let Some(o) = v.as_object_mut() {
            o.insert("saved".into(), saved_json(&saved));
            o.insert("problems".into(), serde_json::to_value(&own)?);
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    print!("{}", problem_lines(&own, &s));
    print!("{}", status_report(socket, &s));
    println!("{}", saved_line(&saved));
    Ok(0)
}

/// What is wrong on this machine now, as its row of `mmrc top` has it (none if the daemon
/// doesn't say).
fn own_problems(socket: &Path) -> Vec<crate::farm::Problem> {
    use crate::farm::{FarmControl, FarmControlReply, book::Link};
    let Ok(ControlReply::Farm(FarmControlReply::View(v))) =
        control(socket, Control::Farm(FarmControl::View))
    else {
        return Vec::new();
    };
    (v.rows.into_iter())
        .find(|r| r.link == Link::Me)
        .map(|r| r.summary.problems)
        .unwrap_or_default()
}

/// The problems `own` in lines, but for those the report of `s` has a line for.
fn problem_lines(own: &[crate::farm::Problem], s: &Status) -> String {
    const TOLD: [&str; 4] = ["config", "storage_missing", "storage_hung", "wrapper_drift"];
    let lines: String = (own.iter())
        .filter(|p| !TOLD.contains(&p.code.as_str()))
        .filter(|p| s.farm_problems.iter().all(|q| q.code != p.code))
        .map(|p| {
            let kind = if p.is_notice() { "note" } else { "problem" };
            format!("{kind:<11}{}. {}\n", p.text, crate::farm::capital(&p.fix))
        })
        .collect();
    super::farm_printable(&lines)
}

/// `saved      saved today 44m · lifetime 239 days`.
fn saved_line(f: &crate::daemon::saved::Figures) -> String {
    format!(
        "saved      {}",
        crate::farm::view::saved_text(f.today_ms.div_ceil(1000), f.total_ms.div_ceil(1000))
    )
}

/// The saving as `status --json` gives it, with its start date (`since`: seconds since the
/// epoch, 0 before the first saving).
fn saved_json(f: &crate::daemon::saved::Figures) -> serde_json::Value {
    serde_json::json!({
        "today_ms": f.today_ms,
        "total_ms": f.total_ms,
        "since": f.since,
        "since_date": crate::daemon::saved::date(f.since),
    })
}

/// Milliseconds since the epoch, now.
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// How long before `now_ms` `then_ms` was: `12 s`, `3 min`, `5 h` or `2 days`.
pub(super) fn ago(now_ms: u64, then_ms: u64) -> String {
    let s = now_ms.saturating_sub(then_ms) / 1000;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86_400 => format!("{} h", s / 3600),
        _ => format!("{} days", s / 86_400),
    }
}

/// `linking`, or what it is before the peer answered.
pub(super) fn linking_or_unknown(linking: &str) -> &str {
    if linking.is_empty() {
        "unknown until connected"
    } else {
        linking
    }
}

/// A peer's learned job costs as `status` shows them: `a job costs 0.40 s + its bytes at
/// 110 MB/s, compiles at 1.25× this machine's time` (`1.9 GB/s` from 1 GB/s, `0.7 MB/s`
/// below 10); `None` before its first job.
pub(super) fn costs_text(c: &crate::protocol::PeerCosts) -> Option<String> {
    let fixed = c.fixed_ms?;
    let mut t = format!("a job costs {:.2} s", fixed as f64 / 1000.0);
    match c.bandwidth {
        Some(b) if b >= 1_000_000_000 => {
            t.push_str(&format!(" + its bytes at {:.1} GB/s", b as f64 / 1e9));
        }
        Some(b) => {
            let rate = crate::remote::job_client::mb_per_s(b as f64);
            t.push_str(&format!(" + its bytes at {rate}"));
        }
        None => {}
    }
    if let Some(s) = c.speed_permille {
        t.push_str(&format!(
            ", compiles at {:.2}× this machine's time",
            s as f64 / 1000.0
        ));
    }
    Some(t)
}

/// What `status` says under a peer's line: the link its jobs go over and what a job there
/// costs, as far as known.
fn about(p: &crate::protocol::PeerStatus) -> Option<String> {
    let link = p.link.as_deref().map(|l| match &p.vpn {
        Some(v) if l == "vpn" && v != "vpn" => format!("vpn ({v})"),
        _ => crate::remote::transport::Route::shown(l),
    });
    let all: Vec<String> = link.into_iter().chain(costs_text(&p.costs)).collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// What peer `p` lends of its slots. One that is busy with its own work lends none and has none
/// free: it is not idle.
fn lends(p: &crate::protocol::PeerStatus) -> String {
    let (lent, all) = (p.slots_in_use, p.slots_total);
    let free = match (p.slots_free, p.own_waiting) {
        _ if all == 0 => return "lends no slots".into(),
        (0, 0) => "none free".into(),
        (0, n) => format!("none free ({n} of its own compiles wait)"),
        (n, _) => format!("{n} free"),
    };
    format!("lends {lent} of {all} slots, {free}")
}

/// Maintenance events `status` shows (the newest).
const MAINTENANCE_SHOWN: usize = 5;

/// The part of `status`: the VPNs this machine is on, a line per peer, then what the daemon
/// did on its own lately.
fn remote_lines(s: &Status, now_ms: u64) -> String {
    let mut r = String::new();
    for v in &s.vpns {
        r.push_str(&format!("vpn        {v}\n"));
    }
    for p in &s.peers {
        let targets = if p.targets.is_empty() {
            String::new()
        } else {
            format!(", targets {}", p.targets.join(" "))
        };
        r.push_str(&format!(
            "peer       {}: {}, {}, {} cores, toolchain {}{targets}, \
             linking {}, running {}, {} compiled, {} fell back, sent {}, received {}\n",
            p.host,
            p.state,
            lends(p),
            p.cores,
            p.toolchain,
            linking_or_unknown(&p.linking),
            p.running,
            p.compiles,
            p.fallbacks,
            moved(p.bytes_sent, p.plain_sent),
            moved(p.bytes_received, p.plain_received),
        ));
        if let Some(l) = p.level {
            r.push_str(&format!(
                "           {}: asks for its outputs {}\n",
                p.host,
                if l == 0 {
                    "raw".to_string()
                } else {
                    format!("at zstd {l}")
                }
            ));
        }
        if p.paths.len() > 1 || p.paths.iter().any(|x| x.degraded.is_some()) {
            for x in &p.paths {
                let rtt = x.rtt_p90_us.map_or_else(
                    || "no round trip yet".to_string(),
                    |us| format!("{:.1} ms", us as f64 / 1000.0),
                );
                r.push_str(&format!(
                    "           {}: {} {} ({rtt}{}){}\n",
                    p.host,
                    if x.active { "via" } else { "or" },
                    x.at,
                    if x.kind.is_empty() {
                        String::new()
                    } else {
                        format!(", {}", x.kind)
                    },
                    x.degraded
                        .as_ref()
                        .map_or_else(String::new, |d| format!(": passed over, {d}"))
                ));
            }
        }
        if let Some(a) = about(p) {
            r.push_str(&format!("           {}: {a}\n", p.host));
        }
        if !p.crossing.is_empty() && !p.crossing.ends_with("(the same host)") {
            r.push_str(&format!("           {}: takes {}\n", p.host, p.crossing));
        }
    }
    let skip = s.maintenance.len().saturating_sub(MAINTENANCE_SHOWN);
    for m in &s.maintenance[skip..] {
        r.push_str(&format!(
            "recent     {}, {} ago\n",
            m.what,
            ago(now_ms, m.unix_ms)
        ));
    }
    r.push_str(&bound_lines(&s.bound_crates));
    r
}

/// How many bound crates `status` names.
const BOUND_SHOWN: usize = 5;

/// `status`'s lines for crates whose outputs hold their checkout's or target dir's path: the
/// newest [`BOUND_SHOWN`], then how many more.
fn bound_lines(bound: &[crate::protocol::BoundCrate]) -> String {
    let mut r = String::new();
    for c in bound.iter().take(BOUND_SHOWN) {
        let cause = c
            .cause
            .as_deref()
            .map(|c| format!(" ({})", super::farm_printable(c)))
            .unwrap_or_default();
        r.push_str(&format!(
            "bound      {} in {} holds its checkout's or target dir's path{cause}: it and its \
             dependents are shared with no other worktree or target dir\n",
            c.krate,
            c.package.display()
        ));
    }
    if bound.len() > BOUND_SHOWN {
        r.push_str(&format!(
            "           and {} more such crates\n",
            bound.len() - BOUND_SHOWN
        ));
    }
    r
}

/// What `mmrc status` prints.
fn status_report(socket: &Path, s: &Status) -> String {
    status_report_at(socket, s, now_ms(), service_elsewhere(socket))
}

/// [`status_report`] at `now_ms`; `elsewhere`: [`service_elsewhere`]. Text from other
/// machines in it can't drive the terminal ([`super::farm_printable`]).
fn status_report_at(socket: &Path, s: &Status, now_ms: u64, elsewhere: bool) -> String {
    let mut r = String::new();
    if let Some(e) = &s.config_error {
        r.push_str(&format!("config: {}\n", config_error_line(e)));
    }
    for p in &s.farm_problems {
        r.push_str(&format!(
            "farm: {}. {}\n",
            p.text,
            crate::farm::capital(&p.fix)
        ));
    }
    for n in &s.farm_notes {
        r.push_str(&format!("farm: {n}\n"));
    }
    r.push_str(&format!(
        "daemon     running on {} (pid {}, {})\n",
        socket.display(),
        s.pid,
        s.build
    ));
    r.push_str(&format!(
        "slots      {} of {} in use{}{}{}\n",
        s.slots_in_use,
        s.slots_total,
        if s.slots_outside > 0 {
            format!(" ({} outside mmrc)", s.slots_outside)
        } else {
            String::new()
        },
        // Stopped (Ctrl-Z): apart, their tokens back in the pool.
        if s.slots_stopped > 0 {
            format!(", {} stopped", s.slots_stopped)
        } else {
            String::new()
        },
        if s.waiting > 0 {
            format!(", {} waiting", s.waiting)
        } else {
            String::new()
        }
    ));
    if !s.slots_follow_rustc {
        r.push_str("           no process watcher: a slot ends with its wrapper, not its rustc\n");
    }
    for line in degraded(s) {
        r.push_str(&format!("           {line}\n"));
    }
    r.push_str(&format!("in flight  {} compile(s)\n", s.flights.len()));
    for f in &s.flights {
        r.push_str(&format!(
            "           {}  {} follower(s)\n",
            f.key.chars().take(16).collect::<String>(),
            f.followers
        ));
    }
    for b in &s.builds {
        r.push_str(&format!(
            "build      {} (target {}): {} running, {} queued, {} following, {} remote{}, \
             longest wait {} s\n",
            b.dir.display(),
            b.target_dir.display(),
            b.running.len(),
            b.queued.len(),
            b.following.len(),
            b.remote.len(),
            if b.waiting.is_empty() {
                String::new()
            } else {
                format!(", {} waiting for a chosen machine", b.waiting.len())
            },
            b.oldest_wait_secs
        ));
        for l in kept_lines(&b.kept) {
            r.push_str(&format!("           {l}\n"));
        }
    }
    let counting = match s.storage.cache_counting {
        true => " so far (still counting, already in use)",
        false => "",
    };
    r.push_str(&format!(
        "store      {}{counting}\n",
        human_bytes(s.store_bytes)
    ));
    if let Some(l) = scripts_line(&s.build_scripts) {
        r.push_str(&format!("scripts    {l}\n"));
    }
    r.push_str(&format!("storage    {}\n", storage_line(&s.storage)));
    for l in storage_notes(&s.storage, &s.plain_copy_mounts) {
        r.push_str(&format!("           {l}\n"));
    }
    if s.swap_total > 0 {
        r.push_str(&format!(
            "swap       {} of {} in use\n",
            human_bytes(s.swap_used),
            human_bytes(s.swap_total)
        ));
    }
    if let Some(d) = &s.wrapper_drift {
        r.push_str(&format!("wrapper    {}\n", drift_line(d)));
    }
    if let Some(note) = service_note(s.started_by_service, elsewhere) {
        r.push_str(&format!("service    {note}\n"));
    }
    if let Some(p) = &s.placement {
        r.push_str(&format!("placement  {p}\n"));
    }
    if let Some(e) = crate::protocol::accuracy_line(&s.estimates) {
        r.push_str(&format!("estimates  {e}\n"));
    }
    r.push_str(&rule_lines(&s.rules));
    r.push_str(&remote_lines(s, now_ms));
    super::farm_printable(&r)
}

/// Queued crates kept off the peers shown at most per build.
const KEPT_SHOWN: usize = 8;

/// Why queued crates were not sent to a peer, one line each: `serde: not sent: here 2.1 s +
/// wait 3.0 s + slack 0.0 s vs studio 6.2 s`, the first [`KEPT_SHOWN`], then how many more.
fn kept_lines(kept: &[(String, String)]) -> Vec<String> {
    let mut v: Vec<String> = (kept.iter().take(KEPT_SHOWN))
        .map(|(k, why)| format!("{k}: not sent: {why}"))
        .collect();
    if kept.len() > KEPT_SHOWN {
        v.push(format!("and {} more not sent", kept.len() - KEPT_SHOWN));
    }
    v
}

/// Build-script runs restored and run: `12 restored (3 from peers), 4 ran, 2 verified`;
/// `None` before any.
fn scripts_line(c: &crate::protocol::ScriptCounts) -> Option<String> {
    if c.hits + c.remote_hits + c.misses == 0 {
        return None;
    }
    let peers = if c.remote_hits > 0 {
        format!(" ({} from peers)", c.remote_hits)
    } else {
        String::new()
    };
    Some(format!(
        "{} restored{peers}, {} ran, {} verified",
        c.hits + c.remote_hits,
        c.misses,
        c.verified
    ))
}

/// The placement rules in force and what waits for a chosen machine (`mmrc send` says
/// more).
fn rule_lines(r: &crate::placement::live::Report) -> String {
    let mut out = String::new();
    for v in r.machine.iter().chain(&r.dirs) {
        let scope = match &v.scope {
            crate::placement::rule::Scope::Machine => "this machine".to_string(),
            crate::placement::rule::Scope::Dir(d) => d.display().to_string(),
        };
        let until = v.until_text.as_deref().unwrap_or("changed");
        out.push_str(&format!("rule       {scope}: {} until {until}\n", v.what));
    }
    let mut seen: Vec<String> = Vec::new();
    for w in &r.waiting {
        let line = format!("{}: {}", w.machines, w.cause.said_of(&w.machines));
        if !seen.contains(&line) {
            seen.push(line);
        }
    }
    if !r.waiting.is_empty() {
        out.push_str(&format!(
            "waiting    {} for a chosen machine ({}). `mmrc send release` compiles them here\n",
            r.waiting.len(),
            seen.join(", ")
        ));
    }
    let stayed: u64 = r.stayed.iter().map(|(_, n)| n).sum();
    if stayed > 0 {
        out.push_str(&format!(
            "           {stayed} ran here anyway: they cannot leave this machine\n"
        ));
    }
    out
}

/// `n` with a comma every three digits: `1,204`.
fn thousands(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The storage line of `status` and `doctor`: `cache 38 of 102 GiB (auto), 412 GiB free;
/// tidied 23.4 GiB this week (3 dirs, 1,204 units)`, and `, tidying off` with `tidy = false`.
pub(super) fn storage_line(st: &StorageStatus) -> String {
    let gb = |b: u64| b >> 30;
    let mut r = format!(
        "cache {}{} of {} GiB ({})",
        gb(st.cache_bytes),
        if st.cache_counting { "+" } else { "" },
        gb(st.cache_budget),
        match (&st.usage, st.auto) {
            (Some(_), _) => "storage budget",
            (None, true) => "auto",
            (None, false) => "set",
        }
    );
    if let Some(f) = st.free_bytes {
        r.push_str(&format!(", {} GiB free", gb(f)));
    }
    r.push_str(&format!(
        ", tidied {:.1} GiB this week ({} dirs, {} units)",
        st.week_bytes as f64 / (1u64 << 30) as f64,
        thousands(st.week_dirs),
        thousands(st.week_units)
    ));
    if !st.tidy {
        r.push_str(", tidying off");
    }
    r
}

/// Encryption at rest, in a line, when there is something to say: the cache key can't be had
/// (with what that does), or the store is encrypted or being converted.
pub(super) fn encryption_line(st: &StorageStatus) -> Option<String> {
    if let Some(why) = &st.key_problem {
        let writes = if st.encrypt {
            ", and nothing new is cached,"
        } else {
            ""
        };
        let fix = if cfg!(target_os = "macos") {
            " (the login Keychain must be unlocked, and allow this mmrc to read the item \
             \"mmrc cache key\")"
        } else {
            ""
        };
        return Some(format!(
            "{why}: encrypted cache entries miss{writes} until it can be read{fix}"
        ));
    }
    match (st.encrypt, st.converting) {
        (true, false) => Some("on: the store is encrypted with this machine's key".into()),
        (true, true) => Some("on: encrypting the store in the background".into()),
        (false, true) => Some("off: decrypting the store in the background".into()),
        (false, false) => None,
    }
}

/// The storage folder and what is wrong with where things are kept,
/// a line each: the folder; that it is missing; bytes copied between drives this week (to
/// target dirs on `mounts`) with the one-line fix; encryption at rest.
pub(super) fn storage_notes(st: &StorageStatus, mounts: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(e) = encryption_line(st) {
        out.push(format!("encryption {e}"));
    }
    if let Some(u) = &st.usage {
        out.push(format!("budget {}", u.line()));
    }
    if let Some(f) = &st.folder {
        out.push(if st.folder_missing && st.drive_hung_secs.is_none() {
            format!(
                "folder {} is missing (its drive unplugged?, or a move `mmrc setup` has \
                 not finished): compiles run uncached until it is back",
                f.display()
            )
        } else {
            format!("folder {}", f.display())
        });
    }
    if let Some(s) = st.drive_hung_secs {
        out.push(format!(
            "the storage's drive has not answered for {s} s: compiles run uncached until it \
             does ({})",
            crate::daemon::drive::hint()
        ));
    }
    // Only with a drive the copies went to, which the fix names.
    if st.copied_week_bytes > 0
        && let Some(m) = mounts.first()
    {
        let on: Vec<String> = mounts.iter().map(|m| m.display().to_string()).collect();
        let on = format!(" (target dirs on {})", on.join(", "));
        out.push(format!(
            "{} copied between drives this week instead of cloned{on}. Fix: `mmrc setup \
             --build-dir` (builds on the store's drive), or add to the config file:",
            crate::notice::gib(st.copied_week_bytes)
        ));
        out.extend(store_block(&m.display().to_string()));
    }
    out
}

/// The config that gives the drive mounted at `mount` a store of its own, on lines of its
/// own, as TOML needs it.
pub(super) fn store_block(mount: &str) -> [String; 3] {
    [
        "  [[store]]".into(),
        format!("  mount = {}", toml_str(mount)),
        format!("  root = {}", toml_str(&format!("{mount}/.mmrc-store"))),
    ]
}

/// `s` as a TOML basic string.
fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// What `status` and `doctor` say of a daemon its service didn't start.
pub(super) const NOT_FROM_SERVICE: &str = "daemon not started by its service: run mmrc setup";

/// What they say instead when the installed service is for another socket: this daemon
/// (another `MMRC_DIR` or `MMRC_SOCKET`) runs on demand, and `mmrc setup` here
/// would move the user's one service to it rather than fix anything.
pub(super) const ON_DEMAND_ELSEWHERE: &str = "daemon started on demand: the installed service is \
     for another socket (another MMRC_DIR or MMRC_SOCKET)";

/// What admission runs without, one line each: status and doctor say it.
pub(super) fn degraded(s: &Status) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(why) = &s.jobserver_off {
        v.push(format!(
            "machine jobserver: off ({why}): concurrent builds' codegen threads are not bounded \
             together"
        ));
    }
    if s.liveness_off {
        v.push(
            "liveness: off (its thread did not start). The next compile tries again. Until then a \
             stopped rustc keeps its slot, a stalled leader is not demoted"
                .to_string(),
        );
    }
    v
}

/// Whether a service is installed, but for another socket than `socket`.
pub(super) fn service_elsewhere(socket: &Path) -> bool {
    crate::service::installed() && !crate::service::serves(socket)
}

/// The service line for a daemon (`None` if its service started it): [`NOT_FROM_SERVICE`],
/// or [`ON_DEMAND_ELSEWHERE`] when the installed service is for another socket (`elsewhere`,
/// [`service_elsewhere`]).
pub(super) fn service_note(started_by_service: bool, elsewhere: bool) -> Option<&'static str> {
    match (started_by_service, elsewhere) {
        (true, _) => None,
        (false, true) => Some(ON_DEMAND_ELSEWHERE),
        (false, false) => Some(NOT_FROM_SERVICE),
    }
}

/// What `status` and `doctor` say of wrapper drift `d` (`<configured> vs <daemon>`).
pub(super) fn drift_line(d: &str) -> String {
    format!("cargo's build.rustc-wrapper is not this daemon's binary ({d}): run mmrc setup")
}

/// Janitor events `status --here` shows (the newest).
const JANITOR_SHOWN: usize = 5;

/// What `mmrc status --here` reports, also as `--json`.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Here {
    /// The directory asked about.
    pub here: PathBuf,
    /// Why the daemon did not answer, if it did not.
    pub daemon_error: Option<String>,
    /// Builds in the daemon now whose checkout or target dir `here` is in.
    pub builds: Vec<BuildStatus>,
    /// Compiles in this checkout that ran without the daemon today (since local midnight), by
    /// reason.
    pub fallbacks_today: u64,
    pub fallback_reasons: std::collections::BTreeMap<String, u64>,
    /// The janitor's last reclaimed target dirs (`<dir>/janitor.jsonl`), oldest first.
    pub janitor: Vec<JanitorLine>,
}

/// One line of `<dir>/janitor.jsonl`: the janitor's own event type, so the two never drift
/// apart (a copy that did would have shown nothing).
pub type JanitorLine = crate::daemon::janitor::JanitorEvent;

/// `p` resolved where it exists (the daemon and cargo may spell a dir through a symlink).
fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Is `here` in `dir`?
fn inside(here: &Path, dir: &Path) -> bool {
    !dir.as_os_str().is_empty() && (here.starts_with(dir) || canon(here).starts_with(canon(dir)))
}

/// The last `n` lines of `<dir>/janitor.jsonl` (read from its last 64 KiB).
fn janitor_tail(dir: &Path, n: usize) -> Vec<JanitorLine> {
    use std::io::{Read, Seek};
    let Ok(mut f) = std::fs::File::open(dir.join(crate::daemon::janitor::JANITOR_LOG)) else {
        return Vec::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    let from = len.saturating_sub(64 << 10);
    let mut bytes = Vec::new();
    if f.seek(io::SeekFrom::Start(from)).is_err() || f.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let lines: Vec<JanitorLine> = bytes
        .split(|&c| c == b'\n')
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

/// `status --here` for directory `here`: the daemon's builds there (if it answers), this
/// checkout's fallbacks today and the janitor's last events.
fn here_of(paths: &config::Paths, here: &Path) -> Here {
    let (builds, daemon_error) = match daemon_status(&paths.socket) {
        Ok(s) => (
            s.builds
                .into_iter()
                .filter(|b| inside(here, &b.dir) || inside(here, &b.target_dir))
                .collect(),
            None,
        ),
        Err(e) => (Vec::new(), Some(not_running(&paths.socket, &e).to_string())),
    };
    let midnight =
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(crate::daemon::saved::today_start());
    let t = crate::wrapper::events::tally_under(&paths.dir, midnight, &canon(here));
    Here {
        here: here.to_path_buf(),
        daemon_error,
        builds,
        fallbacks_today: t.fallbacks,
        fallback_reasons: t.reasons,
        janitor: janitor_tail(&paths.dir, JANITOR_SHOWN),
    }
}

pub(super) fn here(json: bool) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir().context("the current directory")?;
    let h = here_of(&config::paths(), &cwd);
    if json {
        println!("{}", serde_json::to_string_pretty(&h)?);
    } else {
        print!("{}", here_report(&h, now_ms()));
    }
    Ok(0)
}

/// What `mmrc status --here` prints at `now_ms`: per state, what it means and what to do.
/// Names from other machines in it can't drive the terminal ([`super::farm_printable`]).
fn here_report(h: &Here, now_ms: u64) -> String {
    let mut r = String::new();
    if let Some(e) = &h.daemon_error {
        r.push_str(&format!("daemon     {e}\n"));
    } else if h.builds.is_empty() {
        r.push_str(&format!(
            "builds     none of {} in the daemon now\n",
            h.here.display()
        ));
    }
    for b in &h.builds {
        r.push_str(&format!(
            "build      {} (target {})\n",
            b.dir.display(),
            b.target_dir.display()
        ));
        if !b.running.is_empty() {
            r.push_str(&format!(
                "  running  {}: nothing to do\n",
                b.running.join(", ")
            ));
        }
        if !b.queued.is_empty() {
            r.push_str(&format!(
                "  queued   {} (longest wait {} s): nothing to do. They will proceed. Avoid \
                 starting more builds in parallel\n",
                b.queued.join(", "),
                b.oldest_wait_secs
            ));
        }
        for (k, leader) in &b.following {
            r.push_str(&format!(
                "  follows  {k}: an identical compile led by {}. Nothing to do. Do not cancel it\n",
                leader.display()
            ));
        }
        for (k, machines) in &b.waiting {
            r.push_str(&format!(
                "  waiting  {k} for {machines}, as placement says: nothing to do. `mmrc send \
                 release` compiles waiting units here\n"
            ));
        }
        for (k, peer) in &b.remote {
            r.push_str(&format!(
                "  remote   {k} compiling on {peer}: nothing to do\n"
            ));
        }
    }
    if h.fallbacks_today > 0 {
        let reasons: Vec<String> = h
            .fallback_reasons
            .iter()
            .map(|(k, n)| format!("{k} {n}"))
            .collect();
        r.push_str(&format!(
            "fallbacks  {} compile(s) here ran without the daemon today ({}): nothing to do. \
             mmrc retries the daemon on every compile. `mmrc doctor` says why\n",
            h.fallbacks_today,
            reasons.join(", ")
        ));
    } else {
        r.push_str("fallbacks  none here today\n");
    }
    for j in &h.janitor {
        if j.units > 0 {
            r.push_str(&format!(
                "janitor    pruned {} superseded units in {} ({}), {} ago\n",
                thousands(j.units),
                j.dir.display(),
                human_bytes(j.bytes),
                ago(now_ms, j.at_unix_ms)
            ));
            continue;
        }
        r.push_str(&format!(
            "janitor    reclaimed {} ({}, {}), {} ago\n",
            j.dir.display(),
            human_bytes(j.bytes),
            j.why,
            ago(now_ms, j.at_unix_ms)
        ));
    }
    super::farm_printable(&r)
}

pub(super) fn stats() -> anyhow::Result<i32> {
    stats_at(&config::paths())
}

/// The daemon's counters; if no daemon runs, the last saved ones (a file that holds none, cut
/// short or damaged, counts as nothing saved). A daemon of another version, or one that does
/// not answer in time, is an error, not a reason to show stale counters.
fn stats_at(paths: &config::Paths) -> anyhow::Result<i32> {
    stats_within(paths, super::CONTROL_TIMEOUT)
}

fn stats_within(paths: &config::Paths, timeout: std::time::Duration) -> anyhow::Result<i32> {
    match super::control_within(&paths.socket, Control::Stats, timeout) {
        Ok(ControlReply::Stats(v)) => {
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(0)
        }
        Ok(other) => Err(unexpected(&other).into()),
        Err(e) if !super::no_daemon(&e) => Err(not_running(&paths.socket, &e)),
        Err(e) => {
            let saved = paths.dir.join("stats.json");
            let Ok(text) = std::fs::read_to_string(&saved) else {
                return Err(not_running(&paths.socket, &e));
            };
            let v: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(why) => {
                    eprintln!("mmrc: no saved counters in {}: {why}", saved.display());
                    return Err(not_running(&paths.socket, &e));
                }
            };
            eprintln!(
                "mmrc: daemon not running. Last saved counters from {}",
                saved.display()
            );
            println!("{}", serde_json::to_string_pretty(&v)?);
            Ok(0)
        }
    }
}

/// `wire` bytes, with the plaintext they carried when that is larger: `12.0 MB (60.0 MB
/// plain)`.
fn moved(wire: u64, plain: u64) -> String {
    // The wire also carries each job's description and framing: the plain size shows only
    // when compression and references made the wire smaller than it.
    if plain <= wire {
        human_bytes(wire)
    } else {
        format!("{} ({} plain)", human_bytes(wire), human_bytes(plain))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Channel, Hello};

    /// A slow link's speed keeps a decimal: under 1 MB/s it is not `0 MB/s`.
    #[test]
    fn a_slow_link_has_a_speed() {
        let of = |bandwidth| {
            let c = crate::protocol::PeerCosts {
                fixed_ms: Some(400),
                bandwidth: Some(bandwidth),
                speed_permille: None,
            };
            costs_text(&c).unwrap()
        };
        assert_eq!(of(700_000), "a job costs 0.40 s + its bytes at 0.7 MB/s");
        assert_eq!(of(9_960_000), "a job costs 0.40 s + its bytes at 10 MB/s");
        assert_eq!(of(52_000_000), "a job costs 0.40 s + its bytes at 52 MB/s");
        assert_eq!(
            of(1_900_000_000),
            "a job costs 0.40 s + its bytes at 1.9 GB/s"
        );
    }

    #[test]
    fn scripts_line_counts_runs() {
        let mut c = crate::protocol::ScriptCounts::default();
        assert_eq!(scripts_line(&c), None);
        c.hits = 9;
        c.remote_hits = 3;
        c.misses = 4;
        c.verified = 2;
        assert_eq!(
            scripts_line(&c).unwrap(),
            "12 restored (3 from peers), 4 ran, 2 verified"
        );
    }

    fn mismatch_message() -> String {
        format!(
            "daemon b99 (protocol 99) differs from this mmrc {}",
            Hello::ours(Channel::Local)
        )
    }

    /// `status` against a daemon of another version fails (exit 1 in `cli::main`) with both
    /// versions named.
    #[test]
    fn bound_crates_listed_newest_first() {
        let c = |k: &str, cause: Option<&str>| crate::protocol::BoundCrate {
            krate: k.into(),
            package: PathBuf::from(format!("/w/{k}")),
            cause: cause.map(Into::into),
        };
        assert_eq!(bound_lines(&[]), "");
        let one = bound_lines(&[c("a", Some("src/lib.rs:3: x"))]);
        assert_eq!(
            one,
            "bound      a in /w/a holds its checkout's or target dir's path (src/lib.rs:3: x): \
             it and its dependents are shared with no other worktree or target dir\n"
        );
        let many: Vec<_> = (0..7).map(|i| c(&format!("c{i}"), None)).collect();
        let r = bound_lines(&many);
        assert_eq!(r.lines().count(), 6);
        assert!(
            r.lines()
                .next()
                .unwrap()
                .starts_with("bound      c0 in /w/c0 holds")
        );
        assert_eq!(r.lines().last(), Some("           and 2 more such crates"));
    }

    #[test]
    fn status_reports_version_mismatch() {
        let d = tempfile::tempdir().unwrap();
        let sock = d.path().join("d.sock");
        crate::cli::fake::mismatched(&sock);
        for json in [false, true] {
            let e = status_at(&sock, d.path(), json).unwrap_err();
            assert_eq!(e.to_string(), mismatch_message());
        }
    }

    /// A config error comes first, as `config: ERROR <path>:<line>:<col>: <message> (using
    /// last good config)`.
    #[test]
    fn status_report_leads_with_config_error() {
        let mut s = Status {
            pid: 7,
            build: "b1".into(),
            protocol: crate::protocol::PROTOCOL_VERSION,
            started_by: crate::protocol::StartedBy::Foreground,
            config_file: "/c.toml".into(),
            config_error: None,
            slots_total: 4,
            slots_in_use: 1,
            waiting: 0,
            flights: vec![crate::protocol::FlightStatus {
                key: "0123456789abcdef0123".into(),
                followers: 2,
            }],
            stores: Vec::new(),
            store_bytes: 2048,
            pool_bytes: None,
            peers: Vec::new(),
            queue: Vec::new(),
            slots_follow_rustc: true,
            swap_used: 0,
            swap_total: 0,
            wrapper_drift: None,
            started_by_service: true,
            maintenance: Vec::new(),
            plain_copy_mounts: Vec::new(),
            last_unknown_flag: None,
            slots_stopped: 0,
            slots_outside: 0,
            builds: Vec::new(),
            storage: Default::default(),
            jobserver_off: None,
            liveness_off: false,
            placement: None,
            farm_problems: Vec::new(),
            farm_notes: Vec::new(),
            vpns: Vec::new(),
            estimates: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            build_scripts: Default::default(),
        };
        let sock = Path::new("/rf/d.sock");
        assert_eq!(
            status_report(sock, &s),
            "daemon     running on /rf/d.sock (pid 7, b1)\n\
             slots      1 of 4 in use\n\
             in flight  1 compile(s)\n\
             \x20          0123456789abcdef  2 follower(s)\n\
             store      2.0 KiB\n\
             storage    cache 0 of 0 GiB (set), tidied 0.0 GiB this week (0 dirs, 0 units), \
             tidying off\n"
        );
        s.flights[0].key = "aaaaaaaaaaaaaaa\u{e9}b".into();
        assert!(
            status_report(sock, &s).contains("           aaaaaaaaaaaaaaa\u{e9}  2 follower(s)\n")
        );
        s.flights[0].key = "short".into();
        assert!(status_report(sock, &s).contains("           short  2 follower(s)\n"));
        s.peers = vec![crate::protocol::PeerStatus {
            host: "box".into(),
            state: "incompatible: no\u{1b}]52;c;aGk=\u{7}".into(),
            toolchain: "ready\u{1b}[2J".into(),
            ..crate::protocol::PeerStatus::default()
        }];
        let r = status_report(sock, &s);
        assert!(!r.contains(['\u{1b}', '\u{7}']), "{r:?}");
        assert!(
            r.contains("peer       box: incompatible: no?]52;c;aGk=?, "),
            "{r}"
        );
        s.peers = Vec::new();
        s.waiting = 3;
        assert!(status_report(sock, &s).contains("slots      1 of 4 in use, 3 waiting\n"));
        s.slots_stopped = 2;
        assert!(
            status_report(sock, &s).contains("slots      1 of 4 in use, 2 stopped, 3 waiting\n")
        );
        s.slots_stopped = 0;
        s.slots_outside = 1;
        assert!(
            status_report(sock, &s)
                .contains("slots      1 of 4 in use (1 outside mmrc), 3 waiting\n")
        );
        s.slots_outside = 0;
        s.wrapper_drift = Some("/x/mmrc vs /y/mmrc".into());
        s.started_by_service = false;
        let r = status_report_at(sock, &s, 0, false);
        assert!(
            r.ends_with(
                "wrapper    cargo's build.rustc-wrapper is not this daemon's binary \
                 (/x/mmrc vs /y/mmrc): run mmrc setup\n\
                 service    daemon not started by its service: run mmrc setup\n"
            ),
            "{r}"
        );
        // The installed service is for another socket; setup would not fix this one.
        let r = status_report_at(sock, &s, 0, true);
        assert!(
            r.ends_with(&format!("service    {ON_DEMAND_ELSEWHERE}\n")),
            "{r}"
        );
        assert!(!r.contains(NOT_FROM_SERVICE), "{r}");
        s.started_by_service = true;
        assert!(!status_report_at(sock, &s, 0, true).contains("service "));
        s.config_error = Some("/c.toml:2:1: unknown field `bogus`".into());
        let r = status_report(sock, &s);
        assert_eq!(
            r.lines().next().unwrap(),
            "config: ERROR /c.toml:2:1: unknown field `bogus` (using last good config)"
        );
        s.farm_problems = vec![crate::farm::Problem {
            code: "farm_port".into(),
            text: "the farm port cannot be opened".into(),
            fix: "set farm_port to a free port".into(),
        }];
        s.farm_notes = vec![crate::protocol::FarmNote::NewNetwork {
            id: "0a1b2c3d4e5f".into(),
            label: "en0 (gateway 1a:2b:…)".into(),
            machines: 1,
        }];
        let r = status_report(sock, &s);
        let lines: Vec<&str> = r.lines().skip(1).take(2).collect();
        assert_eq!(
            lines,
            [
                "farm: the farm port cannot be opened. Set farm_port to a free port",
                "farm: network en0 (gateway 1a:2b:…): 1 mmrc machine here. Is it private? Use mmrc farm \
                 network private|not-private"
            ]
        );
        // This machine's own problems: each said once.
        let p = |code: &str, text: &str| crate::farm::Problem {
            code: code.into(),
            text: text.into(),
            fix: "fix it".into(),
        };
        let own = [
            p("disk_low", "1.2G free on the storage drive"),
            p("config", "told above"),
            p("farm_port", "told above"),
        ];
        assert_eq!(
            problem_lines(&own, &s),
            "problem    1.2G free on the storage drive. Fix it\n"
        );
        assert_eq!(problem_lines(&[], &s), "");
    }

    /// `status --here` says, per state of this checkout's build, what it means and what to
    /// do; its fallbacks today and the janitor's last events; or that the daemon is down.
    #[test]
    fn here_report_says_what_to_do() {
        let h = Here {
            here: PathBuf::from("/w/ws"),
            daemon_error: None,
            builds: vec![BuildStatus {
                dir: PathBuf::from("/w/ws"),
                target_dir: PathBuf::from("/w/ws/target"),
                running: vec!["app".into()],
                queued: vec!["core_lib".into(), "gen".into()],
                following: vec![("macros".into(), PathBuf::from("/w/other"))],
                remote: vec![("baker".into(), "build-box.local".into())],
                oldest_wait_secs: 42,
                kept: Vec::new(),
                waiting: vec![("big_dep".into(), "office-mac only".into())],
                ..Default::default()
            }],
            fallbacks_today: 3,
            fallback_reasons: [("no_daemon".to_string(), 3)].into(),
            janitor: vec![
                JanitorLine {
                    at_unix_ms: 1_000,
                    dir: PathBuf::from("/w/old/target"),
                    bytes: 3 << 30,
                    why: "idle 14 days".into(),
                    units: 0,
                },
                JanitorLine {
                    at_unix_ms: 1_000,
                    dir: PathBuf::from("/w/ws/target"),
                    bytes: 5 << 30,
                    why: "superseded units".into(),
                    units: 1204,
                },
            ],
        };
        let r = here_report(&h, 7_201_000);
        let want = [
            "build      /w/ws (target /w/ws/target)",
            "  running  app: nothing to do",
            "  queued   core_lib, gen (longest wait 42 s): nothing to do. They will proceed. Avoid \
             starting more builds in parallel",
            "  follows  macros: an identical compile led by /w/other. Nothing to do. Do not cancel it",
            "  waiting  big_dep for office-mac only, as placement says: nothing to do. `mmrc send \
             release` compiles waiting units here",
            "  remote   baker compiling on build-box.local: nothing to do",
            "fallbacks  3 compile(s) here ran without the daemon today (no_daemon 3): nothing to do. \
             mmrc retries the daemon on every compile. `mmrc doctor` says why",
            "janitor    reclaimed /w/old/target (3.0 GiB, idle 14 days), 2 h ago",
            "janitor    pruned 1,204 superseded units in /w/ws/target (5.0 GiB), 2 h ago",
        ];
        assert_eq!(r.lines().collect::<Vec<_>>(), want, "{r}");
        let none = Here {
            here: PathBuf::from("/w/ws"),
            ..Default::default()
        };
        assert_eq!(
            here_report(&none, 0),
            "builds     none of /w/ws in the daemon now\nfallbacks  none here today\n"
        );
        let down = Here {
            daemon_error: Some("daemon not reachable".into()),
            ..none
        };
        assert!(here_report(&down, 0).starts_with("daemon     daemon not reachable\n"));
    }

    /// The janitor's journal: its last lines, skipping any that don't parse.
    #[test]
    fn janitor_tail_reads_the_last_lines() {
        let d = tempfile::tempdir().unwrap();
        assert!(janitor_tail(d.path(), 5).is_empty());
        let mut text = String::new();
        for i in 0..8 {
            text.push_str(&format!(
                "{{\"at_unix_ms\":{i},\"dir\":\"/t/{i}\",\"bytes\":1,\"why\":\"idle\"}}\n"
            ));
        }
        text.push_str("garbage\n");
        std::fs::write(d.path().join("janitor.jsonl"), text).unwrap();
        let t = janitor_tail(d.path(), 5);
        let at: Vec<u64> = t.iter().map(|j| j.at_unix_ms).collect();
        assert_eq!(at, [3, 4, 5, 6, 7]);
    }

    /// One line per peer with its fields (toolchain and linking among them), then what the
    /// daemon did on its own lately.
    #[test]
    fn status_report_shows_peers_and_maintenance() {
        use crate::protocol::{MaintenanceEvent, PeerStatus};
        let s = Status {
            pid: 7,
            build: "b1".into(),
            protocol: crate::protocol::PROTOCOL_VERSION,
            started_by: crate::protocol::StartedBy::Foreground,
            config_file: "/c.toml".into(),
            config_error: None,
            slots_total: 4,
            slots_in_use: 0,
            waiting: 0,
            flights: Vec::new(),
            stores: Vec::new(),
            store_bytes: 0,
            pool_bytes: None,
            peers: vec![
                PeerStatus {
                    host: "build-box.local".into(),
                    state: "connected".into(),
                    cores: 8,
                    slots_total: 3,
                    slots_in_use: 1,
                    own_waiting: 9,
                    toolchain: "ready".into(),
                    linking: "same".into(),
                    running: 1,
                    compiles: 5,
                    fallbacks: 1,
                    bytes_sent: 2048,
                    bytes_received: 4096,
                    crossing: "no compile of this machine: x".into(),
                    ..PeerStatus::default()
                },
                PeerStatus {
                    host: "laptop".into(),
                    state: "unreachable: Connection refused".into(),
                    toolchain: "not checked yet".into(),
                    ..PeerStatus::default()
                },
            ],
            queue: Vec::new(),
            slots_follow_rustc: true,
            swap_used: 0,
            swap_total: 0,
            wrapper_drift: None,
            started_by_service: true,
            maintenance: vec![MaintenanceEvent {
                unix_ms: 1_000,
                what: "reclaimed /t/x (idle 4 days)".into(),
            }],
            plain_copy_mounts: Vec::new(),
            last_unknown_flag: None,
            slots_stopped: 0,
            slots_outside: 0,
            builds: Vec::new(),
            storage: Default::default(),
            jobserver_off: None,
            liveness_off: false,
            placement: None,
            farm_problems: Vec::new(),
            farm_notes: Vec::new(),
            vpns: vec!["Tailscale (utun4: 100.80.1.2)".into()],
            estimates: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            build_scripts: Default::default(),
        };
        let r = status_report_at(Path::new("/rf/d.sock"), &s, 121_000, false);
        let tail: Vec<&str> = r.lines().skip(4).collect();
        assert_eq!(
            tail,
            [
                "storage    cache 0 of 0 GiB (set), tidied 0.0 GiB this week (0 dirs, 0 units), \
                 tidying off",
                "vpn        Tailscale (utun4: 100.80.1.2)",
                "peer       build-box.local: connected, lends 1 of 3 slots, none free (9 of its \
                 own compiles wait), 8 cores, toolchain ready, linking same, running 1, 5 compiled, 1 fell back, sent 2.0 KiB, \
                 received 4.0 KiB",
                "           build-box.local: takes no compile of this machine: x",
                "peer       laptop: unreachable: Connection refused, lends no slots, \
                 0 cores, toolchain not checked yet, linking unknown until connected, \
                 running 0, 0 compiled, 0 fell back, sent 0 B, received 0 B",
                "recent     reclaimed /t/x (idle 4 days), 2 min ago",
            ]
        );
    }

    /// A connected peer's line under it says the link its jobs go over, before its costs.
    #[test]
    fn status_shows_the_link() {
        use crate::protocol::{PeerCosts, PeerStatus};
        let peer = |host: &str, link: Option<&str>, fixed_ms: Option<u64>| PeerStatus {
            host: host.into(),
            state: "connected".into(),
            link: link.map(str::to_string),
            costs: PeerCosts {
                fixed_ms,
                bandwidth: fixed_ms.map(|_| 1_900_000_000),
                speed_permille: None,
            },
            ..PeerStatus::default()
        };
        assert_eq!(
            about(&peer("studio", Some("direct"), Some(30))).as_deref(),
            Some("direct (Thunderbolt/USB4), a job costs 0.03 s + its bytes at 1.9 GB/s")
        );
        assert_eq!(
            about(&peer("desk", Some("local"), None)).as_deref(),
            Some("local network")
        );
        assert_eq!(about(&peer("far", None, None)), None);
        let over = |vpn: Option<&str>| PeerStatus {
            vpn: vpn.map(str::to_string),
            ..peer("away", Some("vpn"), None)
        };
        assert_eq!(
            about(&over(Some("Tailscale, relayed by DERP"))).as_deref(),
            Some("vpn (Tailscale, relayed by DERP)")
        );
        assert_eq!(about(&over(Some("vpn"))).as_deref(), Some("vpn"));
        assert_eq!(about(&over(None)).as_deref(), Some("vpn"));
    }

    /// Plain `status` lists every build in the daemon, one line each, after the
    /// in-flight compiles.
    #[test]
    fn status_report_lists_builds() {
        let s = Status {
            builds: vec![BuildStatus {
                dir: PathBuf::from("/w/ws"),
                target_dir: PathBuf::from("/w/ws/target"),
                running: vec!["app".into()],
                queued: vec!["core_lib".into(), "gen".into()],
                following: vec![("macros".into(), PathBuf::from("/w/other"))],
                remote: Vec::new(),
                oldest_wait_secs: 42,
                kept: vec![(
                    "gen".into(),
                    "here 2.0 s + wait 1.0 s + slack 0.0 s vs studio 6.5 s".into(),
                )],
                waiting: Vec::new(),
                ..Default::default()
            }],
            pid: 7,
            build: "b1".into(),
            protocol: crate::protocol::PROTOCOL_VERSION,
            started_by: crate::protocol::StartedBy::Foreground,
            config_file: "/c.toml".into(),
            config_error: None,
            slots_total: 4,
            slots_in_use: 1,
            waiting: 2,
            flights: Vec::new(),
            stores: Vec::new(),
            store_bytes: 0,
            pool_bytes: None,
            peers: Vec::new(),
            queue: Vec::new(),
            slots_follow_rustc: true,
            swap_used: 0,
            swap_total: 0,
            wrapper_drift: None,
            started_by_service: true,
            maintenance: Vec::new(),
            plain_copy_mounts: Vec::new(),
            last_unknown_flag: None,
            storage: Default::default(),
            jobserver_off: None,
            liveness_off: false,
            placement: None,
            farm_problems: Vec::new(),
            farm_notes: Vec::new(),
            vpns: Vec::new(),
            estimates: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            build_scripts: Default::default(),
            slots_stopped: 0,
            slots_outside: 0,
        };
        let r = status_report_at(Path::new("/rf/d.sock"), &s, 0, false);
        let lines: Vec<&str> = r.lines().collect();
        let at = lines
            .iter()
            .position(|l| l.starts_with("in flight"))
            .unwrap();
        assert_eq!(
            lines[at + 1],
            "build      /w/ws (target /w/ws/target): 1 running, 2 queued, 1 following, \
             0 remote, longest wait 42 s",
            "{r}"
        );
        // Why a queued crate was not sent to a peer, under its build.
        assert_eq!(
            lines[at + 2],
            "           gen: not sent: here 2.0 s + wait 1.0 s + slack 0.0 s vs studio 6.5 s",
            "{r}"
        );
        assert!(!r.contains("jobserver") && !r.contains("liveness"), "{r}");
        // Placement: a line of its own only when not the default.
        assert!(!r.contains("placement"), "{r}");
        let placed = Status {
            placement: Some("local 0, send to office-mac".into()),
            farm_problems: Vec::new(),
            farm_notes: Vec::new(),
            vpns: Vec::new(),
            estimates: Vec::new(),
            rules: Default::default(),
            bound_crates: Vec::new(),
            shared_targets: Vec::new(),
            days: Vec::new(),
            build_scripts: Default::default(),
            ..s.clone()
        };
        let pr = status_report_at(Path::new("/rf/d.sock"), &placed, 0, false);
        assert!(
            pr.contains("\nplacement  local 0, send to office-mac\n"),
            "{pr}"
        );
        // What admission runs without is said under the slots line.
        let s = Status {
            jobserver_off: Some("no tokens".into()),
            liveness_off: true,
            ..s
        };
        let r = status_report_at(Path::new("/rf/d.sock"), &s, 0, false);
        assert!(
            r.contains("           machine jobserver: off (no tokens): concurrent builds'"),
            "{r}"
        );
        assert!(r.contains("           liveness: off (its thread"), "{r}");
    }

    /// `stats` against a daemon of another version fails too, even with saved counters.
    #[test]
    fn stats_reports_version_mismatch_without_falling_back() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        std::fs::create_dir_all(&paths.dir).unwrap();
        std::fs::write(paths.dir.join("stats.json"), "{\"hits\": 3}\n").unwrap();
        // No daemon: the saved counters.
        assert_eq!(stats_at(&paths).unwrap(), 0);
        crate::cli::fake::mismatched(&paths.socket);
        let e = stats_at(&paths).unwrap_err();
        assert_eq!(e.to_string(), mismatch_message());
    }

    /// A saved file that holds no counters reads as none saved: the daemon is what is missing.
    #[test]
    fn damaged_saved_counters_read_as_none() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        std::fs::create_dir_all(&paths.dir).unwrap();
        let none = stats_at(&paths).unwrap_err().to_string();
        assert!(none.contains("Start it with"), "{none}");
        for text in ["", "{\"hits\": 3", "not json"] {
            std::fs::write(paths.dir.join("stats.json"), text).unwrap();
            assert_eq!(stats_at(&paths).unwrap_err().to_string(), none, "{text:?}");
        }
    }

    /// A daemon that accepts the connection but does not answer in time is not
    /// called unreachable, gets no advice to start or install one, and its counters are not
    /// replaced by saved ones.
    #[test]
    fn silent_daemon_is_not_reported_as_not_running() {
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        std::fs::create_dir_all(&paths.dir).unwrap();
        std::fs::write(paths.dir.join("stats.json"), "{\"hits\": 3}\n").unwrap();
        crate::cli::fake::daemon(&paths.socket, None);
        let e = stats_within(&paths, std::time::Duration::from_millis(200))
            .unwrap_err()
            .to_string();
        assert!(e.contains("did not answer"), "{e}");
        let timeout = super::super::control_within(
            &paths.socket,
            Control::Status,
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        let e = not_running(&paths.socket, &timeout).to_string();
        assert!(e.contains("did not answer"), "{e}");
        assert!(e.contains("running but busy"), "{e}");
        for wrong in ["not reachable", "service install", "mmrc daemon"] {
            assert!(!e.contains(wrong), "{e}");
        }
        // Nothing listening: not running, with the advice.
        let gone = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert!(
            not_running(&paths.socket, &gone)
                .to_string()
                .contains("Start it with")
        );
    }

    /// A daemon that answers with the wrong reply is not called unreachable, and its
    /// answer is not replaced by saved counters.
    #[test]
    fn wrong_reply_is_not_reported_as_not_running() {
        use crate::protocol::{ControlReply, ServerMsg};
        let d = tempfile::tempdir().unwrap();
        let paths = config::Paths {
            dir: d.path().join("state"),
            socket: d.path().join("d.sock"),
            config_file: d.path().join("none.toml"),
        };
        std::fs::create_dir_all(&paths.dir).unwrap();
        std::fs::write(paths.dir.join("stats.json"), "{\"hits\": 3}\n").unwrap();
        crate::cli::fake::daemon(&paths.socket, Some(ServerMsg::Control(ControlReply::Pong)));
        for e in [
            stats_at(&paths).unwrap_err(),
            status_at(&paths.socket, &paths.dir, true).unwrap_err(),
        ] {
            let e = e.to_string();
            assert!(e.contains("unexpected reply Pong"), "{e}");
            assert!(!e.contains("not reachable"), "{e}");
        }
    }

    /// The encryption line: nothing while off; on, encrypted or being converted; the key's
    /// problem before anything else.
    #[test]
    fn encryption_line_says_the_state_and_the_key_problem() {
        let mut st = StorageStatus::default();
        assert_eq!(encryption_line(&st), None, "off: nothing to say");
        st.encrypt = true;
        st.converting = true;
        assert!(
            encryption_line(&st)
                .unwrap()
                .contains("encrypting the store")
        );
        st.converting = false;
        assert!(encryption_line(&st).unwrap().contains("is encrypted"));
        st.key_problem = Some("the cache key cannot be read now (locked)".into());
        let l = encryption_line(&st).unwrap();
        assert!(
            l.starts_with("the cache key cannot be read now (locked): "),
            "{l}"
        );
        assert!(
            l.contains("entries miss, and nothing new is cached,"),
            "{l}"
        );
        st.encrypt = false;
        let l = encryption_line(&st).unwrap();
        assert!(!l.contains("nothing new"), "{l}");
        st.key_problem = None;
        st.converting = true;
        assert!(encryption_line(&st).unwrap().contains("decrypting"));
        assert_eq!(
            storage_notes(&st, &[]),
            ["encryption off: decrypting the store in the background"]
        );
    }

    /// The storage folder's budget line: the total and each part.
    #[test]
    fn storage_notes_show_the_folder_budget() {
        let gib = 1u64 << 30;
        let mut st = StorageStatus {
            folder: Some("/mnt/ext/mmrc".into()),
            usage: Some(crate::protocol::FolderUsage {
                budget: 466 * gib,
                auto: true,
                share: 50,
                drive: 932 * gib,
                store: 94 * gib,
                store_cap: None,
                pools: 91 * gib,
                build: 227 * gib,
                workspaces: 44,
                measured_unix_ms: 1,
                ..Default::default()
            }),
            ..StorageStatus::default()
        };
        assert_eq!(
            storage_notes(&st, &[]),
            [
                "budget 412/466 GiB (50% of drive): store 94 GiB, pools 91 GiB, build 227 GiB in \
                 44 workspaces",
                "folder /mnt/ext/mmrc"
            ]
        );
        let u = st.usage.as_mut().unwrap();
        u.store_cap = Some(40 * gib);
        u.share = 70;
        u.drive = 1000 * gib;
        let line = &storage_notes(&st, &[])[0];
        assert!(line.contains("store 94 GiB (held to 40 GiB),"), "{line}");
        assert!(
            line.starts_with("budget 412/466 GiB (70% of drive, 15% kept free):"),
            "{line}"
        );
        st.usage.as_mut().unwrap().budget = 700 * gib;
        assert!(storage_notes(&st, &[])[0].starts_with("budget 412/700 GiB (70% of drive):"));
        let u = st.usage.as_mut().unwrap();
        u.auto = false;
        u.share = 0;
        assert!(storage_notes(&st, &[])[0].starts_with("budget 412/700 GiB (set):"));
        // Target dirs elsewhere on the drive count too.
        let u = st.usage.as_mut().unwrap();
        u.outside = 60 * gib;
        u.outside_dirs = 12;
        let line = &storage_notes(&st, &[])[0];
        assert!(line.starts_with("budget 472/700 GiB"), "{line}");
        let end = "in 44 workspaces, 60 GiB in 12 target dirs elsewhere";
        assert!(line.ends_with(end), "{line}");
    }

    /// The storage line.
    #[test]
    fn storage_line_reads_like_the_spec() {
        let gib = 1u64 << 30;
        let mut st = StorageStatus {
            cache_bytes: 38 * gib,
            cache_counting: false,
            cache_budget: 102 * gib + gib / 2,
            auto: true,
            free_bytes: Some(412 * gib),
            week_bytes: 23 * gib + 2 * gib / 5,
            week_dirs: 3,
            week_units: 1204,
            tidy: true,
            short_passes: 0,
            folder: None,
            folder_missing: false,
            copied_week_bytes: 0,
            ..StorageStatus::default()
        };
        assert_eq!(
            storage_line(&st),
            "cache 38 of 102 GiB (auto), 412 GiB free, tidied 23.4 GiB this week (3 dirs, 1,204 units)"
        );
        st.auto = false;
        st.free_bytes = None;
        st.tidy = false;
        st.week_units = 1_234_567;
        assert_eq!(
            storage_line(&st),
            "cache 38 of 102 GiB (set), tidied 23.4 GiB this week (3 dirs, 1,234,567 units), tidying off"
        );
        // Held to what the storage folder's budget leaves the store.
        st.usage = Some(Default::default());
        assert!(storage_line(&st).starts_with("cache 38 of 102 GiB (storage budget),"));
        st.cache_counting = true;
        assert!(storage_line(&st).starts_with("cache 38+ of 102 GiB"));
    }

    /// Status names the storage folder, says when it is missing, and
    /// says how much went between drives as copies this week, with the one-line fix.
    #[test]
    fn storage_notes_name_the_folder_and_cross_drive_copies() {
        let mut st = StorageStatus::default();
        assert!(storage_notes(&st, &[]).is_empty());
        st.folder = Some("/mnt/ext/mmrc".into());
        assert_eq!(storage_notes(&st, &[]), ["folder /mnt/ext/mmrc"]);
        st.folder_missing = true;
        let n = storage_notes(&st, &[]);
        assert!(n[0].contains("/mnt/ext/mmrc is missing"), "{n:?}");
        assert!(n[0].contains("uncached"), "{n:?}");
        st.drive_hung_secs = Some(14);
        let n = storage_notes(&st, &[]);
        assert_eq!(n.len(), 2, "{n:?}");
        assert!(!n[0].contains("missing"), "{n:?}");
        assert!(n[1].contains("not answered for 14 s"), "{n:?}");
        st.drive_hung_secs = None;
        st.folder_missing = false;
        st.copied_week_bytes = 12 << 30;
        // No drive restores copied to (no fix to name): no line.
        assert_eq!(storage_notes(&st, &[]).len(), 1);
        let n = storage_notes(&st, &[PathBuf::from("/mnt/work")]);
        assert_eq!(n.len(), 5, "{n:?}");
        // The suggested block is valid TOML, pasted as printed.
        let block = n[2..].join("\n");
        let v: toml::Value = toml::from_str(&block).unwrap_or_else(|e| panic!("{e}: {block}"));
        assert_eq!(v["store"][0]["mount"].as_str(), Some("/mnt/work"));
        assert_eq!(
            v["store"][0]["root"].as_str(),
            Some("/mnt/work/.mmrc-store")
        );
        assert!(
            n[1].starts_with("12.0 GiB copied between drives this week"),
            "{n:?}"
        );
        assert!(n[1].contains("/mnt/work"), "{n:?}");
        assert!(n[1].contains("mmrc setup --build-dir"), "{n:?}");
        assert_eq!(n[2], "  [[store]]", "{n:?}");
    }
}
